//! Shared, generation-safe idle harness LRU budget and idle lifecycle.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{sync::mpsc, time::Instant};
use viz_protocol::ThreadId;

use super::{
    Actor,
    execution::{Execution, PendingSteer, ReadyHarness},
    registry::Command,
};

/// Monotonic identity of one opened harness session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct SessionGeneration(u64);

impl SessionGeneration {
    pub(super) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug)]
struct IdleEntry {
    thread_id: ThreadId,
    generation: SessionGeneration,
    evict_tx: mpsc::UnboundedSender<Command>,
}

/// Process-wide LRU of warm idle harness sessions.
#[derive(Debug)]
pub(super) struct IdleBudget {
    max_idle: usize,
    #[expect(
        clippy::disallowed_types,
        reason = "synchronous in-memory idle harness LRU; never held across await"
    )]
    entries: std::sync::Mutex<VecDeque<IdleEntry>>,
}

impl IdleBudget {
    #[expect(
        clippy::disallowed_types,
        reason = "synchronous in-memory idle harness LRU; never held across await"
    )]
    pub(super) const fn new(max_idle: usize) -> Self {
        Self {
            max_idle,
            entries: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    /// Registers a warm idle session, evicting the oldest entries over budget
    /// via `Command::EvictIdle` after releasing the lock. Returns `None` when
    /// no warm idle sessions are allowed (`max_idle_harnesses == 0`).
    pub(super) fn register(
        self: &Arc<Self>,
        thread_id: ThreadId,
        generation: SessionGeneration,
        evict_tx: mpsc::UnboundedSender<Command>,
    ) -> Option<IdleRegistration> {
        if self.max_idle == 0 {
            return None;
        }
        let evicted = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|entry| entry.thread_id != thread_id);
            entries.push_back(IdleEntry {
                thread_id: thread_id.clone(),
                generation,
                evict_tx,
            });
            let mut evicted = Vec::new();
            while entries.len() > self.max_idle {
                if let Some(entry) = entries.pop_front() {
                    evicted.push(entry);
                }
            }
            evicted
        };
        for entry in evicted {
            if entry
                .evict_tx
                .send(Command::EvictIdle {
                    generation: entry.generation,
                })
                .is_err()
            {
                tracing::trace!(thread = %entry.thread_id, "idle eviction recipient went away");
            }
        }
        Some(IdleRegistration {
            budget: Arc::clone(self),
            thread_id,
            generation,
        })
    }
}

/// Removes its `(thread_id, generation)` entry from [`IdleBudget`] on drop.
#[derive(Debug)]
pub(super) struct IdleRegistration {
    budget: Arc<IdleBudget>,
    thread_id: ThreadId,
    generation: SessionGeneration,
}

impl Drop for IdleRegistration {
    fn drop(&mut self) {
        let mut entries = self
            .budget
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|entry| {
            !(entry.thread_id == self.thread_id && entry.generation == self.generation)
        });
    }
}

/// A ready warm harness and its optional deferred pending steer.
pub(super) struct Warm {
    pub(super) harness: ReadyHarness,
    pub(super) pending: Option<PendingSteer>,
    pub(super) idle: Option<IdleRegistration>,
}

impl Warm {
    pub(super) const fn new(harness: ReadyHarness, pending: Option<PendingSteer>) -> Self {
        Self {
            harness,
            pending,
            idle: None,
        }
    }

    pub(super) fn into_harness(self) -> ReadyHarness {
        let Self {
            harness,
            pending,
            idle,
        } = self;
        drop(pending);
        drop(idle);
        harness
    }
}

impl Actor {
    pub(super) fn effective_idle_timeout(&self, harness_id: &str) -> Duration {
        self.settings
            .harnesses
            .config(harness_id)
            .and_then(|config| config.idle_timeout_secs)
            .map_or(self.settings.idle_timeout, Duration::from_secs)
    }

    pub(super) async fn settle_idle(&mut self) {
        if matches!(self.execution, Execution::Halted(_)) {
            return;
        }
        self.emit_live(None, None);
        self.resolve_idle_waiters().await;
        self.idle_deadline = None;
        self.register_idle_harness().await;
    }

    pub(super) async fn resolve_idle_waiters(&mut self) {
        if self.waiters.has_thread() {
            let outcome = self.store.last_outcome(self.thread_id.clone()).await;
            self.waiters
                .resolve_thread(&outcome.map_err(|error| error.to_string()));
        }
    }

    async fn register_idle_harness(&mut self) {
        if self.cancel.is_cancelled() || self.pending_child.is_some() {
            return;
        }
        let (harness_id, generation) = match &self.execution {
            Execution::Warm(Warm {
                harness,
                pending: None,
                ..
            }) => (harness.harness_id.clone(), harness.generation),
            Execution::Cold
            | Execution::Opening(_)
            | Execution::Configuring(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Warm(Warm {
                pending: Some(_), ..
            })
            | Execution::Halted(_) => return,
        };
        let timeout = self.effective_idle_timeout(&harness_id);
        if timeout.is_zero() || self.settings.max_idle_harnesses == 0 {
            self.drop_idle_harness().await;
            return;
        }
        if let Execution::Warm(warm) = &mut self.execution {
            warm.idle = None;
        }
        let Some(registration) =
            self.idle_budget
                .register(self.thread_id.clone(), generation, self.commands_tx.clone())
        else {
            self.drop_idle_harness().await;
            return;
        };
        if let Execution::Warm(warm) = &mut self.execution {
            warm.idle = Some(registration);
            self.idle_deadline = Some(Instant::now() + timeout);
        }
    }

    pub(super) async fn on_evict_idle(&mut self, generation: SessionGeneration) {
        let matches = matches!(
            &self.execution,
            Execution::Warm(Warm {
                harness,
                pending: None,
                ..
            }) if harness.generation == generation
        );
        if matches {
            self.drop_idle_harness().await;
        }
    }

    pub(super) async fn drop_idle_harness(&mut self) {
        let had_harness = matches!(self.execution, Execution::Warm(_));
        let pending = match std::mem::replace(&mut self.execution, Execution::Cold) {
            Execution::Warm(Warm {
                harness,
                pending,
                idle,
            }) => {
                drop(idle);
                drop(harness);
                pending
            }
            other @ (Execution::Cold
            | Execution::Opening(_)
            | Execution::Configuring(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Halted(_)) => {
                self.execution = other;
                None
            }
        };
        let discarded_pending = pending.is_some();
        if let Some(pending) = pending {
            self.discard_pending_steer(&pending);
        }
        let had_metadata = !self.options.is_empty() || !self.slash_commands.is_empty();
        self.options.clear();
        self.slash_commands.clear();
        self.idle_deadline = None;
        if had_harness || had_metadata {
            self.emit_live(Some(Vec::new()), Some(Vec::new()));
        }
        if discarded_pending {
            Box::pin(self.settle_idle()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eviction(rx: &mut mpsc::UnboundedReceiver<Command>) -> SessionGeneration {
        let Command::EvictIdle { generation } = rx.try_recv().expect("eviction command") else {
            panic!("expected an idle eviction command");
        };
        generation
    }

    #[test]
    fn max_idle_zero_releases_immediately() {
        let budget = Arc::new(IdleBudget::new(0));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let registration = budget.register(ThreadId::new(), SessionGeneration(1), tx);
        assert!(registration.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn lru_eviction_order_with_cap_two() {
        let budget = Arc::new(IdleBudget::new(2));
        let (a_tx, mut a_rx) = mpsc::unbounded_channel();
        let (b_tx, mut b_rx) = mpsc::unbounded_channel();
        let (c_tx, mut c_rx) = mpsc::unbounded_channel();
        let (d_tx, mut d_rx) = mpsc::unbounded_channel();
        let (first, second, third, fourth) = (
            ThreadId::new(),
            ThreadId::new(),
            ThreadId::new(),
            ThreadId::new(),
        );
        let (gen_first, gen_second, gen_third, gen_fourth) = (
            SessionGeneration(1),
            SessionGeneration(2),
            SessionGeneration(3),
            SessionGeneration(4),
        );
        let _first_guard = budget
            .register(first, gen_first, a_tx)
            .expect("first registers");
        let second_guard = budget
            .register(second.clone(), gen_second, b_tx)
            .expect("second registers");
        let _third_guard = budget
            .register(third, gen_third, c_tx)
            .expect("third registers");
        assert_eq!(
            eviction(&mut a_rx),
            gen_first,
            "inserting third evicts first"
        );
        assert!(b_rx.try_recv().is_err());

        drop(second_guard);
        let (reborn_tx, mut reborn_rx) = mpsc::unbounded_channel();
        let _reborn_guard = budget
            .register(second, gen_second, reborn_tx)
            .expect("re-registering second succeeds");
        let _fourth_guard = budget
            .register(fourth, gen_fourth, d_tx)
            .expect("fourth registers");
        assert_eq!(
            eviction(&mut c_rx),
            gen_third,
            "re-registering second refreshes its recency, so inserting fourth evicts third"
        );
        assert!(reborn_rx.try_recv().is_err());
        assert!(d_rx.try_recv().is_err());
        assert!(a_rx.try_recv().is_err());
    }

    #[test]
    fn raii_drop_removes_entry_and_frees_capacity() {
        let budget = Arc::new(IdleBudget::new(2));
        let (a_tx, mut a_rx) = mpsc::unbounded_channel();
        let (b_tx, mut b_rx) = mpsc::unbounded_channel();
        let (c_tx, mut c_rx) = mpsc::unbounded_channel();
        let (d_tx, mut d_rx) = mpsc::unbounded_channel();
        let (ga, gb, gc, gd) = (
            SessionGeneration(1),
            SessionGeneration(2),
            SessionGeneration(3),
            SessionGeneration(4),
        );
        let a_guard = budget
            .register(ThreadId::new(), ga, a_tx)
            .expect("a registers");
        let _b_guard = budget
            .register(ThreadId::new(), gb, b_tx)
            .expect("b registers");
        drop(a_guard);
        let _c_guard = budget
            .register(ThreadId::new(), gc, c_tx)
            .expect("c registers");
        assert!(a_rx.try_recv().is_err());
        assert!(b_rx.try_recv().is_err());
        assert!(c_rx.try_recv().is_err());
        let _d_guard = budget
            .register(ThreadId::new(), gd, d_tx)
            .expect("d registers");
        assert_eq!(
            eviction(&mut b_rx),
            gb,
            "dropping A freed room for C so D evicts B"
        );
        assert!(c_rx.try_recv().is_err());
        assert!(d_rx.try_recv().is_err());
    }

    #[test]
    fn reregistering_thread_with_new_generation_replaces_stale_entry() {
        let budget = Arc::new(IdleBudget::new(1));
        let thread = ThreadId::new();
        let (old_tx, mut old_rx) = mpsc::unbounded_channel();
        let (new_tx, mut new_rx) = mpsc::unbounded_channel();
        let (other_tx, mut other_rx) = mpsc::unbounded_channel();
        let (old_gen, new_gen) = (SessionGeneration(1), SessionGeneration(2));
        let old_guard = budget
            .register(thread.clone(), old_gen, old_tx)
            .expect("old generation registers");
        let _new_guard = budget
            .register(thread, new_gen, new_tx)
            .expect("new generation registers");
        assert!(old_rx.try_recv().is_err());
        drop(old_guard);
        let _other_guard = budget
            .register(ThreadId::new(), SessionGeneration(3), other_tx)
            .expect("other registers");
        assert_eq!(
            eviction(&mut new_rx),
            new_gen,
            "the stale guard's drop must not remove the replacement entry"
        );
        assert!(other_rx.try_recv().is_err());
        assert!(old_rx.try_recv().is_err());
    }
}
