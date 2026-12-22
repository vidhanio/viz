//! Settlement barriers, deferred child wakeup, and pending-turn drain.

use viz_protocol::{TurnOrigin, TurnOutcome};

use super::{Actor, ThreadLifecycleEvent, ThreadResult, execution::Execution, idle::Warm};
use crate::store::{NewTurn, StartedTurn, TurnCompletion};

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
            }) => Some((pending, Some(harness))),
            Execution::Pending(pending) => Some((pending, None)),
            other @ (Execution::Cold
            | Execution::Opening(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Warm(Warm { pending: None, .. })) => {
                self.execution = other;
                None
            }
        };
        if let Some((pending, harness)) = deferred {
            Box::pin(self.start_pending(pending, harness)).await;
            return;
        }
        self.maybe_start_child_wakeup().await;
        self.sync_idle_registration();
    }

    pub(super) async fn maybe_start_child_wakeup(&mut self) {
        if self.pending_child.is_none() {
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
                self.sync_idle_registration();
                return Err(error.into());
            }
        };
        let Some(started) = started else {
            self.sync_idle_registration();
            return Ok(());
        };
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                self.sync_idle_registration();
                return Err(error.into());
            }
        };
        let resolved = match self
            .resolve_settings(stored.summary.harness.as_deref(), &stored.summary.settings)
            .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                self.fail_claimed(started, error.to_string()).await;
                return Ok(());
            }
        };
        self.start_claimed(started, resolved).await;
        if let Some(reason) = &self.exit_reason {
            return Err(super::ThreadsError::Execution(reason.clone()));
        }
        Ok(())
    }

    async fn fail_claimed(&mut self, started: StartedTurn, message: String) {
        let turn_id = started.summary.id.clone();
        let reply_to = started.reply_to.clone();
        let finished = self
            .store
            .finish_turn(
                turn_id.clone(),
                TurnCompletion::Failed { error: message },
                None,
            )
            .await;
        match finished {
            Ok(summary) => {
                self.last_turn = summary.status.outcome();
                self.emit_turn(summary.clone());
                self.workspace_changed();
                let outcome = summary.status.outcome().unwrap_or(TurnOutcome::Failed);
                let result = viz_protocol::WaitOutcome::Completed {
                    status: outcome,
                    answer: None,
                    error: summary.error.clone(),
                };
                self.waiters.resolve_turn(&summary.id, &result);
                self.bus.publish(ThreadLifecycleEvent::TurnEnded {
                    thread_id: self.thread_id.clone(),
                    turn_id,
                    outcome,
                    answer: None,
                    error: summary.error.clone(),
                    reply_to,
                    settled: None,
                });
                if self.child && !self.cancel.is_cancelled() {
                    self.bus.publish(ThreadLifecycleEvent::ChildFinished {
                        child_thread_id: self.thread_id.clone(),
                        outcome,
                        answer: None,
                        error: summary.error.clone(),
                    });
                }
                self.settle_idle().await;
                Box::pin(self.maybe_start_child_wakeup()).await;
            }
            Err(error) => {
                self.terminal_failure(format!("could not finish turn: {error}"));
            }
        }
    }
}
