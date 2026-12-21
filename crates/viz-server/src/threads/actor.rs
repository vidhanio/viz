//! The per-thread actor loop and its command/event handlers.

use std::{collections::BTreeMap, ops::ControlFlow};

use tokio::{sync::oneshot, time::Instant};
use viz_acp::{CancelMode, HarnessEvent, TurnEnd};
use viz_config::{CONFIG_ENV, THREAD_ENV};
use viz_protocol::{
    EntryCursor, EntryData, EntryId, Event, SendOutcome, StreamOverlay, ThreadDetail, ThreadEvent,
    Timer, TurnOrigin, TurnStatus, TurnSummary,
};

use super::{
    Actor, ChildFinished, MAX_PAGE_SIZE, SpawnAdmission, SpawnToken, StoreResult, Subscription,
    ThreadResult, ThreadsError,
    events::turn_started,
    execution::{
        ActiveTurn, Execution, PendingSteer, PromptExitPolicy, ReadyHarness, SteerActive,
        SteerCancel, Steering, SteeringStage,
    },
    idle::{IdleTicket, Warm},
    registry::Command,
    waiters::{cancelled_outcome, deliver},
};
use crate::{
    catalog::ResolvedSettings,
    store::{NewTurn, StartedTurn, StoreError, StoredThread, TurnStart},
};

pub(super) enum Wake {
    Command(Option<Command>),
    Evict(Option<IdleTicket>),
    Opened(Box<super::execution::Opened>),
    Event(Option<HarnessEvent>),
    Settled,
    Timer,
    Stop,
}

pub(super) async fn next_harness_wake(execution: &mut Execution) -> Wake {
    match execution {
        Execution::Opening(opening) => Wake::Opened(Box::new(opening.future.as_mut().await)),
        Execution::Configuring(configuring) => Wake::Event(configuring.harness.events.recv().await),
        Execution::Running(running) => Wake::Event(running.harness.events.recv().await),
        Execution::Cancelling(cancelling) => Wake::Event(cancelling.harness.events.recv().await),
        Execution::Steering(steering) => match &mut steering.stage {
            SteeringStage::Opening(future) => Wake::Opened(Box::new(future.as_mut().await)),
            SteeringStage::Active(active) => Wake::Event(active.harness.events.recv().await),
        },
        Execution::Warm(warm) => Wake::Event(warm.harness.events.recv().await),
        Execution::Cold | Execution::Halted(_) => std::future::pending().await,
    }
}

async fn next_settle(barrier: &mut Option<oneshot::Receiver<()>>) {
    if let Some(receiver) = barrier {
        let _settled = receiver.await;
    } else {
        std::future::pending::<()>().await;
    }
}

impl Actor {
    pub(super) async fn run(mut self) {
        loop {
            let deadline = self.deadline();
            let awaiting_settle = self.settle_barrier.is_some();
            let wake = {
                let Self {
                    execution,
                    commands,
                    evictions,
                    cancel,
                    settle_barrier,
                    ..
                } = &mut self;
                let timer = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now));
                tokio::select! {
                    () = cancel.cancelled() => Wake::Stop,
                    command = commands.recv() => Wake::Command(command),
                    eviction = evictions.recv() => Wake::Evict(eviction),
                    wake = next_harness_wake(execution) => wake,
                    () = next_settle(settle_barrier), if awaiting_settle => Wake::Settled,
                    () = timer, if deadline.is_some() => Wake::Timer,
                }
            };
            match wake {
                Wake::Stop | Wake::Command(None) | Wake::Evict(None) => break,
                Wake::Command(Some(command)) => {
                    if self.handle_command(command).await.is_break() {
                        break;
                    }
                }
                Wake::Evict(Some(ticket)) => self.on_evict_idle(ticket).await,
                Wake::Opened(result) => self.handle_opened(*result).await,
                Wake::Event(Some(event)) => self.handle_event(event).await,
                Wake::Event(None) => {
                    self.harness_gone("harness event stream closed".to_owned())
                        .await;
                }
                Wake::Settled => {
                    self.settle_barrier = None;
                    self.resume_after_settle().await;
                }
                Wake::Timer => self.handle_deadline().await,
            }
            if self.settle_barrier.is_none()
                && self.execution.is_idle()
                && self.pending_child.is_some()
            {
                self.maybe_start_child_wakeup().await;
            }
            self.publish_summary().await;
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let stream = self.active_turn().and_then(|turn| turn.stream_due);
        [self.idle_deadline, stream, self.execution.cancel_deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) async fn handle_deadline(&mut self) {
        let now = Instant::now();
        if self
            .active_turn()
            .and_then(|turn| turn.stream_due)
            .is_some_and(|due| now >= due)
        {
            self.flush_stream();
        }
        if self
            .execution
            .cancel_deadline()
            .is_some_and(|due| now >= due)
        {
            self.complete_turn_with(TurnEnd::Cancelled, None, true)
                .await;
            return;
        }
        if self.idle_deadline.is_some_and(|due| now >= due) {
            self.idle_deadline = None;
            if matches!(self.execution, Execution::Warm(_)) {
                self.drop_idle_harness().await;
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> ControlFlow<()> {
        match command {
            Command::Send { turn, reply } => deliver(reply, self.submit_turn(turn).await),
            Command::WaitTurn { turn_id, reply } => self.on_wait_turn(turn_id, reply).await,
            Command::ReserveSpawn { key, reply } => {
                deliver(reply, self.on_reserve_spawn(key).await);
            }
            Command::ChildFinished { result, reply } => {
                deliver(reply, self.on_child_finished(result).await);
            }
            Command::Stop(reply) => deliver(reply, self.on_stop().await),
            Command::Answer {
                request_id,
                answer,
                reply,
            } => deliver(reply, self.on_answer(request_id, answer)),
            Command::FireTimer {
                timer,
                next_due_at,
                reply,
            } => deliver(reply, self.on_fire_timer(timer, next_due_at).await),
            Command::Wait(reply) => self.on_wait(reply).await,
            Command::Observe(reply) => deliver(reply, self.on_observe().await),
            Command::Detail(reply) => deliver(reply, self.thread_detail().await),
            Command::Drain { reply } => {
                deliver(reply, self.on_drain().await);
            }
            Command::Update { patch, reply } => deliver(reply, self.update(patch).await),
            Command::Move { cwd, repo, reply } => {
                deliver(reply, self.relocate(cwd, repo).await);
            }
            Command::Delete(reply) => {
                let result = self.on_delete().await;
                let deleted = result.is_ok();
                deliver(reply, result);
                if deleted {
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    }

    async fn on_reserve_spawn(&mut self, key: String) -> ThreadResult<SpawnAdmission> {
        self.reserved_spawns.retain(|_, sender| !sender.is_closed());
        if let Some(link) = self
            .store
            .find_child_by_key(self.thread_id.clone(), &key)
            .await?
        {
            return Ok(SpawnAdmission::Existing(link));
        }
        if self.reserved_spawns.contains_key(&key) {
            return Err(ThreadsError::Conflict(format!(
                "spawn key {key:?} is already in progress"
            )));
        }
        let (sender, receiver) = oneshot::channel();
        self.reserved_spawns.insert(key, sender);
        Ok(SpawnAdmission::Reserved(SpawnToken {
            _receiver: receiver,
        }))
    }

    async fn on_child_finished(&mut self, result: ChildFinished) -> ThreadResult<bool> {
        self.ensure_running()?;
        let summary = result.summary();
        let wakeup = result.wakeup_prompt();
        let entry = self
            .store
            .upsert_entry(
                self.thread_id.clone(),
                EntryId::new(),
                None,
                EntryData::TaskResult {
                    child: result.child,
                    title: result.title,
                    status: result.outcome,
                    summary,
                },
            )
            .await?;
        self.emit(ThreadEvent::EntryUpserted { entry });
        if self.execution.is_busy() || self.settle_barrier.is_some() {
            self.pending_child.get_or_insert_with(Vec::new).push(wakeup);
            self.clear_idle_registration();
        } else {
            let _ = self
                .submit_turn(NewTurn {
                    text: wakeup,
                    attachments: Vec::new(),
                    origin: TurnOrigin::Agent,
                    reply_to: None,
                    turn_id: None,
                })
                .await?;
        }
        Ok(true)
    }

    async fn on_fire_timer(
        &mut self,
        timer: Timer,
        next_due_at: Option<i64>,
    ) -> ThreadResult<Option<TurnSummary>> {
        self.ensure_running()?;
        if !self.execution.is_idle() {
            return Ok(None);
        }
        self.wait_settle().await;
        let stored = match self.thread().await {
            Ok(stored) => stored,
            Err(error) => {
                self.sync_idle_registration().await;
                return Err(error.into());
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
                self.sync_idle_registration().await;
                return Err(error.into());
            }
        };
        let fired = match self
            .store
            .fire_timer(self.thread_id.clone(), &timer, next_due_at)
            .await
        {
            Ok(fired) => fired,
            Err(error) => {
                self.sync_idle_registration().await;
                return Err(error.into());
            }
        };
        let Some(started) = fired else {
            self.sync_idle_registration().await;
            return Ok(None);
        };
        let summary = started.summary.clone();
        self.start_claimed(started, resolved).await;
        Ok(Some(summary))
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    pub(super) async fn thread_detail(&mut self) -> ThreadResult<ThreadDetail> {
        let id = self.thread_id.clone();
        let Some(stored) = self.store.get_thread(id.clone()).await? else {
            return Err(StoreError::NoThread(id).into());
        };
        let running_turn = self
            .store
            .running_turn(id)
            .await?
            .map(|started| started.summary);
        let pending_question = self
            .active_turn()
            .and_then(|turn| turn.questions.values().next())
            .map(|pending| pending.question().clone());
        let mut summary = stored.summary;
        summary.status = self.live_state().status();
        Ok(ThreadDetail {
            summary,
            available_options: self.options.clone(),
            commands: self.slash_commands.clone(),
            pending_question,
            running_turn,
            presence: self.presence(),
        })
    }

    pub(super) async fn on_observe(&mut self) -> ThreadResult<Subscription> {
        let events = self.events.subscribe();
        let revision = self.revision;
        let detail = self.thread_detail().await?;
        let page = self
            .store
            .read_entries(self.thread_id.clone(), EntryCursor::Latest, MAX_PAGE_SIZE)
            .await?;
        let overlay = self
            .active_turn()
            .and_then(|turn| turn.block.as_ref())
            .filter(|block| block.sent > 0)
            .map(|block| StreamOverlay {
                entry_id: block.entry.clone(),
                kind: block.kind,
                text: block.text[..block.sent].to_owned(),
            });
        Ok(Subscription {
            detail,
            page,
            overlay,
            revision,
            events,
        })
    }

    async fn relocate(&mut self, cwd: String, repo: String) -> ThreadResult<StoredThread> {
        let current = self.thread().await?;
        if current.summary.bot.is_some() {
            return Err(ThreadsError::Conflict(
                "configured bot home threads cannot move".to_owned(),
            ));
        }
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let id = self.thread_id.clone();
        let updated = self.store.move_thread(id, &cwd, &repo).await?;
        if updated.summary.cwd != current.summary.cwd || updated.session_id != current.session_id {
            self.drop_idle_harness().await;
        }
        self.session_id.clone_from(&updated.session_id);
        self.workspace_changed();
        Ok(updated)
    }

    async fn on_delete(&mut self) -> ThreadResult<bool> {
        let current = self.thread().await?;
        if current.summary.bot.is_some() {
            return Err(ThreadsError::Conflict(
                "configured bot home threads cannot be deleted".to_owned(),
            ));
        }
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let deleted = self.store.delete_thread(self.thread_id.clone()).await?;
        if deleted {
            self.summary_changed = false;
            self.send_workspace(Event::ThreadRemoved {
                id: self.thread_id.clone(),
            });
        }
        Ok(deleted)
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn busy(&mut self) -> StoreResult<bool> {
        if self.execution.is_busy() {
            return Ok(true);
        }
        Ok(self
            .store
            .running_turn(self.thread_id.clone())
            .await?
            .is_some())
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    pub(super) async fn thread(&mut self) -> StoreResult<StoredThread> {
        let id = self.thread_id.clone();
        let stored = self.store.get_thread(id.clone()).await?;
        stored.ok_or_else(|| StoreError::NoThread(id))
    }

    pub(super) fn system_prompt(&self) -> String {
        super::SYSTEM_PROMPT.replace("{thread}", self.thread_id.as_str())
    }

    pub(super) fn harness_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::from([(THREAD_ENV.to_owned(), self.thread_id.to_string())]);
        if let Some(config) = &self.settings.config_path {
            env.insert(CONFIG_ENV.to_owned(), config.to_string_lossy().into_owned());
        }
        env
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one admission path handles idle starts, steering, idempotency, and reservations"
    )]
    pub(super) async fn submit_turn(&mut self, turn: NewTurn) -> ThreadResult<SendOutcome> {
        self.ensure_running()?;
        if self.execution.is_idle() {
            self.wait_settle().await;
            let stored = match self.thread().await {
                Ok(stored) => stored,
                Err(error) => {
                    self.sync_idle_registration().await;
                    return Err(error.into());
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
                    self.sync_idle_registration().await;
                    return Err(error.into());
                }
            };
            let reservation = match &turn.turn_id {
                Some(turn_id) => match self.pending_turn_ids.reserve(turn_id) {
                    Ok(reservation) => Some(reservation),
                    Err(error) => {
                        self.sync_idle_registration().await;
                        return Err(error);
                    }
                },
                None => None,
            };
            let started = self.store.start_turn(self.thread_id.clone(), turn).await;
            drop(reservation);
            let started = match started {
                Ok(TurnStart::Created(started) | TurnStart::Existing(started)) => started,
                Err(error) => {
                    self.sync_idle_registration().await;
                    return Err(error.into());
                }
            };
            let summary = started.summary.clone();
            if started.summary.status == TurnStatus::Running {
                self.start_claimed(started, resolved).await;
            } else {
                self.sync_idle_registration().await;
            }
            return Ok(SendOutcome::Started(summary));
        }
        let requested = turn.turn_id.clone();
        if let Some(turn_id) = &requested {
            if let Some(active) = self.active_turn()
                && &active.started.summary.id == turn_id
            {
                return Ok(SendOutcome::Started(active.started.summary.clone()));
            }
            if let Some(pending) = self.execution.pending_steer()
                && &pending.turn_id == turn_id
            {
                return Ok(SendOutcome::Steering {
                    turn_id: turn_id.clone(),
                });
            }
        }
        let turn_id = requested.clone().unwrap_or_default();
        let reservation = self.pending_turn_ids.reserve(&turn_id)?;
        if let Some(requested_id) = &requested
            && let Some(existing) = self.store.turn(requested_id).await?
        {
            if existing.thread_id != self.thread_id {
                return Err(ThreadsError::Conflict(format!(
                    "turn {requested_id} belongs to another thread"
                )));
            }
            return Ok(SendOutcome::Started(existing));
        }
        if self.execution.pending_steer().is_some() {
            return Err(ThreadsError::Conflict(
                "a steer is already pending for this thread".to_owned(),
            ));
        }
        self.forget_discarded(&turn_id);
        let pending = PendingSteer {
            turn_id,
            text: turn.text,
            attachments: turn.attachments,
            origin: turn.origin,
            reply_to: turn.reply_to,
            reservation,
        };
        let outcome = SendOutcome::Steering {
            turn_id: pending.turn_id.clone(),
        };
        self.enter_steering(pending)?;
        Ok(outcome)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one transition records the pending steer and sends a tool-safe cancel"
    )]
    fn enter_steering(&mut self, pending: PendingSteer) -> ThreadResult<()> {
        let execution = std::mem::replace(&mut self.execution, Execution::Cold);
        match execution {
            Execution::Opening(opening) => {
                self.execution = Execution::Steering(Steering {
                    turn: opening.turn,
                    pending,
                    stage: SteeringStage::Opening(opening.future),
                });
                self.emit_live(None, None);
            }
            Execution::Configuring(configuring) => {
                self.execution = Execution::Configuring(configuring);
                return Err(ThreadsError::Conflict(
                    "thread is configuring a turn".to_owned(),
                ));
            }
            Execution::Running(running) => {
                let turn = running.turn;
                self.execution = Execution::Steering(Steering {
                    turn,
                    pending,
                    stage: SteeringStage::Active(Box::new(SteerActive {
                        harness: running.harness,
                        cancel: SteerCancel::WaitingForTools,
                    })),
                });
                self.emit_live(None, None);
                if let Execution::Steering(Steering {
                    stage: SteeringStage::Active(active),
                    ..
                }) = &self.execution
                    && let Err(error) = active.harness.session.cancel(CancelMode::WhenToolsIdle)
                {
                    tracing::debug!(%error, "sending steer cancel failed");
                }
            }
            Execution::Cancelling(cancelling) => {
                let deadline = cancelling
                    .deadline
                    .unwrap_or_else(|| Instant::now() + self.settings.cancel_grace);
                self.execution = Execution::Steering(Steering {
                    turn: cancelling.turn,
                    pending,
                    stage: SteeringStage::Active(Box::new(SteerActive {
                        harness: cancelling.harness,
                        cancel: SteerCancel::Cancelling { deadline },
                    })),
                });
                self.emit_live(None, None);
            }
            other @ (Execution::Cold
            | Execution::Steering(_)
            | Execution::Warm(_)
            | Execution::Halted(_)) => {
                self.execution = other;
                return Err(ThreadsError::Conflict(
                    "a steer is already pending for this thread".to_owned(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn on_cancel_sent(&mut self) {
        let grace = self.settings.cancel_grace;
        if let Execution::Steering(Steering {
            stage: SteeringStage::Active(active),
            ..
        }) = &mut self.execution
            && matches!(active.cancel, SteerCancel::WaitingForTools)
        {
            active.cancel = SteerCancel::Cancelling {
                deadline: Instant::now() + grace,
            };
        }
    }

    pub(super) async fn start_claimed(&mut self, started: StartedTurn, resolved: ResolvedSettings) {
        let harness = match std::mem::replace(&mut self.execution, Execution::Cold) {
            Execution::Warm(warm) => Some(warm.into_harness()),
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
        self.start_claimed_with_harness(started, resolved, harness, PromptExitPolicy::Reopen)
            .await;
    }

    pub(super) async fn start_claimed_with_harness(
        &mut self,
        started: StartedTurn,
        resolved: ResolvedSettings,
        harness: Option<ReadyHarness>,
        policy: PromptExitPolicy,
    ) {
        self.forget_discarded(&started.summary.id);
        self.idle_deadline = None;
        self.emit_turn(started.summary.clone());
        self.bus.publish(turn_started(
            &self.thread_id,
            &started.summary.id,
            started.reply_to.as_deref(),
        ));
        self.workspace_changed();
        let turn = ActiveTurn::new(started, resolved);
        let prompt = EntryData::Prompt {
            text: turn.started.summary.prompt.text.clone(),
            attachments: turn.started.summary.prompt.attachments.clone(),
            origin: turn.started.summary.origin,
        };
        let persisted = self
            .store
            .upsert_entry(
                self.thread_id.clone(),
                EntryId::new(),
                Some(turn.started.summary.id.clone()),
                prompt,
            )
            .await;
        match persisted {
            Ok(entry) => self.emit(ThreadEvent::EntryUpserted { entry }),
            Err(error) => {
                let message = format!("could not persist prompt entry: {error}");
                self.close_for_start_failure(turn, harness, TurnEnd::Failed { message })
                    .await;
                return;
            }
        }
        if self.cancel.is_cancelled() {
            self.close_for_start_failure(turn, harness, TurnEnd::Cancelled)
                .await;
            return;
        }
        if let Some(harness) = harness {
            self.launch_on_ready(turn, harness, policy).await;
        } else {
            self.start_opening_with_turn(turn).await;
        }
    }
}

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
            Err(_error) => {
                self.discard_pending_steer(&pending);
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

fn busy_conflict() -> ThreadsError {
    ThreadsError::Conflict("thread is active".to_owned())
}
