//! Pending-steer claim and failure handling.

use viz_protocol::{
    NoticeLevel, ThreadEvent, ThreadSettings, TurnOutcome, TurnStatus, WaitOutcome,
};

use super::{
    Actor,
    execution::{ActiveTurn, Execution, PendingSteer, PromptExitPolicy, ReadyHarness},
    idle::Warm,
};
use crate::{
    catalog::ResolvedSettings,
    store::{StoreError, TurnStart},
};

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
                self.publish_child_finished(TurnOutcome::Failed, None, Some(message.clone()));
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
                self.publish_child_finished(TurnOutcome::Failed, None, Some(message.clone()));
                self.emit(ThreadEvent::Notice {
                    level: NoticeLevel::Error,
                    message,
                });
                self.finish_pending_failure(harness).await;
                return;
            }
        };
        let harness = harness.and_then(|harness| self.compatible_harness(harness, &resolved));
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
                        | Err(_) => WaitOutcome::Completed {
                            status: started
                                .summary
                                .status
                                .outcome()
                                .unwrap_or(TurnOutcome::Cancelled),
                            answer: None,
                            error: started.summary.error.clone(),
                        },
                    };
                    self.waiters.resolve_turn(&turn_id, &outcome);
                    match outcome {
                        WaitOutcome::Completed {
                            status,
                            answer,
                            error,
                        } => self.publish_child_finished(status, answer, error),
                        WaitOutcome::WaitingQuestion { .. }
                        | WaitOutcome::Timeout
                        | WaitOutcome::Discarded { .. } => {
                            self.publish_child_finished(
                                TurnOutcome::Failed,
                                None,
                                Some("pending steer turn did not finish".to_owned()),
                            );
                        }
                    }
                    self.finish_pending_failure(harness).await;
                }
            }
            Err(StoreError::Conflict(message)) => {
                tracing::debug!(%message, thread = %self.thread_id, "pending steer conflicted");
                self.resolve_discarded(turn_id, Some(message.clone()));
                self.publish_child_finished(TurnOutcome::Failed, None, Some(message));
                self.finish_pending_failure(harness).await;
            }
            Err(error) => {
                let message = format!("could not start steer turn: {error}");
                self.resolve_discarded(turn_id, Some(message.clone()));
                self.publish_child_finished(TurnOutcome::Failed, None, Some(message.clone()));
                drop(harness);
                self.terminal_failure(message);
            }
        }
    }

    async fn finish_pending_failure(&mut self, harness: Option<ReadyHarness>) {
        self.execution = harness.map_or(Execution::Cold, |harness| {
            Execution::Warm(Warm::new(harness))
        });
        self.settle_idle().await;
        Box::pin(self.maybe_start_child_wakeup()).await;
    }

    pub(super) fn compatible_harness(
        &mut self,
        harness: ReadyHarness,
        resolved: &ResolvedSettings,
    ) -> Option<ReadyHarness> {
        if harness.session.is_closed()
            || harness.events.is_closed()
            || harness.harness_id != resolved.harness_id()
            || clears_applied_settings(harness.applied_settings.as_ref(), resolved.settings())
        {
            drop(harness);
            self.options.clear();
            self.slash_commands.clear();
            None
        } else {
            Some(harness)
        }
    }

    pub(super) fn publish_child_finished(
        &self,
        outcome: TurnOutcome,
        answer: Option<String>,
        error: Option<String>,
    ) {
        if self.child && !self.cancel.is_cancelled() {
            self.bus
                .publish(super::ThreadLifecycleEvent::ChildFinished {
                    child_thread_id: self.thread_id.clone(),
                    outcome,
                    answer,
                    error,
                });
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without requiring Actor to be Sync"
    )]
    pub(super) async fn merge_undispatched_prompt(
        &mut self,
        turn: &ActiveTurn,
        pending: &mut PendingSteer,
    ) -> Result<(), StoreError> {
        let prompt = &turn.started.summary.prompt;
        let first = if prompt.attachments.is_empty() {
            None
        } else {
            Some(
                self.store
                    .attachments(self.thread_id.clone(), &prompt.attachments)
                    .await?,
            )
        };
        if pending.text.is_empty() {
            pending.text.clone_from(&prompt.text);
        } else if !prompt.text.is_empty() {
            pending.text = format!("{}\n\n{}", prompt.text, pending.text);
        }
        if let Some(first) = first {
            let mut merged = first;
            let missing: Vec<_> = std::mem::take(&mut pending.attachments)
                .into_iter()
                .filter(|attachment| {
                    !merged
                        .iter()
                        .any(|existing| existing.digest == attachment.digest)
                })
                .collect();
            merged.extend(missing);
            pending.attachments = merged;
        }
        Ok(())
    }
}

fn clears_applied_settings(previous: Option<&ThreadSettings>, next: &ThreadSettings) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    (previous.model.is_some() && next.model.is_none())
        || (previous.thinking.is_some() && next.thinking.is_none())
        || previous
            .options
            .keys()
            .any(|id| !next.options.contains_key(id))
}
