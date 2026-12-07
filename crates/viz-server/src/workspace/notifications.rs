//! Thread watches, zero-SQLite live delta fan-out, and monotonic workspace
//! entity revision notifications.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{collections::HashMap, sync::Arc};

use tokio::sync::{broadcast, oneshot, watch};
use viz_protocol::LiveDelta;

use super::{Workspace, store, transcript};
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

/// Captures the live delta and its source versions in writer order.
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
    workspace: Arc<Workspace>,
    thread: ThreadId,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        self.workspace.db.close_watch(self.thread);
    }
}

/// A published view of the latest live previews and their journal watermark.
#[derive(Clone)]
pub(super) struct LiveViews {
    previews: HashMap<ThreadId, LivePreview>,
    live_revision: u64,
    pub(super) committed: u64,
}

#[derive(Clone)]
struct LivePreview {
    version: u64,
    committed: u64,
    turn: Arc<LiveTurn>,
}

impl LiveViews {
    pub(super) fn new(committed: u64) -> Self {
        Self {
            previews: HashMap::new(),
            live_revision: 0,
            committed,
        }
    }

    pub(super) fn snapshot(&self, thread: ThreadId) -> (u64, u64, u64, Option<LiveTurn>) {
        let (version, committed, live) = self.previews.get(&thread).map_or_else(
            || (0, self.committed, None),
            |preview| {
                (
                    preview.version,
                    preview.committed,
                    Some((*preview.turn).clone()),
                )
            },
        );
        (self.live_revision, version, committed, live)
    }
}

/// The writer owns watch counts and publishes preview snapshots in commit
/// order. Readers take an Arc and release the watch borrow before using it.
pub(super) struct Views {
    live: watch::Sender<Arc<LiveViews>>,
    watches: HashMap<ThreadId, usize>,
}

impl Views {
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

    /// Trims and diffs each live turn once, outside the watch borrow.
    pub(super) fn live(&self, thread: ThreadId, live: Option<LiveTurn>) -> Option<Arc<LiveUpdate>> {
        let preview = live.map(transcript::live_preview);
        let current = Arc::clone(&self.live.borrow());
        let prior = current.previews.get(&thread);
        let base = prior.map_or(0, |prior| prior.version);
        let prior = prior.map(|prior| prior.turn.as_ref());
        if prior == preview.as_ref() {
            return None;
        }
        let committed = current.committed;
        let revision = current.live_revision + 1;
        let delta = LiveDelta::between(prior, preview.as_ref());
        drop(current);

        let next = preview.as_ref().map_or(0, |_| revision);
        self.live.send_modify(|live| {
            let live = Arc::make_mut(live);
            live.live_revision = revision;
            if let Some(turn) = preview {
                live.previews.insert(
                    thread,
                    LivePreview {
                        version: revision,
                        committed,
                        turn: Arc::new(turn),
                    },
                );
            } else {
                live.previews.remove(&thread);
            }
        });
        Some(Arc::new(LiveUpdate {
            base,
            revision,
            committed,
            next,
            delta,
        }))
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        self.live.send_modify(|live| {
            Arc::make_mut(live).previews.remove(&thread);
        });
    }

    fn open_watch(&mut self, thread: ThreadId) {
        *self.watches.entry(thread).or_default() += 1;
    }

    pub(super) fn close_watch(&mut self, thread: ThreadId) {
        let entry = self.watches.get_mut(&thread).expect("registered watch");
        *entry -= 1;
        if *entry == 0 {
            self.watches.remove(&thread);
        }
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.watches.contains_key(&thread)
    }
}

impl Workspace {
    /// Current workspace revision. Every committed workspace change advances
    /// it after its commit, from the writer thread, so a revision read after a
    /// write returns covers that write.
    pub(crate) fn revision(&self) -> u64 {
        self.db.revision()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.journal.updates.subscribe()
    }

    pub(super) fn live_delta(&self, thread: ThreadId, update: Arc<LiveUpdate>) {
        let _ = self.journal.updates.send(Change::Live { thread, update });
    }

    pub(super) fn changed(&self, thread: Option<ThreadId>) {
        if let Some(thread) = thread {
            let _ = self.journal.updates.send(Change::Thread(thread));
        }
    }

    pub(super) fn harnesses_changed(&self) {
        let _ = self.journal.updates.send(Change::Harnesses);
    }

    pub(super) fn relist(&self, thread: ThreadId) {
        self.changed(Some(thread));
    }

    pub(super) fn settled(&self, thread: ThreadId) {
        let _ = self.journal.updates.send(Change::Settled(thread));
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
                let changed = store::mark_read(tx, thread).await?;
                tx.after_views(move |views| {
                    if changed {
                        ws.relist(thread);
                    }
                    views.open_watch(thread);
                    let _ = opened.send(WatchLease {
                        workspace: ws,
                        thread,
                    });
                });
                Ok(())
            })
            .await?;
        lease.await.map_err(|_| Error::WriterStopped)
    }
}
