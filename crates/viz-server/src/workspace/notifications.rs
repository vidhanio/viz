//! Thread watches, zero-SQLite live delta fan-out, and monotonic workspace
//! entity revision notifications.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{
    cell::Cell,
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::broadcast;
use viz_protocol::{LiveDelta, TaskId};

use super::{
    Workspace,
    store::{self, StoredThread},
};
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
        update: Arc<LiveUpdate>,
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
    Harnesses,
}

/// Captures the live delta and its source versions under the view lock.
#[derive(Debug)]
pub(crate) struct LiveUpdate {
    pub base: u64,
    pub revision: u64,
    pub next: u64,
    pub delta: LiveDelta,
}

/// A counted app watch, including while it is in flight from the SQLite writer.
pub(crate) struct WatchLease {
    updates: Arc<Updates>,
    thread: ThreadId,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        let mut views = self.updates.views.lock().expect("workspace lock poisoned");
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
    preview_live: HashMap<ThreadId, (u64, LiveTurn)>,
    live_revision: u64,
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
    pub(super) fn live(&self, thread: ThreadId, live: Option<LiveTurn>) -> Option<Arc<LiveUpdate>> {
        let preview = live.map(store::live_preview);
        let mut views = self.views.lock().expect("workspace lock poisoned");
        let prior = views.preview_live.get(&thread);
        let base = prior.map_or(0, |(version, _)| *version);
        let prior = prior.map(|(_, live)| live);
        if prior == preview.as_ref() {
            return None;
        }
        let delta = LiveDelta::between(prior, preview.as_ref());
        views.live_revision += 1;
        let revision = views.live_revision;
        let next = if let Some(preview) = preview {
            views.preview_live.insert(thread, (revision, preview));
            revision
        } else {
            views.preview_live.remove(&thread);
            0
        };
        drop(views);
        Some(Arc::new(LiveUpdate {
            base,
            revision,
            next,
            delta,
        }))
    }

    pub(super) fn latest(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.live_snapshot(thread).2
    }

    /// Reads the source watermark, baseline identity, and live value
    /// atomically.
    pub(super) fn live_snapshot(&self, thread: ThreadId) -> (u64, u64, Option<LiveTurn>) {
        let views = self.views.lock().expect("thread views poisoned");
        let (version, live) = views
            .preview_live
            .get(&thread)
            .map_or((0, None), |(version, live)| (*version, Some(live.clone())));
        (views.live_revision, version, live)
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        let mut views = self.views.lock().expect("workspace lock poisoned");
        views.preview_live.remove(&thread);
        views.watches.remove(&thread);
    }

    fn open_watch(self: Arc<Self>, thread: ThreadId) -> WatchLease {
        *self
            .views
            .lock()
            .expect("workspace lock poisoned")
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
            .expect("workspace lock poisoned")
            .watches
            .contains_key(&thread)
    }
}

tokio::task_local! {
    static MUTATION_REVISION: Cell<Option<u64>>;
}

/// Captures the revision published by the in-flight RPC. Unrelated calls can
/// publish between storage completion and reply serialization.
pub(crate) async fn capture_revision<T>(call: impl Future<Output = T>) -> (T, Option<u64>) {
    MUTATION_REVISION
        .scope(Cell::new(None), async {
            let result = call.await;
            (result, MUTATION_REVISION.with(Cell::get))
        })
        .await
}

pub(super) fn record_revision(revision: u64) {
    let _ = MUTATION_REVISION.try_with(|current| current.set(Some(revision)));
}

impl Workspace {
    /// Publishes a committed mutation while the writer still owns its place in
    /// the queue. A caller dropping its reply cannot drop the revision.
    pub(crate) async fn write_and_publish<T: Send + 'static>(
        self: &Arc<Self>,
        write: impl for<'a, 'db> FnOnce(
            &'a mut toasty::Transaction<'db>,
        )
            -> futures_util::future::BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
        publish: impl FnOnce(&Self, &T) + Send + 'static,
    ) -> Result<T, Error> {
        let workspace = Arc::clone(self);
        self.db
            .orm_write(async move |mut db| {
                let result =
                    super::sql::orm_transaction(&mut db, async |tx| write(tx).await).await?;
                publish(&workspace, &result);
                Ok(result)
            })
            .await
    }

    /// Current monotonic workspace revision.
    ///
    /// Standalone lists read this before querying. The workspace subscription
    /// brackets its collection reads with this revision and retries if any
    /// mutation was published in between. A commit whose notification is
    /// still pending arrives as a subsequent idempotent entity delta.
    pub(crate) fn revision(&self) -> u64 {
        *self.updates.rev.lock().expect("workspace lock poisoned")
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.updates.changes.subscribe()
    }

    pub(crate) fn emit_entity(&self, change: EntityChange) {
        let mut rev = self.updates.rev.lock().expect("workspace lock poisoned");
        let base_rev = *rev;
        *rev += 1;
        record_revision(*rev);
        let _ = self.updates.changes.send(Change::Entity {
            base_rev,
            rev: *rev,
            change,
        });
    }

    pub(super) fn live_delta(&self, thread: ThreadId, update: Arc<LiveUpdate>) {
        let _ = self.updates.changes.send(Change::Live { thread, update });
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
            .orm_write(async move |mut db| {
                let mut record = StoredThread::require(&mut db, thread).await?;
                let cleared = record.unread;
                if cleared {
                    record.update().unread(false).exec(&mut db).await?;
                }
                let lease = Arc::clone(&workspace.updates).open_watch(thread);
                if cleared {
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
