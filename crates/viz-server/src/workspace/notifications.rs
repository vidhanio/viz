//! Thread watches, zero-SQLite live delta fan-out, and monotonic workspace
//! entity revision notifications.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::broadcast;
use viz_protocol::LiveDelta;

use super::{Workspace, store};
use crate::{
    error::Error,
    wire::{LiveTurn, ThreadId},
};

#[derive(Debug, Clone)]
pub(crate) enum Change {
    Committed(Arc<super::journal::Record>),
    Watermark(u64),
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
    Harnesses,
}

/// Captures the live delta and its source versions under the view lock.
#[derive(Debug)]
pub(crate) struct LiveUpdate {
    pub base: u64,
    pub revision: u64,
    pub committed: u64,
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
    preview_live: HashMap<ThreadId, (u64, u64, LiveTurn)>,
    live_revision: u64,
    watches: HashMap<ThreadId, usize>,
}

pub(super) struct Updates {
    changes: broadcast::Sender<Change>,
    views: Mutex<Views>,
    committed: Arc<AtomicU64>,
}

impl Updates {
    pub(super) fn new(changes: broadcast::Sender<Change>, committed: Arc<AtomicU64>) -> Self {
        Self {
            changes,
            views: Mutex::default(),
            committed,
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
        let base = prior.map_or(0, |(version, _, _)| *version);
        let prior = prior.map(|(_, _, live)| live);
        if prior == preview.as_ref() {
            return None;
        }
        let delta = LiveDelta::between(prior, preview.as_ref());
        let committed = self.committed.load(Ordering::Acquire);
        views.live_revision += 1;
        let revision = views.live_revision;
        let next = if let Some(preview) = preview {
            views
                .preview_live
                .insert(thread, (revision, committed, preview));
            revision
        } else {
            views.preview_live.remove(&thread);
            0
        };
        drop(views);
        Some(Arc::new(LiveUpdate {
            base,
            revision,
            committed,
            next,
            delta,
        }))
    }

    pub(super) fn latest(&self, thread: ThreadId) -> Option<LiveTurn> {
        self.live_snapshot(thread).3
    }

    /// Reads the source watermark, baseline identity, and live value
    /// atomically.
    pub(super) fn live_snapshot(&self, thread: ThreadId) -> (u64, u64, u64, Option<LiveTurn>) {
        let views = self.views.lock().expect("thread views poisoned");
        let (version, committed, live) = views.preview_live.get(&thread).map_or_else(
            || (0, self.committed.load(Ordering::Acquire), None),
            |(version, committed, live)| (*version, *committed, Some(live.clone())),
        );
        (views.live_revision, version, committed, live)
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

impl Workspace {
    /// Current workspace revision. Every committed workspace change advances
    /// it after its commit, from the writer thread, so a revision read after a
    /// write returns covers that write.
    pub(crate) fn revision(&self) -> u64 {
        self.journal.revision()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.updates.changes.subscribe()
    }

    pub(super) fn live_delta(&self, thread: ThreadId, update: Arc<LiveUpdate>) {
        let _ = self.updates.changes.send(Change::Live { thread, update });
    }

    pub(super) fn changed(&self, thread: Option<ThreadId>) {
        if let Some(thread) = thread {
            let _ = self.updates.changes.send(Change::Thread(thread));
        }
    }

    pub(super) fn harnesses_changed(&self) {
        let _ = self.updates.changes.send(Change::Harnesses);
    }

    pub(super) fn relist(&self, thread: ThreadId) {
        self.changed(Some(thread));
    }

    pub(super) fn settled(&self, thread: ThreadId) {
        let _ = self.updates.changes.send(Change::Settled(thread));
        self.workers.wake(thread);
    }

    /// Counts an app watching `thread`, which also reads it.
    pub(crate) async fn open_watch(
        self: &Arc<Self>,
        thread: ThreadId,
    ) -> Result<WatchLease, Error> {
        let ws = Arc::clone(self);
        let lease = Arc::clone(&self.updates).open_watch(thread);
        self.db
            .write(move |tx| {
                if store::mark_read(tx, thread)? {
                    tx.after(move || ws.relist(thread));
                }
                Ok(())
            })
            .await?;
        Ok(lease)
    }
}
