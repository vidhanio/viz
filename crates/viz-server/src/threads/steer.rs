//! Pending-steer claim and failure handling.

use viz_protocol::{NoticeLevel, ThreadEvent, TurnStatus};

use super::{
    Actor,
    execution::{Execution, PendingSteer, PromptExitPolicy, ReadyHarness},
    idle::Warm,
    waiters::{cancelled_outcome, failed_outcome},
};
use crate::store::{StoreError, TurnStart};

impl Actor {
    #[expect(
        clippy::too_many_lines,
        reason = "pending steer start commits the turn and handles stale, conflict, and failure paths"
    )]
    pub(super) async fn start_pending(
        &mut self,
        pending: PendingSteer,
        harness: Option<ReadyHarness>,
    ) {
        let harness = match harness {
            Some(harness) if harness.session.is_closed() || harness.events.is_closed() => {
                drop(harness);
                self.options.clear();
                self.slash_commands.clear();
                None
            }
            other => other,
        };
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                let message = format!("could not start steer turn: {error}");
                self.fail_pending_steer(&pending, message.clone());
                drop(harness);
                self.terminal_failure(message);
                return;
            }
        };
        let resolved = match self
            .resolve_settings(stored.summary.harness.as_deref(), &stored.summary.settings)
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
                self.finish_pending_failure(harness).await;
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
                    harness,
                    PromptExitPolicy::Reopen,
                )
                .await;
            }
            Ok(TurnStart::Existing(started)) => {
                if started.summary.status == TurnStatus::Running {
                    self.start_claimed_with_harness(
                        started,
                        resolved,
                        harness,
                        PromptExitPolicy::Reopen,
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
                    self.finish_pending_failure(harness).await;
                }
            }
            Err(StoreError::Conflict(message)) => {
                tracing::debug!(%message, thread = %self.thread_id, "pending steer conflicted");
                self.resolve_discarded(turn_id, cancelled_outcome());
                self.finish_pending_failure(harness).await;
            }
            Err(error) => {
                let message = format!("could not start steer turn: {error}");
                self.resolve_discarded(turn_id, failed_outcome(message.clone()));
                drop(harness);
                self.terminal_failure(message);
            }
        }
    }

    async fn finish_pending_failure(&mut self, harness: Option<ReadyHarness>) {
        if let Some(harness) = harness {
            self.execution = Execution::Warm(Warm::new(harness, None));
        } else {
            self.execution = Execution::Cold;
        }
        self.settle_idle().await;
        Box::pin(self.maybe_start_child_wakeup()).await;
    }
}
