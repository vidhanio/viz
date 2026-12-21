//! Pending-steer claim and failure handling.

use viz_protocol::{NoticeLevel, ThreadEvent, TurnStatus};

use super::{
    Actor,
    execution::{Execution, PendingSteer, PromptExitPolicy, ReadyHarness},
    idle::Warm,
    waiters::cancelled_outcome,
};
use crate::store::{StoreError, TurnStart};

impl Actor {
    #[expect(
        clippy::too_many_lines,
        reason = "pending steer start commits the turn and handles stale, conflict, and failure paths"
    )]
    pub(super) async fn start_pending(&mut self, pending: PendingSteer, harness: ReadyHarness) {
        if harness.session.is_closed() || harness.events.is_closed() {
            self.discard_pending_steer(&pending);
            drop(harness);
            self.options.clear();
            self.slash_commands.clear();
            self.execution = Execution::Cold;
            self.idle_deadline = None;
            self.resolve_idle_waiters().await;
            self.emit_live(Some(Vec::new()), Some(Vec::new()));
            Box::pin(self.maybe_start_child_wakeup()).await;
            return;
        }
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                self.discard_pending_steer(&pending);
                drop(harness);
                self.terminal_failure(format!("could not start steer turn: {error}"));
                return;
            }
        };
        let resolved = match self
            .settings
            .catalog
            .resolve(stored.summary.harness.as_deref(), &stored.summary.settings)
            .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                let message = format!("could not start steer turn: {error}");
                self.fail_pending_steer(&pending, message.clone());
                self.emit(ThreadEvent::Notice {
                    level: NoticeLevel::Error,
                    message,
                });
                self.execution = Execution::Warm(Warm::new(harness, None));
                self.settle_idle().await;
                Box::pin(self.maybe_start_child_wakeup()).await;
                return;
            }
        };
        let (new_turn, reservation) = pending.into_new_turn();
        let turn_id = new_turn.turn_id.clone().unwrap_or_default();
        let started = self
            .store
            .start_turn(self.thread_id.clone(), new_turn)
            .await;
        drop(reservation);
        match started {
            Ok(TurnStart::Created(started)) => {
                self.start_claimed_with_harness(
                    started,
                    resolved,
                    Some(harness),
                    PromptExitPolicy::Cancel,
                )
                .await;
            }
            Ok(TurnStart::Existing(started)) => {
                if started.summary.status == TurnStatus::Running {
                    self.start_claimed_with_harness(
                        started,
                        resolved,
                        Some(harness),
                        PromptExitPolicy::Cancel,
                    )
                    .await;
                } else {
                    let outcome = match self
                        .store
                        .turn_wait(self.thread_id.clone(), turn_id.clone())
                        .await
                    {
                        Ok(crate::store::TurnWait::Finished(outcome)) => outcome,
                        Ok(crate::store::TurnWait::Missing | crate::store::TurnWait::Active)
                        | Err(_) => cancelled_outcome(),
                    };
                    self.waiters.resolve_turn(&turn_id, &outcome);
                    self.execution = Execution::Warm(Warm::new(harness, None));
                    self.settle_idle().await;
                    Box::pin(self.maybe_start_child_wakeup()).await;
                }
            }
            Err(StoreError::Conflict(message)) => {
                tracing::debug!(%message, thread = %self.thread_id, "pending steer conflicted");
                self.resolve_discarded(turn_id, cancelled_outcome());
                self.execution = Execution::Warm(Warm::new(harness, None));
                self.settle_idle().await;
                Box::pin(self.maybe_start_child_wakeup()).await;
            }
            Err(error) => {
                self.resolve_discarded(turn_id, cancelled_outcome());
                drop(harness);
                self.terminal_failure(format!("could not start steer turn: {error}"));
            }
        }
    }
}
