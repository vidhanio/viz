//! Transactional projection, thread watches, and live delta fan-out.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use serde::Serialize;
use sqlx::{
    Decode, Sqlite,
    sqlite::{PreupdateHookResult, SqliteOperation},
};
use tokio::sync::{Notify, broadcast, oneshot, watch};
use viz_protocol::{
    DraftId, DraftSummary, Encoded, EntryId, ThreadChange, ThreadId, ThreadState, ThreadSummary,
    WorkspaceChange, limits,
};

use super::{StoredId, Workspace, delegations, drafts, harnesses, projects, threads, transcript};
use crate::{config::HarnessConfig, error::Error, wire::LiveTurn};

pub(crate) const BROADCAST_CAPACITY: usize = 256;
pub(crate) const PAGE_BYTES: usize = limits::MAX_MESSAGE_BYTES - 16 * limits::KIB;

#[derive(Debug)]
pub(crate) enum Payload {
    Directory(WorkspaceChange),
    Thread(ThreadChange),
}

#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) seq: u64,
    pub(crate) thread: Option<ThreadId>,
    pub(crate) change: RecordChange,
    pub(crate) binding: BindingChange,
}

/// A committed change, encoded once for every subscriber's frame.
#[derive(Debug)]
pub(crate) enum RecordChange {
    Directory(Encoded<WorkspaceChange>),
    Thread(Encoded<ThreadChange>),
}

#[derive(Debug)]
pub(crate) enum BindingChange {
    Unchanged,
    Directory(String),
    Removed,
}

impl Record {
    pub(super) fn encode(
        seq: u64,
        thread: Option<ThreadId>,
        payload: Payload,
    ) -> Result<Self, Error> {
        let (change, binding) = match payload {
            Payload::Directory(change) => (
                RecordChange::Directory(Encoded::new(&change).map_err(Error::Encode)?),
                BindingChange::Unchanged,
            ),
            Payload::Thread(change) => {
                let binding = match &change {
                    ThreadChange::State(state) => BindingChange::Directory(state.cwd.clone()),
                    ThreadChange::Reset => BindingChange::Removed,
                    ThreadChange::Upsert(_) | ThreadChange::Live(_) | ThreadChange::Notice(_) => {
                        BindingChange::Unchanged
                    }
                };
                (
                    RecordChange::Thread(Encoded::new(&change).map_err(Error::Encode)?),
                    binding,
                )
            }
        };
        Ok(Self {
            seq,
            thread,
            change,
            binding,
        })
    }
}

type Scoped = (Option<ThreadId>, Payload);

/// `threads.worktree`'s position in the STRICT table declaration.
const THREAD_WORKTREE_COLUMN: i32 = 6;

/// Projected identities touched by one SQLite transaction, including
/// foreign-key actions.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Effect {
    Entry(EntryId),
    Project(String),
    Thread(ThreadId),
    Draft(DraftId),
    Child(ThreadId),
    /// The set of checkout paths changed: a project was added or removed, or
    /// a thread gained, lost, or moved its worktree. Publishes nothing by
    /// itself; it tells the writer to reconcile checkout membership.
    CheckoutPaths,
}

impl Effect {
    /// The column positions below follow the STRICT table declarations.
    /// Capture both images of a delegation: changing its child affects both
    /// summaries.
    pub(super) fn capture(row: &PreupdateHookResult<'_>) -> Result<Vec<Self>, Error> {
        let mut effects = Vec::new();
        let images: &[bool] = match row.operation {
            SqliteOperation::Delete => &[true],
            SqliteOperation::Update if row.table == "delegated_runs" => &[true, false],
            SqliteOperation::Insert | SqliteOperation::Update => &[false],
            SqliteOperation::Unknown(code) => {
                return Err(Error::corrupt(format!(
                    "unknown SQLite write operation {code}"
                )));
            }
        };
        let paths_changed = match row.table {
            "projects" => !matches!(row.operation, SqliteOperation::Update),
            "threads" => Self::moves_worktree(row)?,
            _ => false,
        };
        if paths_changed {
            effects.push(Self::CheckoutPaths);
        }
        for &old in images {
            let column = |index| {
                if old {
                    row.get_old_column_value(index)
                } else {
                    row.get_new_column_value(index)
                }
                .map_err(Error::corrupt)
            };
            let blob =
                |index| <Vec<u8> as Decode<Sqlite>>::decode(column(index)?).map_err(Error::corrupt);
            let text =
                |index| <String as Decode<Sqlite>>::decode(column(index)?).map_err(Error::corrupt);
            match row.table {
                "projects" => effects.push(Self::Project(text(1)?)),
                "threads" | "thread_subagents" => {
                    effects.push(Self::Thread(ThreadId::from_stored(&blob(0)?)?));
                }
                "runs" | "run_requests" => {
                    effects.push(Self::Thread(ThreadId::from_stored(&blob(1)?)?));
                }
                "entries" if !old && text(6)? != "tool_update" => {
                    effects.push(Self::Entry(EntryId::from_stored(&blob(1)?)?));
                }
                "drafts" => effects.push(Self::Draft(DraftId::from_stored(&blob(0)?)?)),
                "delegated_runs" => {
                    effects.push(Self::Child(ThreadId::from_stored(&blob(6)?)?));
                    effects.push(Self::Thread(ThreadId::from_stored(&blob(2)?)?));
                }
                _ => {}
            }
        }
        Ok(effects)
    }

    /// Whether a `threads` write adds, removes, or changes a worktree path.
    fn moves_worktree(row: &PreupdateHookResult<'_>) -> Result<bool, Error> {
        let worktree = |old: bool| {
            let value = if old {
                row.get_old_column_value(THREAD_WORKTREE_COLUMN)
            } else {
                row.get_new_column_value(THREAD_WORKTREE_COLUMN)
            }
            .map_err(Error::corrupt)?;
            <Option<String> as Decode<Sqlite>>::decode(value).map_err(Error::corrupt)
        };
        Ok(match row.operation {
            SqliteOperation::Insert => worktree(false)?.is_some(),
            SqliteOperation::Delete => worktree(true)?.is_some(),
            SqliteOperation::Update => worktree(true)? != worktree(false)?,
            SqliteOperation::Unknown(code) => {
                return Err(Error::corrupt(format!(
                    "unknown SQLite write operation {code}"
                )));
            }
        })
    }
}

pub(crate) struct Publication {
    pub(super) checkouts: watch::Sender<Arc<super::git::Checkouts>>,
    pub(super) peers: watch::Sender<Arc<HashSet<String>>>,
    pub(super) checkout_paths: Notify,
    pub(super) updates: broadcast::Sender<Change>,
    environment: String,
    names: HashMap<String, String>,
    catalog: harnesses::Catalogs,
}

impl Publication {
    pub(super) fn new(
        environment: String,
        harnesses: &BTreeMap<String, HarnessConfig>,
        catalog: harnesses::Catalogs,
    ) -> Self {
        Self {
            checkouts: watch::channel(Arc::default()).0,
            peers: watch::channel(Arc::default()).0,
            checkout_paths: Notify::new(),
            updates: broadcast::channel(BROADCAST_CAPACITY).0,
            environment,
            names: harnesses
                .iter()
                .filter_map(|(id, harness)| Some((id.clone(), harness.name.clone()?)))
                .collect(),
            catalog,
        }
    }

    pub(super) async fn records(
        &self,
        tx: &mut super::db::Tx<'_>,
        keys: BTreeSet<Effect>,
    ) -> Result<Vec<Record>, Error> {
        let mut records = Vec::new();
        let mut seq = tx.revision();
        for key in keys {
            for (thread, payload) in self.project_key(tx, key).await?.into_iter().flatten() {
                seq += 1;
                records.push(Record::encode(seq, thread, payload)?);
            }
        }
        Ok(records)
    }

    async fn project_key(
        &self,
        db: &mut super::db::Tx<'_>,
        key: Effect,
    ) -> Result<[Option<Scoped>; 2], Error> {
        let mut thread_change = None;
        let directory = match key {
            Effect::Project(path) => Some(projects::StoredProject::find(db, &path).await?.map_or(
                WorkspaceChange::ProjectRemoved { project: path },
                |project| WorkspaceChange::ProjectUpsert {
                    project: Box::new(project.into_project(&db.checkouts)),
                },
            )),
            Effect::Thread(thread) => {
                thread_change = Some((
                    Some(thread),
                    Payload::Thread(match self.state(db, thread).await {
                        Ok(state) => ThreadChange::State(Box::new(state)),
                        Err(Error::NoThread(_)) => ThreadChange::Reset,
                        Err(error) => return Err(error),
                    }),
                ));
                Some(threads::thread_row(db, thread).await?.map_or(
                    WorkspaceChange::ThreadRemoved { thread },
                    |record| WorkspaceChange::ThreadUpsert {
                        thread: Box::new(self.summary(record, &db.checkouts)),
                    },
                ))
            }
            Effect::Entry(entry) => {
                thread_change =
                    transcript::changed_entry(db, entry)
                        .await?
                        .map(|(thread, entry)| {
                            (
                                Some(thread),
                                Payload::Thread(ThreadChange::Upsert(vec![entry])),
                            )
                        });
                None
            }
            Effect::Draft(draft) => Some(drafts::summary(db, draft).await?.map_or(
                WorkspaceChange::DraftRemoved { draft },
                |draft| WorkspaceChange::DraftSummaryUpsert {
                    draft: Box::new(draft),
                },
            )),
            Effect::Child(thread) => Some(delegations::read_child(db, thread).await?.map_or(
                WorkspaceChange::ChildRemoved { thread },
                |task| WorkspaceChange::ChildUpsert {
                    child: Box::new(self.child(db, &task)),
                },
            )),
            Effect::CheckoutPaths => None,
        };
        Ok([
            directory.map(|change| (None, Payload::Directory(change))),
            thread_change,
        ])
    }

    pub(super) fn summary(
        &self,
        mut record: ThreadSummary,
        checkouts: &super::git::Checkouts,
    ) -> ThreadSummary {
        if let Some(worktree) = &mut record.worktree {
            worktree.branch = checkouts
                .get(std::path::Path::new(&worktree.path))
                .and_then(super::git::CheckoutInfo::branch);
        }
        if let Some(name) = self.names.get(&record.harness) {
            record.harness_name.clone_from(name);
        }
        record
    }

    pub(super) async fn state(
        &self,
        db: &mut super::db::Tx<'_>,
        thread: ThreadId,
    ) -> Result<ThreadState, Error> {
        let checkouts = Arc::clone(&db.checkouts);
        let mut state = threads::state_row(db, thread, &self.catalog, &checkouts).await?;
        retain_budget(&mut state.options, 256 * limits::KIB);
        retain_budget(&mut state.commands, 128 * limits::KIB);
        retain_budget(&mut state.subagents, 64 * limits::KIB);
        threads::project(&mut state);
        Ok(state)
    }

    fn child(
        &self,
        db: &super::db::Tx<'_>,
        task: &super::DelegatedRun,
    ) -> viz_protocol::ChildThread {
        let reachable =
            task.environment == self.environment || db.peers.contains(&task.environment);
        let mut child = task.wire(reachable);
        for text in [&mut child.result, &mut child.error].into_iter().flatten() {
            text.truncate(text.floor_char_boundary(16 * limits::KIB));
        }
        child
    }

    pub(super) async fn directory(
        &self,
        db: &mut super::db::Tx<'_>,
    ) -> Result<Vec<WorkspaceChange>, Error> {
        let checkouts = Arc::clone(&db.checkouts);
        let projects = projects::project_rows(db, &checkouts)
            .await?
            .into_iter()
            .map(|row| WorkspaceChange::ProjectUpsert {
                project: Box::new(row),
            });
        let threads = threads::thread_rows(db, None, None)
            .await?
            .into_iter()
            .map(|row| WorkspaceChange::ThreadUpsert {
                thread: Box::new(self.summary(row, &checkouts)),
            });
        let tasks = delegations::all_children(db).await?;
        let mut children = Vec::with_capacity(tasks.len());
        for task in &tasks {
            let child = self.child(db, task);
            children.push(WorkspaceChange::ChildUpsert {
                child: Box::new(child),
            });
        }
        let mut changes = Vec::new();
        changes.extend(projects);
        changes.extend(threads);
        changes.extend(children);
        let drafts = drafts::summaries(db)
            .await?
            .into_iter()
            .map(|draft: DraftSummary| WorkspaceChange::DraftSummaryUpsert {
                draft: Box::new(draft),
            });
        changes.extend(drafts);
        Ok(changes)
    }
}

fn retain_budget<T: Serialize>(items: &mut Vec<T>, budget: usize) {
    let mut used: usize = 0;
    items.retain(|item| {
        let next = used
            .saturating_add(transcript::serialized_len(item))
            .saturating_add(1);
        if next <= budget {
            used = next;
            true
        } else {
            false
        }
    });
}

#[derive(Debug, Clone)]
pub(crate) enum Change {
    Committed(Arc<[Record]>),
    /// Persisted entries or thread state changed for `thread`.
    Thread(ThreadId),
    /// A run settled on `thread` (wakes `wait_run` and refreshes watchers).
    Settled(ThreadId),
    Harnesses,
}

impl Change {
    /// Whether this change can alter what a wait on `threads` reads.
    pub(crate) fn touches(&self, threads: &[ThreadId]) -> bool {
        match self {
            Self::Thread(id) | Self::Settled(id) => threads.contains(id),
            Self::Committed(records) => records
                .iter()
                .any(|record| record.thread.is_some_and(|id| threads.contains(&id))),
            Self::Harnesses => false,
        }
    }

    /// Completes on the next change that touches `threads`, or once changes
    /// were missed and everything must be read again.
    pub(crate) async fn next_touching(
        changes: &mut broadcast::Receiver<Self>,
        threads: &[ThreadId],
    ) {
        loop {
            match changes.recv().await {
                Ok(change) if change.touches(threads) => return,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }
}

/// A counted app watch, including while it is in flight from the SQLite writer.
pub(crate) struct WatchLease {
    workspace: Arc<Workspace>,
    thread: ThreadId,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        self.workspace.db.close_watch(self.thread);
    }
}

/// A published view of the latest live previews and their broadcast watermark.
#[derive(Clone)]
pub(super) struct LiveViews {
    pub(super) previews: HashMap<ThreadId, Arc<LiveTurn>>,
    pub(super) committed: u64,
}

impl LiveViews {
    pub(super) fn new(committed: u64) -> Self {
        Self {
            previews: HashMap::new(),
            committed,
        }
    }

    pub(super) fn snapshot(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.previews.get(&thread).map(|turn| (**turn).clone())
    }
}

/// The writer owns watch counts and publishes preview snapshots in commit
/// order. Readers take an Arc and release the watch borrow before using it.
pub(super) struct Views {
    live: watch::Sender<Arc<LiveViews>>,
    watches: HashMap<ThreadId, usize>,
}

impl Views {
    pub(super) fn revision(&self) -> u64 {
        self.live.borrow().committed
    }

    pub(super) fn new(live: watch::Sender<Arc<LiveViews>>) -> Self {
        Self {
            live,
            watches: HashMap::new(),
        }
    }

    pub(super) fn commit(&self, revision: u64) {
        self.live
            .send_modify(|live| Arc::make_mut(live).committed = revision);
    }

    pub(super) fn preview(&self, thread: ThreadId) -> Option<Arc<LiveTurn>> {
        self.live.borrow().previews.get(&thread).cloned()
    }

    pub(super) fn install_preview(&self, thread: ThreadId, preview: Option<LiveTurn>) {
        self.live.send_modify(|live| {
            let previews = &mut Arc::make_mut(live).previews;
            if let Some(turn) = preview {
                previews.insert(thread, Arc::new(turn));
            } else {
                previews.remove(&thread);
            }
        });
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        self.live.send_modify(|live| {
            Arc::make_mut(live).previews.remove(&thread);
        });
    }

    fn open_watch(&mut self, thread: ThreadId) {
        *self.watches.entry(thread).or_default() += 1;
    }

    pub(super) fn close_watch(&mut self, thread: ThreadId) -> bool {
        let Some(entry) = self.watches.get_mut(&thread) else {
            return false;
        };
        *entry -= 1;
        if *entry == 0 {
            self.watches.remove(&thread);
        }
        true
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.watches.contains_key(&thread)
    }
}

impl Workspace {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.broadcast.updates.subscribe()
    }

    pub(super) fn changed(&self, thread: Option<ThreadId>) {
        if let Some(thread) = thread {
            drop(self.broadcast.updates.send(Change::Thread(thread)));
        }
    }

    pub(super) fn harnesses_changed(&self) {
        drop(self.broadcast.updates.send(Change::Harnesses));
    }

    pub(crate) fn relist(&self, thread: ThreadId) {
        self.changed(Some(thread));
    }

    pub(super) fn settled(&self, thread: ThreadId) {
        drop(self.broadcast.updates.send(Change::Settled(thread)));
    }

    /// Counts an app watching `thread`, which also reads it.
    pub(crate) async fn open_watch(
        self: &Arc<Self>,
        thread: ThreadId,
    ) -> Result<WatchLease, Error> {
        let ws = Arc::clone(self);
        let (opened, lease) = oneshot::channel();
        self.db
            .write(async move |tx| {
                let changed = threads::mark_read(tx, thread).await?;
                tx.after_views(move |views| {
                    if changed {
                        ws.relist(thread);
                    }
                    views.open_watch(thread);
                    drop(opened.send(WatchLease {
                        workspace: ws,
                        thread,
                    }));
                });
                Ok(())
            })
            .await?;
        lease.await.map_err(|error| {
            tracing::debug!(%error, "the database writer stopped before acknowledging a watch");
            Error::WriterStopped
        })
    }
}
