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

/// Monotonic identity of one continuous warm idle interval. A fresh ticket is
/// minted on every [`IdleBudget::register`] call so delayed eviction commands
/// from an earlier idle interval never match a later one on the same session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct IdleTicket(u64);

impl IdleTicket {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug)]
struct IdleEntry {
    thread_id: ThreadId,
    generation: SessionGeneration,
    ticket: IdleTicket,
    evict_tx: mpsc::UnboundedSender<IdleTicket>,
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

    /// Registers a warm idle session with a fresh [`IdleTicket`], evicting the
    /// oldest entries over budget after releasing the lock. Returns `None`
    /// when no warm idle sessions are allowed (`max_idle_harnesses == 0`).
    pub(super) fn register(
        self: &Arc<Self>,
        thread_id: ThreadId,
        generation: SessionGeneration,
        evict_tx: mpsc::UnboundedSender<IdleTicket>,
    ) -> Option<IdleRegistration> {
        let ticket = IdleTicket::next();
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
                ticket,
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
            if entry.evict_tx.send(entry.ticket).is_err() {
                tracing::trace!(thread = %entry.thread_id, "idle eviction recipient went away");
            }
        }
        Some(IdleRegistration {
            budget: Arc::clone(self),
            thread_id,
            generation,
            ticket,
        })
    }
}

/// Removes its `(thread_id, generation, ticket)` entry from [`IdleBudget`] on
/// drop.
#[derive(Debug)]
pub(super) struct IdleRegistration {
    budget: Arc<IdleBudget>,
    thread_id: ThreadId,
    generation: SessionGeneration,
    ticket: IdleTicket,
}

impl IdleRegistration {
    pub(super) const fn ticket(&self) -> IdleTicket {
        self.ticket
    }
}

impl Drop for IdleRegistration {
    fn drop(&mut self) {
        let mut entries = self
            .budget
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|entry| {
            !(entry.thread_id == self.thread_id
                && entry.generation == self.generation
                && entry.ticket == self.ticket)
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
        self.sync_idle_registration().await;
    }

    pub(super) async fn resolve_idle_waiters(&mut self) {
        if self.waiters.has_thread() {
            let outcome = self.store.last_outcome(self.thread_id.clone()).await;
            self.waiters
                .resolve_thread(&outcome.map_err(|error| error.to_string()));
        }
    }

    pub(super) fn clear_idle_registration(&mut self) {
        if let Execution::Warm(warm) = &mut self.execution {
            warm.idle = None;
        }
        self.idle_deadline = None;
    }

    pub(super) async fn sync_idle_registration(&mut self) {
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
            | Execution::Halted(_) => {
                self.clear_idle_registration();
                return;
            }
        };
        if self.cancel.is_cancelled() {
            self.clear_idle_registration();
            return;
        }
        if self.archived && self.pending_child.is_none() {
            self.drop_idle_harness().await;
            return;
        }
        if self.settle_barrier.is_some() || self.pending_child.is_some() {
            self.clear_idle_registration();
            return;
        }
        if matches!(&self.execution, Execution::Warm(Warm { idle: Some(_), .. })) {
            return;
        }
        let timeout = self.effective_idle_timeout(&harness_id);
        if timeout.is_zero() || self.settings.max_idle_harnesses == 0 {
            self.drop_idle_harness().await;
            return;
        }
        let Some(registration) =
            self.idle_budget
                .register(self.thread_id.clone(), generation, self.eviction_tx.clone())
        else {
            self.drop_idle_harness().await;
            return;
        };
        if let Execution::Warm(warm) = &mut self.execution {
            warm.idle = Some(registration);
        }
        self.idle_deadline = Instant::now().checked_add(timeout);
    }

    pub(super) async fn on_evict_idle(&mut self, ticket: IdleTicket) {
        let matches = matches!(
            &self.execution,
            Execution::Warm(Warm {
                pending: None,
                idle: Some(registration),
                ..
            }) if registration.ticket() == ticket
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

    fn eviction(rx: &mut mpsc::UnboundedReceiver<IdleTicket>) -> IdleTicket {
        rx.try_recv().expect("eviction ticket")
    }

    fn assert_no_eviction(rx: &mut mpsc::UnboundedReceiver<IdleTicket>) {
        match rx.try_recv() {
            Err(_) => {}
            Ok(ticket) => panic!("unexpected eviction ticket {ticket:?}"),
        }
    }

    #[test]
    fn max_idle_zero_releases_immediately() {
        let budget = Arc::new(IdleBudget::new(0));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let registration = budget.register(ThreadId::new(), SessionGeneration(1), tx);
        assert!(registration.is_none());
        assert_no_eviction(&mut rx);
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
        let first_guard = budget
            .register(first, gen_first, a_tx)
            .expect("first registers");
        let second_guard = budget
            .register(second.clone(), gen_second, b_tx)
            .expect("second registers");
        let third_guard = budget
            .register(third, gen_third, c_tx)
            .expect("third registers");
        assert_eq!(
            eviction(&mut a_rx),
            first_guard.ticket(),
            "inserting third evicts first"
        );
        assert_no_eviction(&mut b_rx);

        drop(second_guard);
        let (reborn_tx, mut reborn_rx) = mpsc::unbounded_channel();
        let reborn_guard = budget
            .register(second, gen_second, reborn_tx)
            .expect("re-registering second succeeds");
        let _fourth_guard = budget
            .register(fourth, gen_fourth, d_tx)
            .expect("fourth registers");
        assert_eq!(
            eviction(&mut c_rx),
            third_guard.ticket(),
            "re-registering second refreshes its recency, so inserting fourth evicts third"
        );
        assert_ne!(reborn_guard.ticket(), first_guard.ticket());
        assert_no_eviction(&mut reborn_rx);
        assert_no_eviction(&mut d_rx);
        assert_no_eviction(&mut a_rx);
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
        let b_guard = budget
            .register(ThreadId::new(), gb, b_tx)
            .expect("b registers");
        drop(a_guard);
        let _c_guard = budget
            .register(ThreadId::new(), gc, c_tx)
            .expect("c registers");
        assert_no_eviction(&mut a_rx);
        assert_no_eviction(&mut b_rx);
        assert_no_eviction(&mut c_rx);
        let _d_guard = budget
            .register(ThreadId::new(), gd, d_tx)
            .expect("d registers");
        assert_eq!(
            eviction(&mut b_rx),
            b_guard.ticket(),
            "dropping A freed room for C so D evicts B"
        );
        assert_no_eviction(&mut c_rx);
        assert_no_eviction(&mut d_rx);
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
        let old_ticket = old_guard.ticket();
        let new_guard = budget
            .register(thread, new_gen, new_tx)
            .expect("new generation registers");
        assert_no_eviction(&mut old_rx);
        drop(old_guard);
        let other_guard = budget
            .register(ThreadId::new(), SessionGeneration(3), other_tx)
            .expect("other registers");
        assert_eq!(
            eviction(&mut new_rx),
            new_guard.ticket(),
            "the stale guard's drop must not remove the replacement entry"
        );
        assert_ne!(new_guard.ticket(), old_ticket);
        assert_ne!(other_guard.ticket(), new_guard.ticket());
        assert_no_eviction(&mut other_rx);
        assert_no_eviction(&mut old_rx);
    }

    #[test]
    fn delayed_eviction_ticket_from_earlier_idle_interval_is_ignored() {
        let budget = Arc::new(IdleBudget::new(1));
        let first_thread = ThreadId::new();
        let generation = SessionGeneration(7);
        let (first_tx, mut first_rx) = mpsc::unbounded_channel();
        let (other_tx, mut other_rx) = mpsc::unbounded_channel();
        let first_guard = budget
            .register(first_thread.clone(), generation, first_tx.clone())
            .expect("interval one registers");
        let other_guard = budget
            .register(ThreadId::new(), SessionGeneration(8), other_tx)
            .expect("other registers");
        let delayed_ticket = eviction(&mut first_rx);
        assert_eq!(delayed_ticket, first_guard.ticket());

        drop(first_guard);
        let second_guard = budget
            .register(first_thread, generation, first_tx)
            .expect("same session re-registers in idle interval two");
        assert_ne!(second_guard.ticket(), delayed_ticket);
        // The actor's eviction guard only drops when the current registration
        // carries the delivered ticket.
        let would_evict =
            |registration: &IdleRegistration, ticket: IdleTicket| registration.ticket() == ticket;
        assert!(
            !would_evict(&second_guard, delayed_ticket),
            "interval one's delayed ticket must not evict interval two"
        );
        assert!(would_evict(&second_guard, second_guard.ticket()));
        assert_eq!(eviction(&mut other_rx), other_guard.ticket());
        assert_ne!(second_guard.ticket(), other_guard.ticket());
        drop(other_guard);
    }
}
