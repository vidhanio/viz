//! Waiter bookkeeping for thread-level `wait` and per-turn `wait_turn`.

use std::{future::Future, time::Duration};

use tokio::{sync::oneshot, time::Instant};
use viz_acp::{CancelMode, InvalidAnswer, PendingQuestion, TurnEnd};
use viz_protocol::{
    NoticeLevel, Patch, QuestionAnswer, RequestId, ThreadEvent, TurnId, TurnOutcome, WaitOutcome,
};

use super::{
    Actor, Reply, ThreadResult, ThreadsError, UpdateAdmission,
    execution::{ActiveTurn, Cancelling, Execution, ReadyHarness, SteerCancel, Steering},
    idle::Warm,
};
use crate::store::{StoreError, StoredThread, ThreadPatch, TurnWait};

/// Pending `thread.wait` and `thread.wait_turn` callers.
#[derive(Debug, Default)]
pub(super) struct Waiters {
    thread: Vec<Reply<WaitOutcome>>,
    turns: Vec<(TurnId, Reply<WaitOutcome>)>,
}

impl Waiters {
    pub(super) fn has_thread(&self) -> bool {
        self.thread.iter().any(|waiter| !waiter.is_closed())
    }

    pub(super) fn push_thread(&mut self, reply: Reply<WaitOutcome>) {
        self.thread.retain(|waiter| !waiter.is_closed());
        self.thread.push(reply);
    }

    pub(super) fn push_turn(&mut self, turn_id: TurnId, reply: Reply<WaitOutcome>) {
        self.turns.retain(|(_, waiter)| !waiter.is_closed());
        self.turns.push((turn_id, reply));
    }

    pub(super) fn resolve_thread(&mut self, outcome: &Result<WaitOutcome, String>) {
        for waiter in self.thread.drain(..) {
            deliver(
                waiter,
                match outcome {
                    Ok(outcome) => Ok(outcome.clone()),
                    Err(message) => Err(ThreadsError::Execution(message.clone())),
                },
            );
        }
    }

    pub(super) fn resolve_turn(&mut self, turn_id: &TurnId, outcome: &WaitOutcome) {
        let waiters = std::mem::take(&mut self.turns);
        for (waiter_turn, reply) in waiters {
            if waiter_turn == *turn_id {
                deliver(reply, Ok(outcome.clone()));
            } else {
                self.turns.push((waiter_turn, reply));
            }
        }
    }

    pub(super) fn fail_all(&mut self, message: &str) {
        for waiter in self.thread.drain(..) {
            deliver(waiter, Err(ThreadsError::Execution(message.to_owned())));
        }
        for (_, waiter) in self.turns.drain(..) {
            deliver(waiter, Err(ThreadsError::Execution(message.to_owned())));
        }
    }
}

pub(super) const fn cancelled_outcome() -> WaitOutcome {
    WaitOutcome::Completed {
        status: TurnOutcome::Cancelled,
        answer: None,
        error: None,
    }
}

pub(super) const fn failed_outcome(message: String) -> WaitOutcome {
    WaitOutcome::Completed {
        status: TurnOutcome::Failed,
        answer: None,
        error: Some(message),
    }
}

pub(super) fn cancel_questions(turn: &mut ActiveTurn) {
    let withdrawn = std::mem::take(&mut turn.questions);
    turn.withdrawn_questions.extend(withdrawn.into_values());
}

impl Actor {
    pub(super) fn withdraw_active_questions(&mut self) {
        if let Some(turn) = self.active_turn_mut() {
            cancel_questions(turn);
        }
    }
}

pub(super) fn deliver<T>(sender: oneshot::Sender<T>, value: T) {
    if sender.send(value).is_err() {
        tracing::trace!("requester went away before receiving its reply");
    }
}

pub(super) async fn wait_timeout(
    wait: impl Future<Output = ThreadResult<WaitOutcome>>,
    timeout: Option<Duration>,
) -> ThreadResult<WaitOutcome> {
    let Some(timeout) = timeout else {
        return wait.await;
    };
    match tokio::time::timeout(timeout, wait).await {
        Ok(result) => result,
        Err(_elapsed) => Ok(WaitOutcome::Timeout),
    }
}

impl Actor {
    pub(super) async fn on_wait_turn(&mut self, turn_id: TurnId, reply: Reply<WaitOutcome>) {
        let active = self
            .active_turn()
            .is_some_and(|turn| turn.started.summary.id == turn_id);
        let pending = self
            .execution
            .pending_steer()
            .is_some_and(|pending| pending.turn_id == turn_id);
        if active || pending {
            self.waiters.push_turn(turn_id, reply);
            return;
        }
        match self
            .store
            .turn_wait(self.thread_id.clone(), turn_id.clone())
            .await
        {
            Ok(TurnWait::Finished(outcome)) => deliver(reply, Ok(outcome)),
            Ok(TurnWait::Missing) => {
                if let Some(outcome) = self.discarded_outcome(&turn_id) {
                    deliver(reply, Ok(outcome));
                } else {
                    deliver(reply, Err(StoreError::NoTurn(turn_id).into()));
                }
            }
            Ok(TurnWait::Active) => self.waiters.push_turn(turn_id, reply),
            Err(error) => deliver(reply, Err(error.into())),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one stop transition dispatches every execution state"
    )]
    pub(super) async fn on_stop(&mut self) -> ThreadResult<()> {
        let execution = std::mem::replace(&mut self.execution, Execution::Cold);
        match execution {
            Execution::Cold => self.execution = Execution::Cold,
            Execution::Warm(Warm {
                harness,
                pending: None,
                idle,
            }) => {
                self.execution = Execution::Warm(Warm {
                    harness,
                    pending: None,
                    idle,
                });
                self.drop_idle_harness();
            }
            Execution::Warm(Warm {
                harness,
                pending: Some(pending),
                ..
            }) => {
                self.discard_pending_steer(&pending);
                self.execution = Execution::Warm(Warm::new(harness, None));
                self.settle_idle().await;
            }
            Execution::Opening(opening) => {
                self.complete_without_pending(opening.turn, TurnEnd::Cancelled, false)
                    .await;
            }
            Execution::Running(running) => {
                self.stop_with_harness(running.turn, running.harness, None)
                    .await;
            }
            Execution::Cancelling(cancelling) => {
                self.stop_with_harness(cancelling.turn, cancelling.harness, cancelling.deadline)
                    .await;
            }
            Execution::Steering(steering) => {
                let Steering {
                    turn,
                    pending,
                    stage,
                } = steering;
                self.discard_pending_steer(&pending);
                match stage {
                    super::execution::SteeringStage::Opening(_) => {
                        self.complete_without_pending(turn, TurnEnd::Cancelled, false)
                            .await;
                    }
                    super::execution::SteeringStage::Active(active) => {
                        let active = *active;
                        let deadline = match active.cancel {
                            SteerCancel::WaitingForTools => None,
                            SteerCancel::Cancelling { deadline } => Some(deadline),
                        };
                        self.stop_with_harness(turn, active.harness, deadline).await;
                    }
                }
            }
            Execution::Pending(pending) => {
                self.discard_pending_steer(&pending);
                self.settle_idle().await;
            }
        }
        Ok(())
    }

    pub(super) async fn stop_with_harness(
        &mut self,
        mut turn: ActiveTurn,
        harness: ReadyHarness,
        deadline: Option<Instant>,
    ) {
        cancel_questions(&mut turn);
        match harness.session.cancel(CancelMode::Immediate) {
            Ok(()) => {
                let deadline =
                    deadline.unwrap_or_else(|| Instant::now() + self.settings.cancel_grace);
                self.execution = Execution::Cancelling(Cancelling {
                    turn,
                    harness,
                    deadline: Some(deadline),
                });
                self.emit_live(None, None);
            }
            Err(error) => {
                tracing::debug!(%error, "sending stop cancel failed");
                drop(harness);
                self.options.clear();
                self.slash_commands.clear();
                self.complete_without_pending(turn, TurnEnd::Cancelled, true)
                    .await;
            }
        }
    }

    pub(super) fn on_answer(
        &mut self,
        request_id: RequestId,
        answer: QuestionAnswer,
    ) -> ThreadResult<()> {
        let Some(turn) = self.active_turn_mut() else {
            return Err(ThreadsError::NoQuestion(request_id));
        };
        let Some(pending) = turn.questions.remove(&request_id) else {
            return Err(ThreadsError::NoQuestion(request_id));
        };
        match pending.answer(answer) {
            Ok(()) => {
                self.emit_live(None, None);
                Ok(())
            }
            Err(InvalidAnswer { pending, reason }) => {
                if let Some(turn) = self.active_turn_mut() {
                    turn.questions.insert(request_id, *pending);
                }
                Err(ThreadsError::InvalidAnswer(reason))
            }
        }
    }

    pub(super) async fn on_wait(&mut self, reply: Reply<WaitOutcome>) {
        let question = self
            .active_turn()
            .and_then(|turn| turn.questions.values().next())
            .map(|pending| pending.question().clone());
        if let Some(question) = question {
            deliver(reply, Ok(WaitOutcome::WaitingQuestion { question }));
            return;
        }
        if self.execution.is_busy() {
            self.waiters.push_thread(reply);
            return;
        }
        let outcome = self.store.last_outcome(self.thread_id.clone()).await;
        deliver(reply, outcome.map_err(ThreadsError::from));
    }

    pub(super) fn on_question(&mut self, pending: PendingQuestion) {
        if matches!(
            self.execution,
            Execution::Steering(_) | Execution::Cancelling(_)
        ) {
            if pending.answer(QuestionAnswer::Cancel).is_err() {
                tracing::debug!("question withdrew while steering or cancelling");
            }
            return;
        }
        let Some(turn) = self.active_turn_mut() else {
            if pending.answer(QuestionAnswer::Cancel).is_err() {
                tracing::debug!("question withdrew while cancelling");
            }
            return;
        };
        let question = pending.question().clone();
        turn.questions.insert(question.id().clone(), pending);
        self.emit_live(None, None);
        self.waiters
            .resolve_thread(&Ok(WaitOutcome::WaitingQuestion { question }));
    }
}

impl Actor {
    pub(super) async fn harness_gone(&mut self, message: String) {
        if self.active_turn().is_some() {
            self.complete_turn_with(TurnEnd::Failed { message }, None, true)
                .await;
            return;
        }
        if matches!(
            &self.execution,
            Execution::Warm(Warm {
                pending: Some(_),
                ..
            })
        ) {
            let execution = std::mem::replace(&mut self.execution, Execution::Cold);
            let Execution::Warm(Warm {
                harness,
                pending: Some(pending),
                idle,
            }) = execution
            else {
                return;
            };
            drop(idle);
            drop(harness);
            self.options.clear();
            self.slash_commands.clear();
            self.idle_deadline = None;
            self.emit_live(Some(Vec::new()), Some(Vec::new()));
            if self.settle_barrier.is_some() {
                self.execution = Execution::Pending(pending);
            } else {
                Box::pin(self.start_pending(pending, None)).await;
            }
            return;
        }
        self.drop_idle_harness();
    }

    pub(super) fn terminal_failure(&mut self, message: String) {
        self.bus
            .publish(super::events::ThreadLifecycleEvent::Halted {
                thread_id: self.thread_id.clone(),
            });
        self.execution = Execution::Cold;
        self.options.clear();
        self.slash_commands.clear();
        self.idle_deadline = None;
        self.emit_live(Some(Vec::new()), Some(Vec::new()));
        self.waiters.fail_all(&message);
        self.emit(ThreadEvent::Notice {
            level: NoticeLevel::Error,
            message: message.clone(),
        });
        self.exit_reason = Some(message);
    }

    pub(super) async fn update(
        &mut self,
        patch: ThreadPatch,
        admission: Option<UpdateAdmission>,
    ) -> ThreadResult<StoredThread> {
        let current = self.thread().await?;
        if self.execution.is_busy() && !matches!(&patch.harness, Patch::Unchanged) {
            let changes = match &patch.harness {
                Patch::Unchanged => false,
                Patch::Clear => current.summary.harness.is_some(),
                Patch::Set(value) => current.summary.harness.as_deref() != Some(value.as_str()),
            };
            if changes {
                return Err(ThreadsError::Conflict(
                    "cannot switch harness while the thread is active".to_owned(),
                ));
            }
        }
        if let Some(admission) = &admission {
            let target_harness = patch.harness.clone().apply(current.summary.harness);
            let target_settings = patch.settings.clone().unwrap_or(current.summary.settings);
            if target_harness != admission.harness || target_settings != admission.settings {
                return Err(ThreadsError::Conflict(
                    "thread changed while validating settings; retry".to_owned(),
                ));
            }
        }
        let updated = self
            .store
            .update_thread(self.thread_id.clone(), patch)
            .await
            .map_err(|error| match error {
                StoreError::Conflict(message) => ThreadsError::Conflict(message),
                other @ (StoreError::Open { .. }
                | StoreError::Migrate(_)
                | StoreError::SchemaMismatch { .. }
                | StoreError::Database(_)
                | StoreError::Json(_)
                | StoreError::Corrupt(_)
                | StoreError::NoThread(_)
                | StoreError::NoTurn(_)
                | StoreError::Invalid(_)) => other.into(),
            })?;
        self.archived = updated.thread.summary.archived;
        if updated.harness_changed
            || (self.archived
                && matches!(self.execution, Execution::Warm(Warm { pending: None, .. })))
        {
            self.drop_idle_harness();
        }
        self.session_id.clone_from(&updated.thread.session_id);
        self.workspace_changed();
        Ok(updated.thread)
    }
}
