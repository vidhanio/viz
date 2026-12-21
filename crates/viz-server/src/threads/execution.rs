//! Typed execution states, steer-on-send, turn claim/start, and completion.

use std::{collections::BTreeMap, future::Future, path::PathBuf, pin::Pin};

use tokio::{sync::oneshot, time::Instant};
use viz_acp::{
    Error as AcpError, Events, PendingQuestion, PromptInput, Session, SessionSetup, TurnEnd,
};
use viz_protocol::{
    EntryId, HarnessPresence, NoticeLevel, RequestId, ThreadLiveState, ThreadSettings, TurnId,
    TurnOrigin, TurnOutcome, Usage,
};

use super::{
    Actor, OPEN_TIMEOUT, ThreadResult, ThreadsError, TurnIdReservation, prepare_input, seed,
    stream::Block, waiters::cancelled_outcome,
};
use crate::store::{NewTurn, StartedTurn, StoreError, StoredAttachment, TurnCompletion};

pub(super) enum PromptExitPolicy {
    Reopen,
    Fail,
    Cancel,
}

pub(super) type Opened = Result<(Session, Events, PromptInput), String>;
pub(super) type OpenFuture = Pin<Box<dyn Future<Output = Opened> + Send>>;

/// State of one active turn, including the immutable settings claimed with it.
pub(super) struct ActiveTurn {
    pub(super) started: StartedTurn,
    pub(super) settings: ThreadSettings,
    pub(super) answer: Option<String>,
    pub(super) questions: BTreeMap<RequestId, PendingQuestion>,
    pub(super) block: Option<Block>,
    pub(super) stream_due: Option<Instant>,
    pub(super) plan_entry_id: Option<EntryId>,
}

impl ActiveTurn {
    pub(super) const fn new(started: StartedTurn, settings: ThreadSettings) -> Self {
        Self {
            started,
            settings,
            answer: None,
            questions: BTreeMap::new(),
            block: None,
            stream_due: None,
            plan_entry_id: None,
        }
    }
}

/// A steer held in memory until the active turn reaches its safe boundary.
pub(super) struct PendingSteer {
    pub(super) turn_id: TurnId,
    pub(super) text: String,
    pub(super) attachments: Vec<StoredAttachment>,
    pub(super) origin: TurnOrigin,
    pub(super) reply_to: Option<String>,
    pub(super) reservation: TurnIdReservation,
}

impl PendingSteer {
    pub(super) fn into_new_turn(self) -> (NewTurn, TurnIdReservation) {
        (
            NewTurn {
                text: self.text,
                attachments: self.attachments,
                origin: self.origin,
                reply_to: self.reply_to,
                turn_id: Some(self.turn_id),
            },
            self.reservation,
        )
    }
}

/// A ready harness session and its event stream.
pub(super) struct ReadyHarness {
    pub(super) session: Session,
    pub(super) events: Events,
}

pub(super) struct Opening {
    pub(super) turn: ActiveTurn,
    pub(super) future: OpenFuture,
}

pub(super) struct Configuring {
    pub(super) turn: ActiveTurn,
    pub(super) harness: ReadyHarness,
}

pub(super) struct Running {
    pub(super) turn: ActiveTurn,
    pub(super) harness: ReadyHarness,
}

pub(super) struct Cancelling {
    pub(super) turn: ActiveTurn,
    pub(super) harness: ReadyHarness,
    pub(super) deadline: Option<Instant>,
}

pub(super) struct Steering {
    pub(super) turn: ActiveTurn,
    pub(super) pending: PendingSteer,
    pub(super) stage: SteeringStage,
}

pub(super) enum SteeringStage {
    Opening(OpenFuture),
    Active(Box<SteerActive>),
}

pub(super) enum SteerCancel {
    WaitingForTools,
    Cancelling { deadline: Instant },
}

pub(super) struct SteerActive {
    pub(super) harness: ReadyHarness,
    pub(super) cancel: SteerCancel,
}

pub(super) struct Warm {
    pub(super) harness: ReadyHarness,
    pub(super) pending: Option<PendingSteer>,
}

pub(super) struct Halted {
    pub(super) reason: String,
}

/// Lifecycle state of one thread actor.
pub(super) enum Execution {
    Cold,
    Opening(Opening),
    Configuring(Configuring),
    Running(Running),
    Cancelling(Cancelling),
    Steering(Steering),
    Warm(Warm),
    Halted(Halted),
}

impl Execution {
    pub(super) const fn active_turn(&self) -> Option<&ActiveTurn> {
        match self {
            Self::Opening(Opening { turn, .. })
            | Self::Configuring(Configuring { turn, .. })
            | Self::Running(Running { turn, .. })
            | Self::Cancelling(Cancelling { turn, .. })
            | Self::Steering(Steering { turn, .. }) => Some(turn),
            Self::Cold | Self::Warm(_) | Self::Halted(_) => None,
        }
    }

    pub(super) const fn active_turn_mut(&mut self) -> Option<&mut ActiveTurn> {
        match self {
            Self::Opening(Opening { turn, .. })
            | Self::Configuring(Configuring { turn, .. })
            | Self::Running(Running { turn, .. })
            | Self::Cancelling(Cancelling { turn, .. })
            | Self::Steering(Steering { turn, .. }) => Some(turn),
            Self::Cold | Self::Warm(_) | Self::Halted(_) => None,
        }
    }

    pub(super) const fn pending_steer(&self) -> Option<&PendingSteer> {
        match self {
            Self::Steering(steering) => Some(&steering.pending),
            Self::Warm(Warm {
                pending: Some(pending),
                ..
            }) => Some(pending),
            Self::Cold
            | Self::Opening(_)
            | Self::Configuring(_)
            | Self::Running(_)
            | Self::Cancelling(_)
            | Self::Warm(Warm { pending: None, .. })
            | Self::Halted(_) => None,
        }
    }

    pub(super) const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Opening(_)
                | Self::Configuring(_)
                | Self::Running(_)
                | Self::Cancelling(_)
                | Self::Steering(_)
        ) || matches!(
            self,
            Self::Warm(Warm {
                pending: Some(_),
                ..
            })
        )
    }

    pub(super) const fn is_idle(&self) -> bool {
        matches!(self, Self::Cold | Self::Warm(Warm { pending: None, .. }))
    }

    pub(super) const fn is_steering(&self) -> bool {
        matches!(self, Self::Steering(_))
            || matches!(
                self,
                Self::Warm(Warm {
                    pending: Some(_),
                    ..
                })
            )
    }

    pub(super) const fn presence(&self) -> HarnessPresence {
        match self {
            Self::Opening(_)
            | Self::Steering(Steering {
                stage: SteeringStage::Opening(_),
                ..
            }) => HarnessPresence::Opening,
            Self::Configuring(_)
            | Self::Running(_)
            | Self::Cancelling(_)
            | Self::Warm(_)
            | Self::Steering(_) => HarnessPresence::Ready,
            Self::Cold | Self::Halted(_) => HarnessPresence::Closed,
        }
    }

    pub(super) const fn cancel_deadline(&self) -> Option<Instant> {
        match self {
            Self::Cancelling(cancelling) => cancelling.deadline,
            Self::Steering(Steering {
                stage: SteeringStage::Active(active),
                ..
            }) => match active.cancel {
                SteerCancel::WaitingForTools => None,
                SteerCancel::Cancelling { deadline } => Some(deadline),
            },
            Self::Cold
            | Self::Opening(_)
            | Self::Configuring(_)
            | Self::Running(_)
            | Self::Steering(_)
            | Self::Warm(_)
            | Self::Halted(_) => None,
        }
    }
}

impl Actor {
    pub(super) const fn active_turn(&self) -> Option<&ActiveTurn> {
        self.execution.active_turn()
    }

    pub(super) const fn active_turn_mut(&mut self) -> Option<&mut ActiveTurn> {
        self.execution.active_turn_mut()
    }

    pub(super) fn ensure_running(&self) -> ThreadResult<()> {
        if let Execution::Halted(halted) = &self.execution {
            Err(ThreadsError::Execution(halted.reason.clone()))
        } else {
            Ok(())
        }
    }

    pub(super) const fn presence(&self) -> HarnessPresence {
        self.execution.presence()
    }

    pub(super) fn live_state(&self) -> ThreadLiveState {
        if matches!(self.execution, Execution::Halted(_)) {
            return ThreadLiveState::Error;
        }
        if self.execution.is_steering() {
            return ThreadLiveState::Steering;
        }
        if let Some(pending) = self
            .active_turn()
            .and_then(|turn| turn.questions.values().next())
        {
            return ThreadLiveState::WaitingQuestion {
                question: pending.question().clone(),
            };
        }
        if self.active_turn().is_some() {
            return ThreadLiveState::Working;
        }
        if matches!(self.last_turn, Some(TurnOutcome::Failed)) {
            return ThreadLiveState::Error;
        }
        ThreadLiveState::Idle
    }

    pub(super) async fn on_drain(&mut self) -> ThreadResult<()> {
        if !self.execution.is_idle() {
            return Ok(());
        }
        self.wait_settle().await;
        let started = self.store.running_turn(self.thread_id.clone()).await?;
        let Some(started) = started else {
            return Ok(());
        };
        let stored = self.thread().await?;
        self.start_claimed(started, stored.summary.settings).await;
        Ok(())
    }

    pub(super) async fn close_for_start_failure(
        &mut self,
        turn: ActiveTurn,
        harness: Option<ReadyHarness>,
        end: TurnEnd,
    ) {
        let closed = harness.is_some();
        drop(harness);
        if closed {
            self.options.clear();
            self.slash_commands.clear();
        }
        self.finish_turn_parts(turn, None, None, end, None, closed)
            .await;
    }

    pub(super) async fn launch_on_ready(
        &mut self,
        turn: ActiveTurn,
        harness: ReadyHarness,
        policy: PromptExitPolicy,
    ) {
        let prompt = turn.started.summary.prompt.clone();
        let settings = turn.settings.clone();
        match prepare_input(self.store.clone(), self.thread_id.clone(), prompt, settings).await {
            Ok(input) => {
                self.submit_ready(turn, harness, input, policy).await;
            }
            Err(message) => {
                self.close_for_start_failure(turn, Some(harness), TurnEnd::Failed { message })
                    .await;
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one prompt start handles cancellation, configuration, and prompt failure policy"
    )]
    async fn submit_ready(
        &mut self,
        turn: ActiveTurn,
        harness: ReadyHarness,
        input: PromptInput,
        policy: PromptExitPolicy,
    ) {
        if self.cancel.is_cancelled() {
            self.close_for_start_failure(turn, Some(harness), TurnEnd::Cancelled)
                .await;
            return;
        }
        self.execution = Execution::Configuring(Configuring { turn, harness });
        self.emit_live(None, None);
        let (result, session_id) = match &mut self.execution {
            Execution::Configuring(configuring) => {
                let result = configuring.harness.session.prompt(input);
                let session_id = configuring.harness.session.id().to_owned();
                (result, session_id)
            }
            Execution::Cold
            | Execution::Opening(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Warm(_)
            | Execution::Halted(_) => return,
        };
        match result {
            Ok(()) => {
                let execution = std::mem::replace(&mut self.execution, Execution::Cold);
                let Execution::Configuring(Configuring { turn, harness }) = execution else {
                    return;
                };
                self.execution = Execution::Running(Running { turn, harness });
                self.persist_session(session_id).await;
            }
            Err(AcpError::Exited) => {
                let execution = std::mem::replace(&mut self.execution, Execution::Cold);
                let Execution::Configuring(Configuring { turn, harness }) = execution else {
                    return;
                };
                drop(harness);
                self.options.clear();
                self.slash_commands.clear();
                match policy {
                    PromptExitPolicy::Reopen => self.start_opening_with_turn(turn).await,
                    PromptExitPolicy::Fail => {
                        self.finish_turn_parts(
                            turn,
                            None,
                            None,
                            TurnEnd::Failed {
                                message: AcpError::Exited.to_string(),
                            },
                            None,
                            true,
                        )
                        .await;
                    }
                    PromptExitPolicy::Cancel => {
                        self.finish_turn_parts(turn, None, None, TurnEnd::Cancelled, None, true)
                            .await;
                    }
                }
            }
            Err(error) => self.fail_running(error.to_string()).await,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one opening path validates harness config, prepares input and seed, and starts the harness"
    )]
    pub(super) async fn start_opening_with_turn(&mut self, turn: ActiveTurn) {
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                let message = error.to_string();
                self.close_for_start_failure(turn, None, TurnEnd::Failed { message })
                    .await;
                return;
            }
        };
        let harness_id = stored
            .summary
            .harness
            .clone()
            .or_else(|| self.settings.harnesses.default.clone());
        let Some(harness_id): Option<String> = harness_id else {
            self.close_for_start_failure(
                turn,
                None,
                TurnEnd::Failed {
                    message: "thread has no harness configured".to_owned(),
                },
            )
            .await;
            return;
        };
        let Some(config) = self.settings.harnesses.config(&harness_id).cloned() else {
            self.close_for_start_failure(
                turn,
                None,
                TurnEnd::Failed {
                    message: format!("unknown harness {harness_id:?}"),
                },
            )
            .await;
            return;
        };
        let store = self.store.clone();
        let thread_id = self.thread_id.clone();
        let bot_homes = self.settings.bot_homes.clone();
        let settings = turn.settings.clone();
        let prompt = turn.started.summary.prompt.clone();
        let turn_id = turn.started.summary.id.clone();
        let mut setup = SessionSetup {
            cwd: PathBuf::from(stored.summary.cwd),
            resume: stored.session_id,
            seed: None,
            system_prompt: Some(self.system_prompt()),
            env: self.harness_env(),
        };
        let future = Box::pin(async move {
            let input = prepare_input(store.clone(), thread_id.clone(), prompt, settings).await?;
            setup.seed = seed(&store, bot_homes.as_ref(), &thread_id, &turn_id).await?;
            match tokio::time::timeout(OPEN_TIMEOUT, Session::open(&config, setup)).await {
                Ok(Ok((session, events))) => Ok((session, events, input)),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_elapsed) => Err(format!("opening harness {harness_id:?} timed out")),
            }
        });
        self.execution = Execution::Opening(Opening { turn, future });
        self.emit_live(Some(Vec::new()), Some(Vec::new()));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one handler continues opening, submits a prompt, or starts a pending steer on the new session"
    )]
    pub(super) async fn handle_opened(&mut self, result: Opened) {
        let execution = std::mem::replace(&mut self.execution, Execution::Cold);
        match execution {
            Execution::Opening(opening) => match result {
                Ok((session, events, input)) => {
                    self.submit_ready(
                        opening.turn,
                        ReadyHarness { session, events },
                        input,
                        PromptExitPolicy::Fail,
                    )
                    .await;
                }
                Err(message) => {
                    self.finish_turn_parts(
                        opening.turn,
                        None,
                        None,
                        TurnEnd::Failed { message },
                        None,
                        false,
                    )
                    .await;
                }
            },
            Execution::Steering(Steering {
                turn,
                pending,
                stage: SteeringStage::Opening(_),
            }) => match result {
                Ok((session, events, _input)) => {
                    self.finish_turn_parts(
                        turn,
                        Some(ReadyHarness { session, events }),
                        Some(pending),
                        TurnEnd::Cancelled,
                        None,
                        false,
                    )
                    .await;
                }
                Err(message) => {
                    self.finish_turn_parts(
                        turn,
                        None,
                        Some(pending),
                        TurnEnd::Failed { message },
                        None,
                        false,
                    )
                    .await;
                }
            },
            other @ (Execution::Cold
            | Execution::Configuring(_)
            | Execution::Running(_)
            | Execution::Cancelling(_)
            | Execution::Steering(_)
            | Execution::Warm(_)
            | Execution::Halted(_)) => {
                self.execution = other;
                tracing::debug!("unexpected harness opened result");
            }
        }
    }

    async fn persist_session(&mut self, session_id: String) {
        if self.session_id.as_deref() == Some(session_id.as_str()) {
            return;
        }
        match self
            .store
            .set_session_id(self.thread_id.clone(), Some(&session_id))
            .await
        {
            Ok(()) => self.session_id = Some(session_id),
            Err(error) => self.emit(viz_protocol::ThreadEvent::Notice {
                level: NoticeLevel::Error,
                message: format!("could not persist session id: {error}"),
            }),
        }
    }

    pub(super) async fn fail_running(&mut self, message: String) {
        self.complete_turn_with(TurnEnd::Failed { message }, None, true)
            .await;
    }

    pub(super) async fn durable_failure(&mut self, error: StoreError) {
        self.fail_running(format!("could not persist transcript: {error}"))
            .await;
    }

    pub(super) async fn complete_turn_with(
        &mut self,
        end: TurnEnd,
        usage: Option<&Usage>,
        close_harness: bool,
    ) {
        let (end, close_harness) = match self.flush_block().await {
            Ok(()) => (end, close_harness),
            Err(error) => (
                TurnEnd::Failed {
                    message: format!("could not persist transcript: {error}"),
                },
                true,
            ),
        };
        let execution = std::mem::replace(&mut self.execution, Execution::Cold);
        let (turn, harness, pending) = match execution {
            Execution::Running(running) => (running.turn, Some(running.harness), None),
            Execution::Configuring(configuring) => {
                (configuring.turn, Some(configuring.harness), None)
            }
            Execution::Cancelling(cancelling) => (cancelling.turn, Some(cancelling.harness), None),
            Execution::Steering(steering) => match steering.stage {
                SteeringStage::Active(active) => {
                    let SteerActive { harness, .. } = *active;
                    (steering.turn, Some(harness), Some(steering.pending))
                }
                SteeringStage::Opening(_) => (steering.turn, None, Some(steering.pending)),
            },
            Execution::Opening(opening) => (opening.turn, None, None),
            other @ (Execution::Cold | Execution::Warm(_) | Execution::Halted(_)) => {
                self.execution = other;
                return;
            }
        };
        self.idle_deadline = None;
        let mut harness = harness;
        let closed = close_harness;
        if close_harness {
            drop(harness.take());
            self.options.clear();
            self.slash_commands.clear();
        }
        self.finish_turn_parts(turn, harness, pending, end, usage, closed)
            .await;
    }

    pub(super) async fn complete_without_pending(
        &mut self,
        turn: ActiveTurn,
        end: TurnEnd,
        closed: bool,
    ) {
        self.finish_turn_parts(turn, None, None, end, None, closed)
            .await;
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "finishing a turn commits its outcome, events, waiters, and pending steer"
    )]
    async fn finish_turn_parts(
        &mut self,
        turn: ActiveTurn,
        harness: Option<ReadyHarness>,
        pending: Option<PendingSteer>,
        end: TurnEnd,
        usage: Option<&Usage>,
        closed: bool,
    ) {
        let completion = match &end {
            TurnEnd::Completed => TurnCompletion::Completed,
            TurnEnd::Cancelled => TurnCompletion::Cancelled,
            TurnEnd::Failed { message } => TurnCompletion::Failed {
                error: message.clone(),
            },
        };
        let turn_id = turn.started.summary.id.clone();
        let reply_to = turn.started.reply_to.clone();
        let answer = turn.answer.clone();
        let finished = self
            .store
            .finish_turn(turn_id.clone(), completion, usage)
            .await;
        match finished {
            Ok(summary) => {
                self.last_turn = summary.status.outcome();
                self.emit_turn(summary.clone());
                self.workspace_changed();
                let outcome = summary.status.outcome().unwrap_or(TurnOutcome::Completed);
                let result = viz_protocol::WaitOutcome::Completed {
                    status: outcome,
                    answer: answer.clone(),
                    error: summary.error.clone(),
                };
                self.waiters.resolve_turn(&summary.id, &result);
                let (settled, barrier) = oneshot::channel();
                self.settle_barrier = Some(barrier);
                self.bus
                    .publish(super::events::ThreadLifecycleEvent::TurnEnded {
                        thread_id: self.thread_id.clone(),
                        turn_id,
                        outcome,
                        answer: answer.clone(),
                        error: summary.error.clone(),
                        reply_to,
                        settled: Some(settled),
                    });
                if self.child && !self.cancel.is_cancelled() {
                    self.bus
                        .publish(super::events::ThreadLifecycleEvent::ChildFinished {
                            child_thread_id: self.thread_id.clone(),
                            outcome,
                            answer: answer.clone(),
                            error: summary.error.clone(),
                        });
                }
                if closed {
                    self.emit_live(Some(Vec::new()), Some(Vec::new()));
                }
                let live_harness = if closed { None } else { harness };
                if let Some(pending) = pending {
                    if let Some(harness) = live_harness {
                        self.execution = Execution::Warm(Warm {
                            harness,
                            pending: Some(pending),
                        });
                        self.emit_live(None, None);
                        return;
                    }
                    self.discard_pending_steer(&pending);
                }
                if let Some(harness) = live_harness {
                    self.execution = Execution::Warm(Warm {
                        harness,
                        pending: None,
                    });
                } else {
                    self.execution = Execution::Cold;
                }
                self.settle_idle().await;
                Box::pin(self.maybe_start_child_wakeup()).await;
            }
            Err(error) => {
                drop(harness);
                if let Some(pending) = pending {
                    self.discard_pending_steer(&pending);
                }
                self.options.clear();
                self.slash_commands.clear();
                self.terminal_failure(format!("could not finish turn: {error}"));
            }
        }
    }

    pub(super) fn discard_pending_steer(&mut self, pending: &PendingSteer) {
        let turn_id = pending.turn_id.clone();
        let outcome = cancelled_outcome();
        self.waiters.resolve_turn(&turn_id, &outcome);
        self.remember_discarded(turn_id, outcome);
    }

    pub(super) fn resolve_discarded(
        &mut self,
        turn_id: TurnId,
        outcome: viz_protocol::WaitOutcome,
    ) {
        self.waiters.resolve_turn(&turn_id, &outcome);
        self.remember_discarded(turn_id, outcome);
    }

    pub(super) fn remember_discarded(
        &mut self,
        turn_id: TurnId,
        outcome: viz_protocol::WaitOutcome,
    ) {
        self.forget_discarded(&turn_id);
        if self.discarded_turns.len() == super::DISCARDED_TURN_CAP {
            let _evicted = self.discarded_turns.pop_front();
        }
        self.discarded_turns.push_back((turn_id, outcome));
    }

    pub(super) fn forget_discarded(&mut self, turn_id: &TurnId) {
        self.discarded_turns.retain(|(id, _)| id != turn_id);
    }

    pub(super) fn discarded_outcome(&self, turn_id: &TurnId) -> Option<viz_protocol::WaitOutcome> {
        self.discarded_turns
            .iter()
            .find_map(|(id, outcome)| (id == turn_id).then(|| outcome.clone()))
    }
}
