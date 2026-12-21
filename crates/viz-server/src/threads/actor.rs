//! The per-thread actor loop and its command/event handlers.

use std::{collections::BTreeMap, ops::ControlFlow};

use tokio::{sync::oneshot, time::Instant};
use viz_acp::{HarnessEvent, TurnEnd};
use viz_config::{CONFIG_ENV, THREAD_ENV};
use viz_protocol::{
    EntryCursor, EntryData, EntryId, Event, SendOutcome, StreamOverlay, ThreadDetail, ThreadEvent,
    ThreadSettings, Timer, TurnOrigin, TurnStatus, TurnSummary,
};

use super::{
    Actor, ChildFinished, MAX_PAGE_SIZE, SpawnAdmission, SpawnToken, StoreResult, Subscription,
    ThreadResult, ThreadsError,
    events::turn_started,
    execution::{
        ActiveTurn, Execution, PendingSteer, ReadyHarness, SteerActive, Steering, SteeringStage,
    },
    registry::Command,
    waiters::deliver,
};
use crate::store::{NewTurn, StartedTurn, StoreError, StoredThread, ThreadPatch, TurnStart};

pub(super) enum Wake {
    Command(Option<Command>),
    Opened(Box<super::execution::Opened>),
    Event(Option<HarnessEvent>),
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
            SteeringStage::Configuring(harness) => Wake::Event(harness.events.recv().await),
            SteeringStage::Active(active) => Wake::Event(active.harness.events.recv().await),
        },
        Execution::Warm(warm) => Wake::Event(warm.harness.events.recv().await),
        Execution::Cold | Execution::Halted(_) => std::future::pending().await,
    }
}

impl Actor {
    pub(super) async fn run(mut self) {
        loop {
            let deadline = self.deadline();
            let wake = {
                let Self {
                    execution,
                    commands,
                    cancel,
                    ..
                } = &mut self;
                let timer = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now));
                tokio::select! {
                    () = cancel.cancelled() => Wake::Stop,
                    command = commands.recv() => Wake::Command(command),
                    wake = next_harness_wake(execution) => wake,
                    () = timer, if deadline.is_some() => Wake::Timer,
                }
            };
            match wake {
                Wake::Stop | Wake::Command(None) => break,
                Wake::Command(Some(command)) => {
                    if self.handle_command(command).await.is_break() {
                        break;
                    }
                }
                Wake::Opened(result) => self.handle_opened(*result).await,
                Wake::Event(Some(event)) => self.handle_event(event).await,
                Wake::Event(None) => {
                    self.harness_gone("harness event stream closed".to_owned())
                        .await;
                }
                Wake::Timer => self.handle_deadline().await,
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
                self.drop_idle_harness();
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
        let _ = self
            .submit_turn(NewTurn {
                text: wakeup,
                attachments: Vec::new(),
                origin: TurnOrigin::Agent,
                reply_to: None,
                turn_id: None,
            })
            .await?;
        Ok(true)
    }

    async fn on_fire_timer(
        &mut self,
        timer: Timer,
        next_due_at: Option<i64>,
    ) -> ThreadResult<Option<TurnSummary>> {
        self.ensure_running()?;
        if self.execution.is_busy() {
            return Ok(None);
        }
        let stored = self.thread().await?;
        let Some(started) = self
            .store
            .fire_timer(self.thread_id.clone(), &timer, next_due_at)
            .await?
        else {
            return Ok(None);
        };
        let summary = started.summary.clone();
        self.start_claimed(started, stored.summary.settings).await;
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

    async fn update(&mut self, patch: ThreadPatch) -> ThreadResult<StoredThread> {
        let updated = self
            .store
            .update_thread(self.thread_id.clone(), patch)
            .await
            .map_err(|error| match error {
                StoreError::Invalid(message) | StoreError::Conflict(message) => {
                    ThreadsError::Conflict(message)
                }
                other @ (StoreError::Open { .. }
                | StoreError::Migrate(_)
                | StoreError::SchemaMismatch { .. }
                | StoreError::Database(_)
                | StoreError::Json(_)
                | StoreError::Corrupt(_)
                | StoreError::NoThread(_)
                | StoreError::NoTurn(_)) => other.into(),
            })?;
        if updated.harness_changed {
            self.drop_idle_harness();
        }
        self.session_id.clone_from(&updated.thread.session_id);
        self.workspace_changed();
        Ok(updated.thread)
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
            self.drop_idle_harness();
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

    async fn handle_event(&mut self, event: HarnessEvent) {
        match event {
            HarnessEvent::Delta { entry, kind, chunk } => self.on_delta(entry, kind, chunk).await,
            HarnessEvent::Tool { entry, call } => {
                let status = call.status;
                if let Some(turn) = self.active_turn_mut() {
                    let key = entry.as_str().to_owned();
                    if status == viz_protocol::ToolStatus::Running {
                        let _ = turn.open_tools.insert(key);
                    } else {
                        let _ = turn.open_tools.remove(&key);
                    }
                }
                self.durable(entry, EntryData::Tool(call)).await;
                self.maybe_send_steer_cancel().await;
            }
            HarnessEvent::Plan { entries } => {
                let Some(entry) = self
                    .active_turn_mut()
                    .map(|turn| turn.plan_entry_id.get_or_insert_with(EntryId::new).clone())
                else {
                    return;
                };
                self.durable(entry, EntryData::Plan { entries }).await;
            }
            HarnessEvent::Question(pending) => self.on_question(pending),
            HarnessEvent::Withdrawn(id) => {
                let removed = self
                    .active_turn_mut()
                    .is_some_and(|turn| turn.questions.remove(&id).is_some());
                if removed {
                    self.emit_live(None, None);
                }
            }
            HarnessEvent::Usage(_) => {}
            HarnessEvent::Options(options) => {
                self.options = options;
                self.emit_live(Some(self.options.clone()), None);
            }
            HarnessEvent::Commands(commands) => {
                self.slash_commands = commands;
                self.emit_live(None, Some(self.slash_commands.clone()));
            }
            HarnessEvent::Title(title) => self.on_title(&title).await,
            HarnessEvent::Compaction { entry, summary } => {
                self.durable(entry, EntryData::Compaction { summary }).await;
            }
            HarnessEvent::Error { entry, message } => {
                self.durable(entry, EntryData::Error { message }).await;
            }
            HarnessEvent::Notice { level, message } => {
                self.emit(ThreadEvent::Notice { level, message });
            }
            HarnessEvent::TurnDone { end, usage } => {
                self.complete_turn(end, Some(&usage)).await;
            }
            HarnessEvent::Exited { message } => self.harness_gone(message).await,
        }
    }

    async fn durable(&mut self, entry_id: EntryId, data: EntryData) {
        if let Err(error) = self.flush_block().await {
            return self.durable_failure(error).await;
        }
        match self.persist_entry(entry_id, data).await {
            Ok(entry) => self.emit(ThreadEvent::EntryUpserted { entry }),
            Err(error) => self.durable_failure(error).await,
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    pub(super) async fn persist_entry(
        &mut self,
        entry_id: EntryId,
        data: EntryData,
    ) -> Result<viz_protocol::Entry, StoreError> {
        let turn_id = self
            .active_turn()
            .map(|turn| turn.started.summary.id.clone());
        self.store
            .upsert_entry(self.thread_id.clone(), entry_id, turn_id, data)
            .await
    }

    async fn on_title(&mut self, title: &str) {
        if !title.is_empty()
            && self
                .store
                .set_title_if_empty(self.thread_id.clone(), title)
                .await
                .unwrap_or(false)
        {
            self.workspace_changed();
        }
    }

    pub(super) async fn submit_turn(&mut self, turn: NewTurn) -> ThreadResult<SendOutcome> {
        self.ensure_running()?;
        if matches!(self.execution, Execution::Cold | Execution::Warm(_)) {
            let stored = self.thread().await?;
            let started = match self.store.start_turn(self.thread_id.clone(), turn).await? {
                TurnStart::Created(started) | TurnStart::Existing(started) => started,
            };
            let summary = started.summary.clone();
            if started.summary.status == TurnStatus::Running {
                self.start_claimed(started, stored.summary.settings).await;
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
            if let Some(existing) = self.store.turn(turn_id).await? {
                if existing.thread_id != self.thread_id {
                    return Err(ThreadsError::Conflict(format!(
                        "turn {turn_id} belongs to another thread"
                    )));
                }
                return Ok(SendOutcome::Started(existing));
            }
        }
        if self.execution.pending_steer().is_some() {
            return Err(ThreadsError::Conflict(
                "a steer is already pending for this thread".to_owned(),
            ));
        }
        let pending = PendingSteer {
            turn_id: requested.unwrap_or_default(),
            text: turn.text,
            attachments: turn.attachments,
            origin: turn.origin,
            reply_to: turn.reply_to,
        };
        let outcome = SendOutcome::Steering {
            turn_id: pending.turn_id.clone(),
        };
        self.enter_steering(pending).await?;
        Ok(outcome)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one transition records the pending steer and sends a tool-safe cancel"
    )]
    async fn enter_steering(&mut self, pending: PendingSteer) -> ThreadResult<()> {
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
                self.execution = Execution::Steering(Steering {
                    turn: configuring.turn,
                    pending,
                    stage: SteeringStage::Configuring(configuring.harness),
                });
                self.emit_live(None, None);
            }
            Execution::Running(running) => {
                let had_questions = !running.turn.questions.is_empty();
                let no_tools = running.turn.open_tools.is_empty();
                let mut turn = running.turn;
                if had_questions {
                    turn.cancel_questions();
                }
                self.execution = Execution::Steering(Steering {
                    turn,
                    pending,
                    stage: SteeringStage::Active(SteerActive {
                        harness: running.harness,
                        cancel_sent: false,
                        deadline: None,
                    }),
                });
                self.emit_live(None, None);
                if had_questions || no_tools {
                    self.send_steer_cancel().await;
                }
            }
            Execution::Cancelling(cancelling) => {
                self.execution = Execution::Steering(Steering {
                    turn: cancelling.turn,
                    pending,
                    stage: SteeringStage::Active(SteerActive {
                        harness: cancelling.harness,
                        cancel_sent: true,
                        deadline: cancelling.deadline,
                    }),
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

    pub(super) async fn maybe_send_steer_cancel(&mut self) {
        let should_send = if let Execution::Steering(steering) = &self.execution
            && let SteeringStage::Active(active) = &steering.stage
        {
            !active.cancel_sent && steering.turn.open_tools.is_empty()
        } else {
            false
        };
        if should_send {
            self.send_steer_cancel().await;
        }
    }

    async fn send_steer_cancel(&mut self) {
        let result = if let Execution::Steering(Steering {
            stage: SteeringStage::Active(active),
            ..
        }) = &self.execution
            && !active.cancel_sent
        {
            Some(active.harness.session.cancel())
        } else {
            None
        };
        match result {
            Some(Ok(())) => {
                if let Execution::Steering(Steering {
                    stage: SteeringStage::Active(active),
                    ..
                }) = &mut self.execution
                {
                    active.cancel_sent = true;
                }
            }
            Some(Err(error)) => {
                tracing::debug!(%error, "sending steer cancel failed");
                self.complete_turn_with(TurnEnd::Cancelled, None, true)
                    .await;
            }
            None => {}
        }
    }

    pub(super) async fn start_claimed(&mut self, started: StartedTurn, settings: ThreadSettings) {
        let harness = match std::mem::replace(&mut self.execution, Execution::Cold) {
            Execution::Warm(warm) => Some(warm.harness),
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
        self.start_claimed_with_harness(started, settings, harness)
            .await;
    }

    pub(super) async fn start_claimed_with_harness(
        &mut self,
        started: StartedTurn,
        settings: ThreadSettings,
        harness: Option<ReadyHarness>,
    ) {
        self.idle_deadline = None;
        self.emit_turn(started.summary.clone());
        self.bus.publish(turn_started(
            &self.thread_id,
            &started.summary.id,
            started.reply_to.as_deref(),
        ));
        self.workspace_changed();
        let turn = ActiveTurn::new(started, settings);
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
            self.launch_on_ready(turn, harness, true).await;
        } else {
            self.start_opening_with_turn(turn).await;
        }
    }
}

fn busy_conflict() -> ThreadsError {
    ThreadsError::Conflict("thread is active".to_owned())
}
