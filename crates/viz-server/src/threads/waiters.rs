//! Waiter bookkeeping for thread-level `wait` and per-turn `wait_turn`.

use std::{future::Future, time::Duration};

use tokio::{sync::oneshot, time::Instant};
use viz_acp::{InvalidAnswer, PendingQuestion, TurnEnd};
use viz_protocol::{QuestionAnswer, RequestId, TurnId, TurnOutcome, WaitOutcome};

use super::{
    Reply, ThreadResult, ThreadsError,
    execution::{ActiveTurn, Cancelling, Execution, ReadyHarness, SteeringStage},
};
use crate::store::{StoreError, TurnWait};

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

impl super::Actor {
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
            Ok(TurnWait::Missing) => deliver(reply, Err(StoreError::NoTurn(turn_id).into())),
            Ok(TurnWait::Active) => self.waiters.push_turn(turn_id, reply),
            Err(error) => deliver(reply, Err(error.into())),
        }
    }

    pub(super) async fn on_stop(&mut self) -> ThreadResult<()> {
        let execution = std::mem::replace(&mut self.execution, Execution::Cold);
        match execution {
            Execution::Cold | Execution::Warm(_) | Execution::Halted(_) => {
                self.execution = execution;
            }
            Execution::Opening(opening) => {
                self.complete_without_pending(opening.turn, TurnEnd::Cancelled, false)
                    .await;
            }
            Execution::Configuring(configuring) => {
                self.stop_with_harness(configuring.turn, configuring.harness, None)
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
                self.waiters
                    .resolve_turn(&steering.pending.turn_id, &cancelled_outcome());
                match steering.stage {
                    SteeringStage::Opening(_) => {
                        self.complete_without_pending(steering.turn, TurnEnd::Cancelled, false)
                            .await;
                    }
                    SteeringStage::Configuring(harness) => {
                        self.stop_with_harness(steering.turn, harness, None).await;
                    }
                    SteeringStage::Active(active) => {
                        self.stop_with_harness(steering.turn, active.harness, active.deadline)
                            .await;
                    }
                }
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
        turn.cancel_questions();
        match harness.session.cancel() {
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
        if self.active_turn().is_some() {
            self.waiters.push_thread(reply);
            return;
        }
        if let Execution::Halted(halted) = &self.execution {
            deliver(reply, Err(ThreadsError::Execution(halted.reason.clone())));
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
