//! Per-actor idle harness lifetime.

use std::time::Duration;

use tokio::time::Instant;

use super::{
    Actor,
    execution::{Execution, ReadyHarness},
};

/// A warm harness session ready to accept the next turn.
pub(super) struct Warm {
    pub(super) harness: ReadyHarness,
}

impl Warm {
    pub(super) const fn new(harness: ReadyHarness) -> Self {
        Self { harness }
    }

    pub(super) fn into_harness(self) -> ReadyHarness {
        self.harness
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
        self.emit_live(None, None);
        self.resolve_idle_waiters().await;
        self.sync_idle_timer();
    }

    pub(super) async fn resolve_idle_waiters(&mut self) {
        if self.waiters.has_thread() {
            let outcome = self.store.last_outcome(self.thread_id.clone()).await;
            self.waiters
                .resolve_thread(&outcome.map_err(|error| error.to_string()));
        }
    }

    pub(super) const fn clear_idle_timer(&mut self) {
        self.idle_deadline = None;
    }

    pub(super) fn sync_idle_timer(&mut self) {
        let Execution::Warm(Warm { harness }) = &self.execution else {
            self.clear_idle_timer();
            return;
        };
        let harness_id = harness.harness_id.clone();
        if self.cancel.is_cancelled() || self.pending_child.is_some() {
            self.clear_idle_timer();
            return;
        }
        let timeout = self.effective_idle_timeout(&harness_id);
        if self.archived || timeout.is_zero() {
            self.drop_idle_harness();
            return;
        }
        if self.idle_deadline.is_none() {
            self.idle_deadline = Instant::now().checked_add(timeout);
        }
    }

    pub(super) fn drop_idle_harness(&mut self) {
        let had_harness = matches!(self.execution, Execution::Warm(_));
        if had_harness {
            self.execution = Execution::Cold;
        }
        let had_metadata = !self.options.is_empty() || !self.slash_commands.is_empty();
        self.options.clear();
        self.slash_commands.clear();
        self.clear_idle_timer();
        if had_harness || had_metadata {
            self.emit_live(Some(Vec::new()), Some(Vec::new()));
        }
    }
}
