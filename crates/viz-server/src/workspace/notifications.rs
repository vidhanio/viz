//! Thread watches, zero-SQLite live delta fan-out, and monotonic workspace
//! entity revision notifications.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::broadcast;
use viz_protocol::{LiveDelta, TaskId};

use super::{Workspace, sql::exec, store};
use crate::{
    error::Error,
    wire::{LiveTurn, ThreadId},
};

/// One committed entity change advancing the workspace's monotonic revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntityChange {
    ThreadUpsert(ThreadId),
    ThreadRemoved(ThreadId),
    ProjectUpsert(String),
    ProjectRemoved(String),
    DraftUpsert(viz_protocol::DraftId),
    DraftRemoved(viz_protocol::DraftId),
    TaskUpsert(TaskId),
    TaskRemoved(TaskId),
    Resync,
}

#[derive(Debug, Clone)]
pub(crate) enum Change {
    /// Live uncommitted ACP tail delta for a watched thread (zero SQLite or Git
    /// work required on delivery).
    Live {
        thread: ThreadId,
        delta: Arc<LiveDelta>,
    },
    /// Persisted entries or thread state changed for `thread`.
    Thread(ThreadId),
    /// A run settled on `thread` (wakes `wait_run` and refreshes watchers).
    Settled(ThreadId),
    /// Committed workspace directory mutation advancing `rev` from `base_rev`.
    Entity {
        base_rev: u64,
        rev: u64,
        change: EntityChange,
    },
    GitActivity,
    Harnesses,
}

/// A counted app watch, including while it is in flight from the SQLite writer.
pub(crate) struct WatchLease {
    updates: Arc<Updates>,
    thread: ThreadId,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        let mut views = self.updates.views.lock().expect("thread views poisoned");
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            views.watches.entry(self.thread)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
                tracing::trace!(thread = %self.thread, "last app watch released");
            }
        }
    }
}

#[derive(Default)]
struct Views {
    /// Trimmed live snapshot per thread (computed once at publish time instead
    /// of re-trimming per watcher).
    preview_live: HashMap<ThreadId, LiveTurn>,
    watches: HashMap<ThreadId, usize>,
}

pub(super) struct Updates {
    changes: broadcast::Sender<Change>,
    views: Mutex<Views>,
    rev: Mutex<u64>,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            changes: broadcast::channel(1024).0,
            views: Mutex::default(),
            rev: Mutex::new(1),
        }
    }
}

impl Updates {
    /// Updates the in-memory live snapshot for `thread` and computes the
    /// trimmed [`LiveDelta`] once for all watchers without cloning raw turns.
    pub(super) fn live(&self, thread: ThreadId, live: Option<LiveTurn>) -> Option<Arc<LiveDelta>> {
        let preview = live.map(store::live_preview);
        let mut views = self.views.lock().expect("thread views poisoned");
        let prior = views.preview_live.get(&thread);
        let changed = prior != preview.as_ref();
        let delta = changed.then(|| Arc::new(LiveDelta::between(prior, preview.as_ref())));
        if let Some(preview) = preview {
            views.preview_live.insert(thread, preview);
        } else {
            views.preview_live.remove(&thread);
        }
        drop(views);
        delta
    }

    pub(super) fn latest(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.views
            .lock()
            .expect("thread views poisoned")
            .preview_live
            .get(&thread)
            .cloned()
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        let mut views = self.views.lock().expect("thread views poisoned");
        views.preview_live.remove(&thread);
        views.watches.remove(&thread);
    }

    fn open_watch(self: Arc<Self>, thread: ThreadId) -> WatchLease {
        *self
            .views
            .lock()
            .expect("thread views poisoned")
            .watches
            .entry(thread)
            .or_default() += 1;
        WatchLease {
            updates: self,
            thread,
        }
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.views
            .lock()
            .expect("thread views poisoned")
            .watches
            .contains_key(&thread)
    }

    pub(super) fn git_activity(&self) {
        let _ = self.changes.send(Change::GitActivity);
    }
}

impl Workspace {
    /// Current monotonic workspace revision.
    ///
    /// Snapshot queries (`threads.list`, `projects.list`, `tasks.list`) read
    /// this BEFORE querying SQLite so any mutation committing concurrently
    /// emits a delta with `rev > snapshot.rev` that clients replay
    /// idempotently rather than skipping.
    pub(crate) fn revision(&self) -> u64 {
        *self
            .updates
            .rev
            .lock()
            .expect("workspace revision poisoned")
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.updates.changes.subscribe()
    }

    pub(crate) fn emit_entity(&self, change: EntityChange) {
        let mut rev = self
            .updates
            .rev
            .lock()
            .expect("workspace revision poisoned");
        let base_rev = *rev;
        *rev += 1;
        let _ = self.updates.changes.send(Change::Entity {
            base_rev,
            rev: *rev,
            change,
        });
    }

    pub(super) fn live_delta(&self, thread: ThreadId, delta: Arc<LiveDelta>) {
        let _ = self.updates.changes.send(Change::Live { thread, delta });
    }

    pub(super) fn changed(&self, thread: Option<ThreadId>) {
        if let Some(thread) = thread {
            let _ = self.updates.changes.send(Change::Thread(thread));
        } else {
            self.emit_entity(EntityChange::Resync);
        }
    }

    pub(super) fn harnesses_changed(&self) {
        let _ = self.updates.changes.send(Change::Harnesses);
    }

    pub(super) fn relist(&self, thread: ThreadId) {
        let _ = self.updates.changes.send(Change::Thread(thread));
        self.emit_entity(EntityChange::ThreadUpsert(thread));
    }

    pub(super) fn settled(&self, thread: ThreadId) {
        let _ = self.updates.changes.send(Change::Settled(thread));
        self.emit_entity(EntityChange::ThreadUpsert(thread));
    }

    pub(super) fn thread_removed(&self, thread: ThreadId) {
        let _ = self.updates.changes.send(Change::Settled(thread));
        self.emit_entity(EntityChange::ThreadRemoved(thread));
    }

    pub(super) fn project_changed(&self, path: String) {
        self.emit_entity(EntityChange::ProjectUpsert(path));
    }

    pub(super) fn project_removed(&self, path: String) {
        self.emit_entity(EntityChange::ProjectRemoved(path));
    }

    pub(crate) fn task_upserted(&self, task: TaskId, parent: Option<ThreadId>) {
        self.emit_entity(EntityChange::TaskUpsert(task));
        if let Some(parent) = parent {
            self.emit_entity(EntityChange::ThreadUpsert(parent));
        }
    }

    pub(crate) fn task_removed(&self, task: TaskId, parent: Option<ThreadId>) {
        self.emit_entity(EntityChange::TaskRemoved(task));
        if let Some(parent) = parent {
            self.emit_entity(EntityChange::ThreadUpsert(parent));
        }
    }

    pub(crate) fn workspace_resync(&self) {
        self.emit_entity(EntityChange::Resync);
    }

    pub(crate) async fn open_watch(
        self: &Arc<Self>,
        thread: ThreadId,
    ) -> Result<WatchLease, Error> {
        let workspace = Arc::clone(self);
        self.db
            .write(move |conn| {
                store::require(conn, thread)?;
                let cleared = exec(
                    conn,
                    "UPDATE threads SET unread = 0 WHERE id = ?1 AND unread = 1",
                    [thread.into()],
                )?;
                let lease = Arc::clone(&workspace.updates).open_watch(thread);
                workspace.pull_due.notify_one();
                if cleared != 0 {
                    workspace.relist(thread);
                }
                Ok(lease)
            })
            .await
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.updates.is_watched(thread)
    }
}
