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
use tokio::sync::{Notify, broadcast, oneshot, watch};
use viz_protocol::{
    DraftSummary, Encoded, SubagentInfo, ThreadChange, ThreadId, ThreadState, ThreadSummary,
    WorkItem, WorkspaceChange, limits,
};

use super::{
    Workspace,
    capture::{Key, Work},
    delegations, drafts, projects, threads, transcript,
};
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

pub(crate) struct Publication {
    pub(super) checkouts: watch::Sender<Arc<super::git::Checkouts>>,
    pub(super) peers: watch::Sender<Arc<HashSet<String>>>,
    pub(super) checkout_paths: Notify,
    pub(super) updates: broadcast::Sender<Change>,
    environment: String,
    names: HashMap<String, String>,
}

impl Publication {
    pub(super) fn new(environment: String, harnesses: &BTreeMap<String, HarnessConfig>) -> Self {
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
        }
    }

    pub(super) async fn records(
        &self,
        tx: &mut super::db::Tx<'_>,
        keys: BTreeSet<Key>,
    ) -> Result<Vec<Record>, Error> {
        let mut records = Vec::new();
        let mut seq = tx.revision();
        for key in keys {
            if let Some((thread, payload)) = self.project_key(tx, key).await? {
                seq += 1;
                records.push(Record::encode(seq, thread, payload)?);
            }
        }
        Ok(records)
    }

    async fn project_key(
        &self,
        db: &mut super::db::Tx<'_>,
        key: Key,
    ) -> Result<Option<Scoped>, Error> {
        let directory = match key {
            Key::Project(path) => projects::StoredProject::find(db, &path).await?.map_or(
                WorkspaceChange::ProjectRemoved { project: path },
                |project| WorkspaceChange::ProjectUpsert {
                    project: Box::new(project.into_project(&db.checkouts)),
                },
            ),
            Key::Summary(thread) => threads::thread_row(db, thread).await?.map_or(
                WorkspaceChange::ThreadRemoved { thread },
                |record| WorkspaceChange::ThreadUpsert {
                    thread: Box::new(self.summary(record, &db.checkouts)),
                },
            ),
            Key::State(thread) => {
                let change = match self.state(db, thread).await {
                    Ok(state) => ThreadChange::State(Box::new(state)),
                    Err(Error::NoThread(_)) => ThreadChange::Reset,
                    Err(error) => return Err(error),
                };
                return Ok(Some((Some(thread), Payload::Thread(change))));
            }
            Key::Entry(entry) => {
                return Ok(transcript::changed_entry(db, entry)
                    .await?
                    .map(|(thread, entry)| {
                        (
                            Some(thread),
                            Payload::Thread(ThreadChange::Upsert(vec![entry])),
                        )
                    }));
            }
            Key::Draft(draft) => drafts::summary(db, draft).await?.map_or(
                WorkspaceChange::DraftRemoved { draft },
                |draft| WorkspaceChange::DraftSummaryUpsert {
                    draft: Box::new(draft),
                },
            ),
            Key::Child(thread) => delegations::read_child(db, thread).await?.map_or(
                WorkspaceChange::ChildRemoved { thread },
                |task| WorkspaceChange::ChildUpsert {
                    child: Box::new(self.child(db, &task)),
                },
            ),
            Key::CheckoutPaths => return Ok(None),
        };
        Ok(Some((None, Payload::Directory(directory))))
    }

    pub(super) fn summary(
        &self,
        mut record: ThreadSummary,
        checkouts: &super::git::Checkouts,
    ) -> ThreadSummary {
        if let Some(worktree) = &mut record.worktree {
            worktree.head = checkouts
                .get(std::path::Path::new(&worktree.path))
                .map(|info| info.head.clone())
                .unwrap_or_default();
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
        let mut state = threads::state_row(db, thread, &checkouts).await?;
        if let Some(presence) = db.presence(thread) {
            presence.overlay(&mut state);
        }
        retain_budget(&mut state.options, 256 * limits::KIB);
        retain_budget(&mut state.commands, 128 * limits::KIB);
        retain_budget(&mut state.subagents, 64 * limits::KIB);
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

/// One commit's records and the work it named, published in commit order.
#[derive(Debug, Clone)]
pub(crate) struct Batch {
    pub(crate) records: Arc<[Record]>,
    pub(crate) work: Arc<[Work]>,
}

#[derive(Debug, Clone)]
pub(crate) enum Change {
    Committed(Batch),
    Harnesses,
}

impl Change {
    /// Whether this change names any of `work`.
    pub(crate) fn touches(&self, work: &[Work]) -> bool {
        match self {
            Self::Committed(batch) => batch.work.iter().any(|item| work.contains(item)),
            Self::Harnesses => false,
        }
    }

    /// Completes on the next change that names any of `work`, or once
    /// changes were missed and everything must be read again.
    pub(crate) async fn next_touching(changes: &mut broadcast::Receiver<Self>, work: &[Work]) {
        loop {
            match changes.recv().await {
                Ok(change) if change.touches(work) => return,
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

/// A thread's ephemeral live observations: harness-reported work and
/// harness-native subagents. Never stored in SQLite.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ThreadPresence {
    pub(super) background: Vec<WorkItem>,
    pub(super) cancellable: Vec<WorkItem>,
    pub(super) subagents: Vec<SubagentInfo>,
}

impl ThreadPresence {
    /// Writes this presence's live observations onto `state`.
    pub(super) fn overlay(&self, state: &mut ThreadState) {
        state.background.clone_from(&self.background);
        state.cancellable.clone_from(&self.cancellable);
        state.subagents.clone_from(&self.subagents);
    }
}

/// A published view of the latest live previews, presence, and their
/// broadcast watermark.
#[derive(Clone)]
pub(super) struct LiveViews {
    pub(super) previews: HashMap<ThreadId, Arc<LiveTurn>>,
    pub(super) presence: HashMap<ThreadId, Arc<ThreadPresence>>,
    pub(super) committed: u64,
}

impl LiveViews {
    pub(super) fn new(committed: u64) -> Self {
        Self {
            previews: HashMap::new(),
            presence: HashMap::new(),
            committed,
        }
    }

    pub(super) fn snapshot(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.previews.get(&thread).map(|turn| (**turn).clone())
    }

    pub(super) fn presence(&self, thread: ThreadId) -> Option<Arc<ThreadPresence>> {
        self.presence.get(&thread).cloned()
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

    pub(super) fn presence(&self, thread: ThreadId) -> Option<Arc<ThreadPresence>> {
        self.live.borrow().presence.get(&thread).cloned()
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

    pub(super) fn apply_presence(&self, staged: HashMap<ThreadId, Option<Arc<ThreadPresence>>>) {
        if staged.is_empty() {
            return;
        }
        self.live.send_modify(|live| {
            let presence = &mut Arc::make_mut(live).presence;
            for (thread, update) in staged {
                match update {
                    Some(thread_presence) => {
                        presence.insert(thread, thread_presence);
                    }
                    None => {
                        presence.remove(&thread);
                    }
                }
            }
        });
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        self.live.send_modify(|live| {
            let live = Arc::make_mut(live);
            live.previews.remove(&thread);
            live.presence.remove(&thread);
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

    pub(super) fn harnesses_changed(&self) {
        drop(self.broadcast.updates.send(Change::Harnesses));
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
                threads::mark_read(tx, thread).await?;
                tx.after_views(move |views| {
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
