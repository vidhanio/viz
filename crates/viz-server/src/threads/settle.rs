//! Settlement barriers, deferred child wakeup, and pending-turn drain.

use viz_protocol::TurnOrigin;

use super::{Actor, ThreadResult, execution::Execution, idle::Warm};
use crate::store::NewTurn;

impl Actor {
    pub(super) async fn wait_settle(&mut self) {
        if let Some(receiver) = self.settle_barrier.take() {
            let _settled = receiver.await;
        }
    }

    pub(super) async fn resume_after_settle(&mut self) {
        let deferred = match std::mem::replace(&mut self.execution, Execution::Cold) {
            Execution::Warm(Warm {
                harness,
                pending: Some(pending),
                ..
            }) => Some((pending, harness)),
            other @ (Execution::Cold
            | Execution::Opening(_)
            | Execution::Configuring(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Halted(_)
            | Execution::Warm(Warm { pending: None, .. })) => {
                self.execution = other;
                None
            }
        };
        if let Some((pending, harness)) = deferred {
            self.start_pending(pending, harness).await;
            return;
        }
        self.maybe_start_child_wakeup().await;
        self.sync_idle_registration().await;
    }

    pub(super) async fn maybe_start_child_wakeup(&mut self) {
        if self.pending_child.is_none() || matches!(self.execution, Execution::Halted(_)) {
            return;
        }
        if !self.execution.is_idle() || self.settle_barrier.is_some() {
            return;
        }
        let Some(prompts) = self.pending_child.take() else {
            return;
        };
        let text = if prompts.is_empty() {
            "Subagent finished.".to_owned()
        } else {
            prompts.join("\n\n")
        };
        if let Err(error) = self
            .submit_turn(NewTurn {
                text,
                attachments: Vec::new(),
                origin: TurnOrigin::Agent,
                reply_to: None,
                turn_id: None,
            })
            .await
        {
            tracing::warn!(%error, thread = %self.thread_id, "starting child completion turn");
            if self.execution.is_idle() && self.pending_child.is_none() {
                self.settle_idle().await;
            }
        }
    }

    pub(super) async fn on_drain(&mut self) -> ThreadResult<()> {
        if !self.execution.is_idle() {
            return Ok(());
        }
        self.wait_settle().await;
        let started = match self.store.running_turn(self.thread_id.clone()).await {
            Ok(started) => started,
            Err(error) => {
                self.sync_idle_registration().await;
                return Err(error.into());
            }
        };
        let Some(started) = started else {
            self.sync_idle_registration().await;
            return Ok(());
        };
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                self.sync_idle_registration().await;
                return Err(error.into());
            }
        };
        self.start_claimed(started, stored.summary.settings).await;
        Ok(())
    }
}
