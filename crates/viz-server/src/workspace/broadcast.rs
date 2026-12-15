//! Transactional projection, thread watches, and live delta fan-out.
//!
//! A commit publishes its live views, then its records, so a reader pinned
//! between two commits sees rows, views and records that agree.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    db::Snapshot,
    delegations,
    dirty::{Key, Work},
    drafts, projects, threads, transcript,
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
    pub(super) checkout_paths: Notify,
    pub(super) updates: broadcast::Sender<Change>,
    environment: String,
    names: HashMap<String, String>,
}

impl Publication {
    pub(super) fn new(environment: String, harnesses: &BTreeMap<String, HarnessConfig>) -> Self {
        Self {
            checkout_paths: Notify::new(),
            updates: broadcast::channel(BROADCAST_CAPACITY).0,
            environment,
            names: harnesses
                .iter()
                .filter_map(|(id, harness)| Some((id.clone(), harness.name.clone()?)))
                .collect(),
        }
    }

    /// What `key` shows in `at`, or nothing for an entry that is gone.
    pub(super) async fn project(
        &self,
        at: &mut Snapshot<'_>,
        key: Key,
    ) -> Result<Option<Scoped>, Error> {
        let directory = match key {
            Key::Project(path) => projects::StoredProject::find(at.db, &path).await?.map_or(
                WorkspaceChange::ProjectRemoved { project: path },
                |project| WorkspaceChange::ProjectUpsert {
                    project: Box::new(project.into_project(&at.live.checkouts)),
                },
            ),
            Key::Summary(thread) => threads::thread_row(at.db, thread).await?.map_or(
                WorkspaceChange::ThreadRemoved { thread },
                |record| WorkspaceChange::ThreadUpsert {
                    thread: Box::new(self.summary(record, &at.live.checkouts)),
                },
            ),
            Key::State(thread) => {
                let change = match self.state(at, thread).await {
                    Ok(state) => ThreadChange::State(Box::new(state)),
                    Err(Error::NoThread(_)) => ThreadChange::Reset,
                    Err(error) => return Err(error),
                };
                return Ok(Some((Some(thread), Payload::Thread(change))));
            }
            Key::Entry(entry) => {
                return Ok(transcript::changed_entry(at.db, entry).await?.map(
                    |(thread, entry)| {
                        (
                            Some(thread),
                            Payload::Thread(ThreadChange::Upsert(vec![entry])),
                        )
                    },
                ));
            }
            Key::Draft(draft) => drafts::summary(at.db, draft).await?.map_or(
                WorkspaceChange::DraftRemoved { draft },
                |draft| WorkspaceChange::DraftSummaryUpsert {
                    draft: Box::new(draft),
                },
            ),
            Key::Child(thread) => delegations::read_child(at.db, thread).await?.map_or(
                WorkspaceChange::ChildRemoved { thread },
                |task| WorkspaceChange::ChildUpsert {
                    child: Box::new(self.child(at.live, &task)),
                },
            ),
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

    /// A thread's state as a subscription shows it: within the wire budget,
    /// with its live preview streamed apart.
    pub(super) async fn state(
        &self,
        at: &mut Snapshot<'_>,
        thread: ThreadId,
    ) -> Result<ThreadState, Error> {
        let mut state = at.thread_state(thread).await?;
        Self::retain_budget(&mut state.options, 256 * limits::KIB);
        Self::retain_budget(&mut state.commands, 128 * limits::KIB);
        Self::retain_budget(&mut state.subagents, 64 * limits::KIB);
        Ok(state)
    }

    /// Keeps the leading `items` whose encodings fit in `budget` bytes.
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

    fn child(&self, live: &LiveViews, task: &super::DelegatedRun) -> viz_protocol::ChildThread {
        let reachable =
            task.environment == self.environment || live.peers.contains(&task.environment);
        let mut child = task.wire(reachable);
        for text in [&mut child.result, &mut child.error].into_iter().flatten() {
            text.truncate(text.floor_char_boundary(16 * limits::KIB));
        }
        child
    }

    /// Every directory row `at` shows.
    pub(super) async fn directory(
        &self,
        at: &mut Snapshot<'_>,
    ) -> Result<Vec<WorkspaceChange>, Error> {
        let checkouts = &at.live.checkouts;
        let projects = projects::project_rows(at.db, checkouts)
            .await?
            .into_iter()
            .map(|row| WorkspaceChange::ProjectUpsert {
                project: Box::new(row),
            });
        let threads = threads::thread_rows(at.db, None, None)
            .await?
            .into_iter()
            .map(|row| WorkspaceChange::ThreadUpsert {
                thread: Box::new(self.summary(row, checkouts)),
            });
        let children = delegations::all_children(at.db)
            .await?
            .into_iter()
            .map(|task| WorkspaceChange::ChildUpsert {
                child: Box::new(self.child(at.live, &task)),
            });
        let drafts = drafts::summaries(at.db)
            .await?
            .into_iter()
            .map(|draft: DraftSummary| WorkspaceChange::DraftSummaryUpsert {
                draft: Box::new(draft),
            });
        Ok(projects
            .chain(threads)
            .chain(children)
            .chain(drafts)
            .collect())
    }
}

impl Snapshot<'_> {
    /// `thread`'s whole state with its live work and subagents, never
    /// trimmed; its live preview is left to the caller.
    pub(super) async fn thread_state(&mut self, thread: ThreadId) -> Result<ThreadState, Error> {
        let mut state = threads::state_row(self.db, thread, &self.live.checkouts).await?;
        if let Some(presence) = self.live.presence(thread) {
            presence.overlay(&mut state);
        }
        Ok(state)
    }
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

/// What the writer publishes in memory with each commit: live previews,
/// presence, checkout heads and reachable peers, as of revision `committed`.
/// Each part is shared, so a transaction copies the whole cheaply and
/// replaces only the parts it changes.
#[derive(Clone, Default)]
pub(super) struct LiveViews {
    pub(super) committed: u64,
    pub(super) previews: Arc<HashMap<ThreadId, Arc<LiveTurn>>>,
    pub(super) presence: Arc<HashMap<ThreadId, Arc<ThreadPresence>>>,
    pub(super) checkouts: Arc<super::git::Checkouts>,
    pub(super) peers: Arc<HashSet<String>>,
}

impl LiveViews {
    pub(super) fn preview(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.previews.get(&thread).map(|turn| (**turn).clone())
    }

    pub(super) fn presence(&self, thread: ThreadId) -> Option<Arc<ThreadPresence>> {
        self.presence.get(&thread).cloned()
    }
}

/// The writer's views: the live views it last published, and how many apps
/// watch each thread.
pub(super) struct Views {
    live: watch::Sender<LiveViews>,
    /// How many apps watch each thread. Shared, so a transaction reads the
    /// counts as they stood when it began.
    watches: Arc<HashMap<ThreadId, usize>>,
}

impl Views {
    pub(super) fn new(live: watch::Sender<LiveViews>) -> Self {
        Self {
            live,
            watches: Arc::default(),
        }
    }

    pub(super) fn published(&self) -> LiveViews {
        self.live.borrow().clone()
    }

    /// Replaces the published live views in one step.
    pub(super) fn publish(&self, live: LiveViews) {
        self.live.send_replace(live);
    }

    /// The threads apps watch now.
    pub(super) fn watches(&self) -> Arc<HashMap<ThreadId, usize>> {
        Arc::clone(&self.watches)
    }

    fn open_watch(&mut self, thread: ThreadId) {
        *Arc::make_mut(&mut self.watches).entry(thread).or_default() += 1;
    }

    pub(super) fn close_watch(&mut self, thread: ThreadId) -> bool {
        let watches = Arc::make_mut(&mut self.watches);
        let Some(entry) = watches.get_mut(&thread) else {
            return false;
        };
        *entry -= 1;
        if *entry == 0 {
            watches.remove(&thread);
        }
        true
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
            .write(move |mut tx| async move {
                threads::mark_read(&mut tx, thread).await?;
                tx.after_commit(move |views| {
                    views.open_watch(thread);
                    drop(opened.send(WatchLease {
                        workspace: ws,
                        thread,
                    }));
                });
                tx.commit(())
            })
            .await?;
        lease.await.map_err(|error| {
            tracing::debug!(%error, "the database writer stopped before acknowledging a watch");
            Error::WriterStopped
        })
    }
}
