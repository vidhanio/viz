//! Binds a process to one ACP session, opens its update stream, and drives
//! prompted and idle turns.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    future::{Future, Ready},
    mem,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use agent_client_protocol::schema::MaybeUndefined;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::sleep_until,
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AgentInfo, CommandSource, ConfigOption, ContextUsage, NoticeSeverity, OptionChange,
    OptionValue, SessionNotice, SlashCommand, SubagentInfo, SubagentState, TurnTokens, TurnUsage,
    UsageCost,
};

use crate::{
    Body, Client, ClientEvents, Error, HarnessConfig, Harnesses, LiveTurn, ObservedUpdate,
    OpenSession, Output, SessionSetup, StoredAttachment, Transcript, UpdateSink,
    client::{OpenedSession, SessionOrigin, Startup},
    connection::Connection,
    error::Result,
    failure::PromptProgress,
    local_io::Host,
    options::{
        Desired, LEGACY_MODE, Selection, model_option, normalize, reconcile, thinking_option,
        with_legacy_modes,
    },
    prompt::build_prompt,
    schema::{
        AvailableCommand, AvailableCommandInput, ConfigOptionUpdate, ContentBlock,
        CurrentModeUpdate, IdleStopReason, PromptRequest, PromptResponse, SessionConfigOption,
        SessionInfoUpdate, SessionModeId, SessionModeState, SessionNotification, SessionUpdate,
        StateUpdate, StopReason, SubagentUpdate, UsageUpdate,
    },
};

/// Inputs for opening a session on a freshly started harness.
#[derive(Debug)]
pub struct SessionLaunch<'a> {
    pub harnesses: &'a Harnesses,
    pub config: &'a HarnessConfig,
    pub setup: SessionSetup,
    pub operation: OpenSession<'a>,
    /// Extra environment variables for the harness process.
    pub env: &'a [(String, String)],
    pub events: ClientEvents,
}

/// A thread's open ACP session. Dropping it stops the harness.
/// One prompt turn's input.
#[derive(Debug)]
pub struct Prompt<'a> {
    pub prompt: &'a viz_protocol::Prompt,
    pub handoff: Option<&'a str>,
    pub cwd: &'a std::path::Path,
    /// The live turn's identity; text run keys extend it.
    pub turn: String,
    pub attachments: &'a [StoredAttachment],
    /// Cancelling sends `session/cancel` at once; the turn then ends
    /// `cancelled`.
    pub cancel: CancellationToken,
    /// Steering waits until no tool calls are open before sending
    /// `session/cancel`, so tool execution finishes cleanly before
    /// interjecting.
    pub steer: CancellationToken,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The agent's message text.
    pub answer: String,
    /// The ACP stop reason, such as `end_turn` or `cancelled`.
    pub stop_reason: StopReason,
    /// Per-turn token usage, when reported with the response.
    pub usage: Option<TurnUsage>,
}

/// Locates the config option a selection applies to.
type OptionFinder = fn(&[ConfigOption]) -> Option<&ConfigOption>;

/// A turn's result and the final transcript output that belongs with it.
#[derive(Debug)]
pub struct Finished {
    /// The harness's answer, or why the turn failed after it began.
    pub outcome: Result<Outcome>,
    /// Entries and session state to commit with the outcome in one writer
    /// transaction.
    pub output: FinalOutput,
}

/// The final transcript batch and session snapshot of a turn.
#[derive(Debug)]
pub struct FinalOutput {
    /// The ACP session the entries belong to.
    pub session: String,
    /// Final entries, in commit order, with no live tail.
    pub entries: Vec<Output>,
    /// Session state to persist with the entries.
    pub snapshot: Option<SessionSnapshot>,
}
/// An idle turn's input: output the harness sends with no prompt running.
#[derive(Debug)]
pub struct Follow {
    /// The live turn's identity; text run keys extend it.
    pub turn: String,
    /// Cancelling ends the turn and stops the harness, which has no prompt
    /// to cancel.
    pub cancel: CancellationToken,
    /// Input is waiting: the turn ends once no tools are open.
    pub steer: CancellationToken,
}

/// How [`Session::run_turn`] ended, with what the end of the turn produced.
struct Ran {
    ended: Ended,
    /// `session/cancel` was sent.
    cancelling: bool,
    saw_update: bool,
    entries: Vec<Output>,
    snapshot: Option<SessionSnapshot>,
}

enum Ended {
    /// The harness answered the prompt, or failed to.
    Answer(Result<PromptResponse>),
    Idle(IdleEnd),
    /// A publish failed, or a cancelled prompt did not settle in time.
    Failed(Error),
}

pub struct Session {
    agent: Client,
    changes: watch::Receiver<()>,
    updates: watch::Receiver<()>,
    id: String,
    config: HarnessConfig,
    origin: SessionOrigin,
    /// A prompt was sent, so a new session is one the harness has saved.
    prompted: bool,
    /// System instructions for a harness that cannot take them as a system
    /// prompt, sent ahead of the session's first prompt instead.
    instructions: Option<String>,
    /// A failed or abandoned turn left the session in an unknown state.
    broken: bool,
}

impl Session {
    /// Starts the harness in `cwd` with `env` added to its environment and
    /// opens the thread's session as `operation` says. `events` receives the
    /// harness's requests. A system prompt the harness cannot take is sent
    /// ahead of a new session's first prompt. A restore the harness cannot do
    /// opens a new session, which [`Self::fell_back`] reports.
    ///
    /// Dropping the future stops the harness.
    ///
    /// # Errors
    /// Returns handshake or session request errors.
    pub async fn open(launch: SessionLaunch<'_>) -> Result<Self> {
        let SessionLaunch {
            harnesses,
            config,
            mut setup,
            operation,
            env,
            events,
        } = launch;
        let (changes, subscriptions) = watch::channel(());
        let (updates, ready) = watch::channel(());
        let notices = events.notices.clone();
        let agent = Client::start(Startup {
            harnesses,
            config,
            cwd: &setup.cwd,
            env,
            updates: UpdateSink::Ignore,
            session: Some(Box::new(SessionSink::new(changes, updates, notices))),
            events,
        })
        .await?;
        let instructions = if agent.capabilities().system_prompt {
            None
        } else {
            setup.take_instruction_text()
        };
        if !agent.capabilities().additional_directories {
            setup.additional_directories.clear();
        }
        let opened = match agent
            .with_deadline("opening session".to_owned(), agent.open(&setup, operation))
            .await
        {
            Ok(opened) => opened,
            Err(error) => {
                agent.close().await;
                return Err(error);
            }
        };
        let session_id = opened.id.0.to_string();
        let origin = opened.origin;
        let meta = BoundMeta::from_client(&agent);
        agent
            .connection
            .session(|reply| SessionCommand::Bind(Box::new(opened), Box::new(meta), reply))
            .await;
        // A restored session already saw them in its history.
        let instructions = instructions.filter(|_| !matches!(origin, SessionOrigin::Restored));
        Ok(Self {
            agent,
            changes: subscriptions,
            updates: ready,
            id: session_id,
            config: config.clone(),
            origin,
            prompted: false,
            instructions,
            broken: false,
        })
    }

    pub async fn snapshot(&self) -> SessionSnapshot {
        self.agent
            .connection
            .session(SessionCommand::Snapshot)
            .await
    }

    /// Signals session-level changes and queued idle transcript content.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<()> {
        let mut changes = self.changes.clone();
        changes.borrow_and_update();
        changes
    }

    /// Whether unsolicited transcript updates are buffered.
    pub async fn has_idle_updates(&self) -> bool {
        self.agent.connection.session(SessionCommand::HasIdle).await
    }

    /// Whether stopping the harness now loses nothing: the harness can
    /// reopen the session, and has saved it.
    #[must_use]
    pub const fn is_restorable(&self) -> bool {
        self.agent.capabilities().can_restore() && (self.restored() || self.prompted)
    }

    /// The runner's ACP session ID, to persist so the thread reopens the same
    /// session.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether a restore opened a new session instead, which needs the
    /// thread's history handed to it.
    #[must_use]
    pub const fn fell_back(&self) -> bool {
        matches!(self.origin, SessionOrigin::Fallback)
    }

    const fn restored(&self) -> bool {
        matches!(self.origin, SessionOrigin::Restored)
    }

    /// Tells the harness the session is done here, when it supports closing,
    /// then stops the harness.
    pub async fn close(self) {
        if self.agent.capabilities().close
            && self.is_alive()
            && let Ok(Err(error)) =
                tokio::time::timeout(Duration::from_secs(2), self.agent.close_session(&self.id))
                    .await
        {
            tracing::debug!(error = &error as &dyn std::error::Error, session = %self.id, "closing an ACP session");
        }
        self.agent.close().await;
    }

    /// Invalidates the session and stops the harness immediately.
    pub async fn disconnect(&self) {
        self.agent.close().await;
    }

    /// Waits for the harness transport to close.
    pub async fn closed(&self) {
        self.agent.closed().await;
    }

    /// Whether the session can take another turn.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        !self.broken && !self.agent.is_closed()
    }

    /// Sends `session/cancel` for a harness-native child subagent session on
    /// this active connection.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel_subagent(&self, session_id: &str) -> Result<()> {
        self.agent.cancel_session_id(session_id).await
    }

    /// Returns a cloneable control handle that can inspect the latest snapshot
    /// or send child-session cancellations while a prompt turn is active.
    #[must_use]
    pub fn control(&self) -> SessionControl {
        SessionControl {
            connection: Arc::clone(&self.agent.connection),
            stop: self.agent.stop_token(),
        }
    }

    /// Applies the thread's saved settings after [`Session::open`]: `desired`
    /// values, the configured defaults for a new session (with
    /// `default_model` in place of the configured model), and an exact
    /// `selection`, which fails unless the runner keeps it. Returns the
    /// settings to persist.
    ///
    /// # Errors
    /// Returns selection errors or errors while applying options.
    pub async fn restore(
        &self,
        desired: &Desired,
        selection: Option<&Selection>,
    ) -> Result<Desired> {
        let mut base = if self.restored() {
            Desired::new()
        } else {
            self.config.defaults(&self.options().await)
        };
        base.extend(
            desired
                .iter()
                .map(|(id, value)| (id.clone(), value.clone())),
        );
        let model = selection.and_then(|selection| selection.model.as_deref());
        let thinking = selection.and_then(|selection| selection.thinking.as_deref());
        let mut preferred = base.clone();
        let mut model_id = model_option(&self.options().await).map(|option| option.id.clone());
        if let Some(model) = model {
            let id = self.set_exact(model_option, "Model", model).await?;
            preferred.insert(id.clone(), OptionValue::Select(model.to_owned()));
            model_id = Some(id);
        } else if let Some(id) = &model_id
            && let Some(value) = base.get(id)
        {
            self.set_option(id, value).await?;
        }
        if !self.restored() {
            let mut with_defaults = self.config.defaults(&self.options().await);
            with_defaults.extend(preferred);
            preferred = with_defaults;
        }
        let thinking_id = if thinking.is_some() {
            thinking_option(&self.options().await).map(|option| option.id.clone())
        } else {
            None
        };
        for (id, value) in &preferred {
            if Some(id) != model_id.as_ref() && Some(id) != thinking_id.as_ref() {
                self.set_option(id, value).await?;
            }
        }
        if let Some(thinking) = thinking {
            let id = self
                .set_exact(thinking_option, "Thinking level", thinking)
                .await?;
            preferred.insert(id, OptionValue::Select(thinking.to_owned()));
        }
        if let Some(model) = model {
            let retained = model_option(&self.options().await)
                .is_some_and(|option| option.value == OptionValue::Select(model.to_owned()));
            if !retained {
                return Err(Error::Selection(format!("model {model:?}")));
            }
        }
        Ok(reconcile(&self.options().await, &preferred))
    }

    /// Applies changes in order, looking up each option after all earlier
    /// changes. A model-only change retains the preferred effort.
    ///
    /// # Errors
    /// Returns an error for an invalid option or a failed setting request.
    pub async fn configure(
        &self,
        changes: &[OptionChange],
        mut desired: Desired,
    ) -> Result<Desired> {
        for (index, OptionChange { option, value }) in changes.iter().enumerate() {
            let options = self.options().await;
            let setting = options
                .iter()
                .find(|known| known.id == *option)
                .ok_or_else(|| Error::Unavailable(format!("option {option}")))?;
            if !setting.accepts(value) {
                return Err(Error::InvalidOption(option.clone()));
            }
            desired.insert(option.clone(), value.clone());
            self.set_option(option, value).await?;
            if setting.role() == viz_protocol::OptionRole::Model
                && let Some(thinking) = thinking_option(&self.options().await)
                && !changes[index + 1..]
                    .iter()
                    .any(|change| change.option == thinking.id)
            {
                let preferred = desired
                    .get(&thinking.id)
                    .cloned()
                    .or_else(|| self.config.effort.clone().map(OptionValue::Select));
                if let Some(preferred) = preferred {
                    self.set_option(&thinking.id, &preferred).await?;
                }
            }
        }
        Ok(reconcile(&self.options().await, &desired))
    }

    /// Sets a mode from the latest mode catalog.
    ///
    /// # Errors
    /// Returns an error for an unavailable mode or a failed ACP request.
    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        let offered = self.snapshot().await.modes.as_ref().is_some_and(|modes| {
            modes
                .available_modes
                .iter()
                .any(|offered| offered.id.0.as_ref() == mode)
        });
        if !offered {
            return Err(Error::Unavailable(format!("mode {mode:?}")));
        }
        self.agent.set_mode(&self.id, mode).await?;
        self.report(SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
            mode.to_owned(),
        )))
        .await;
        Ok(())
    }

    /// Sets the title and returns the value to persist, using a local title
    /// when needed.
    ///
    /// # Errors
    /// Returns protocol and transport failures after native title delivery.
    pub async fn set_title(&self, title: &str) -> Result<String> {
        let title = self
            .agent
            .set_title(&self.id, title)
            .await?
            .map_or_else(|| title.to_owned(), |response| response.title);
        self.report(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title(title.clone()),
        ))
        .await;
        Ok(title)
    }

    async fn options(&self) -> Vec<ConfigOption> {
        self.agent.connection.session(SessionCommand::Options).await
    }

    async fn report(&self, update: SessionUpdate) {
        self.agent
            .connection
            .session(|reply| SessionCommand::Report(Box::new(update), reply))
            .await;
    }

    async fn set_option(&self, id: &str, value: &OptionValue) -> Result<()> {
        if id == LEGACY_MODE {
            if let OptionValue::Select(mode) = value {
                let active = self
                    .snapshot()
                    .await
                    .modes
                    .as_ref()
                    .is_some_and(|modes| modes.current_mode_id.0.as_ref() == mode.as_str());
                if !active {
                    self.set_mode(mode).await?;
                }
            }
            return Ok(());
        }
        let unchanged = self
            .options()
            .await
            .iter()
            .find(|option| option.id == id)
            .is_none_or(|option| option.value == *value || !option.accepts(value));
        if unchanged {
            return Ok(());
        }
        let response = self.agent.set_option(&self.id, id, value).await?;
        self.report(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
            response.config_options,
        )))
        .await;
        Ok(())
    }

    /// Sets the option `find` locates to exactly `value`, returning its id.
    async fn set_exact(&self, find: OptionFinder, label: &str, value: &str) -> Result<String> {
        let wanted = OptionValue::Select(value.to_owned());
        let id = find(&self.options().await)
            .filter(|option| option.accepts(&wanted))
            .map(|option| option.id.clone())
            .ok_or_else(|| Error::Unavailable(format!("{label} {value:?}")))?;
        self.set_option(&id, &wanted).await?;
        let options = self.options().await;
        match find(&options) {
            Some(applied) if applied.value == wanted => Ok(applied.id.clone()),
            _ => Err(Error::Selection(format!(
                "{} {value:?}",
                label.to_lowercase()
            ))),
        }
    }

    /// Runs one prompt turn. `updates` receives the entries committed during
    /// the turn, in order, with the live tail that follows them and a snapshot
    /// when session state changed since its previous call; calls are serial,
    /// batched about every 75 ms. The final entries are returned in
    /// [`Finished::output`] instead, so the caller can commit them with the
    /// settlement. ACP prompts have no idempotency key, so a turn is never
    /// retried.
    ///
    /// # Errors
    ///
    /// When the turn could not begin. A turn that began returns failures in
    /// [`Finished::outcome`] with its final entries, so they can be settled;
    /// the session is then no longer alive.
    pub async fn prompt<F, Fut, E>(&mut self, input: Prompt<'_>, mut updates: F) -> Result<Finished>
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        if !self.is_alive() {
            return Err(Error::Closed(
                "the session cannot take another turn".to_owned(),
            ));
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut blocks = build_prompt(
            input.prompt,
            input.cwd,
            input.attachments,
            self.agent.capabilities(),
        )
        .await?;
        let mut preamble = String::new();
        for text in [self.instructions.as_deref(), input.handoff]
            .into_iter()
            .flatten()
        {
            preamble.push_str(text.trim_end());
            preamble.push_str("\n\n");
        }
        if !preamble.is_empty() {
            match blocks.first_mut() {
                Some(ContentBlock::Text(text)) => text.text.insert_str(0, &preamble),
                _ => blocks.insert(0, ContentBlock::from(preamble)),
            }
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.broken = true;
        self.instructions = None;
        let (finished, settled) = self.prompt_turn(input, blocks, &mut updates).await;
        self.broken = !settled || self.agent.is_closed();
        Ok(finished)
    }

    /// Follows output the harness sends with no prompt running, as one turn:
    /// the same fold, batching, and terminal output as [`Self::prompt`],
    /// ending once the harness goes quiet. The final entries are returned
    /// for the caller to commit with the settlement. Works on a session whose
    /// transport has closed, to save what it buffered.
    pub async fn follow<F, Fut, E>(&self, input: Follow, mut updates: F) -> Finished
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        let BeginTurn {
            updates: pending,
            usage,
        } = self
            .agent
            .connection
            .session(|reply| SessionCommand::Begin(QueueKind::Idle, reply))
            .await;
        let turn = Turn::idle(Instant::now(), !pending.is_empty());
        let mut transcript = Transcript::new(input.turn).with_usage(usage);
        let ran = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Idle,
                pending,
                None::<Pin<&mut Ready<Result<PromptResponse>>>>,
                (&input.cancel, &input.steer),
                &mut updates,
            )
            .await;
        let stop_reason = match ran.ended {
            Ended::Idle(IdleEnd::Quiet) => Ok(StopReason::EndTurn),
            Ended::Idle(IdleEnd::Cancelled) => Ok(StopReason::Cancelled),
            Ended::Idle(IdleEnd::ToolDeadline) => {
                Err(Error::Timeout("autonomous turn tools".to_owned()))
            }
            Ended::Idle(IdleEnd::TransportLost) => Err(Error::Closed(
                "the harness closed during an autonomous turn".to_owned(),
            )),
            Ended::Failed(error) => Err(error),
            // An idle turn has no prompt, so the harness cannot answer one.
            Ended::Answer(_) => Err(Error::Closed(
                "the harness answered an idle turn".to_owned(),
            )),
        };
        if !matches!(stop_reason, Ok(StopReason::EndTurn)) {
            self.disconnect().await;
        }
        let outcome = stop_reason.map(|stop_reason| Outcome {
            answer: transcript.answer().to_owned(),
            stop_reason,
            usage: None,
        });
        Finished {
            outcome,
            output: FinalOutput {
                session: self.id.clone(),
                entries: ran.entries,
                snapshot: ran.snapshot,
            },
        }
    }

    /// Starts a prompted turn: drains pending output into a transcript and
    /// sends the request that resolves when the harness answers.
    async fn start_prompt(&self, turn: String, blocks: Vec<ContentBlock>) -> StartedPrompt {
        let BeginTurn {
            updates: pending,
            usage,
        } = self
            .agent
            .connection
            .session(|reply| SessionCommand::Begin(QueueKind::Prompt, reply))
            .await;
        let transcript = Transcript::new(turn).with_usage(usage);
        let (accepted, queued) = oneshot::channel();
        let response = Box::pin(
            self.agent
                .prompt_request(PromptRequest::new(self.id.clone(), blocks), accepted),
        );
        StartedPrompt {
            transcript,
            queued,
            response,
            pending,
        }
    }

    async fn prompt_turn<F, Fut, E>(
        &mut self,
        input: Prompt<'_>,
        blocks: Vec<ContentBlock>,
        updates: &mut F,
    ) -> (Finished, bool)
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        let mut guard = ActivePrompt {
            agent: &self.agent,
            id: &self.id,
            settled: false,
        };
        let mut started = self.start_prompt(input.turn, blocks).await;
        let (turn, pending) = started.begin(Instant::now());
        let StartedPrompt {
            mut transcript,
            queued,
            mut response,
            ..
        } = started;
        let ran = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Prompt,
                pending,
                Some(response.as_mut()),
                (&input.cancel, &input.steer),
                updates,
            )
            .await;
        let Ran {
            ended,
            cancelling,
            saw_update,
            entries,
            snapshot,
        } = ran;
        let (result, settled) = match ended {
            Ended::Answer(result) => {
                guard.settled = true;
                (result, true)
            }
            Ended::Failed(error) => (Err(error), false),
            // A prompt turn always ends with its answer.
            Ended::Idle(_) => (
                Err(Error::Closed(
                    "the prompt turn ended without an answer".to_owned(),
                )),
                false,
            ),
        };
        drop(guard);
        self.prompted |= saw_update || result.is_ok();
        self.finish_prompt(PromptFinish {
            result,
            settled,
            cancelling,
            entries,
            snapshot,
            transcript: &transcript,
            queued,
        })
        .await
    }

    async fn finish_prompt(&self, finish: PromptFinish<'_>) -> (Finished, bool) {
        let PromptFinish {
            result,
            settled,
            cancelling,
            entries,
            snapshot,
            transcript,
            mut queued,
        } = finish;
        let usage = self
            .agent
            .connection
            .session(SessionCommand::EndPrompt)
            .await;
        let answer = transcript.answer().to_owned();
        let prose = transcript.last_prose().to_owned();
        let output = FinalOutput {
            session: self.id.clone(),
            entries,
            snapshot,
        };
        match result {
            Ok(response) => (
                Finished {
                    outcome: Ok(Outcome {
                        answer,
                        stop_reason: response.stop_reason,
                        usage: turn_usage(usage, response.usage),
                    }),
                    output,
                },
                settled,
            ),
            Err(Error::CancelTimeout | Error::Closed(_)) if cancelling => (
                Finished {
                    outcome: Ok(Outcome {
                        answer,
                        stop_reason: StopReason::Cancelled,
                        usage: turn_usage(usage, None),
                    }),
                    output,
                },
                settled,
            ),
            Err(error) => (
                Finished {
                    outcome: Err(prompt_error(error, &prose, &mut queued)),
                    output,
                },
                settled,
            ),
        }
    }

    /// The one turn loop. Folds `source`'s updates into `transcript` and
    /// publishes them in batches, with terminal output filled in, until the
    /// prompt's `response` arrives or, for an idle turn (no `response`), the
    /// [`Turn`] decides it is over. Then it publishes what is left.
    #[expect(
        clippy::too_many_arguments,
        reason = "the loop's inputs differ only in where prompt and idle turns get them"
    )]
    async fn run_turn<F, Fut, E, R>(
        &self,
        mut turn: Turn,
        transcript: &mut Transcript,
        source: QueueKind,
        mut pending: Vec<ObservedUpdate>,
        mut response: Option<Pin<&mut R>>,
        (cancel, steer): (&CancellationToken, &CancellationToken),
        updates: &mut F,
    ) -> Ran
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
        R: Future<Output = Result<PromptResponse>> + ?Sized,
    {
        let mut ready = self.updates.clone();
        let mut changes = self.watch();
        // Calls an earlier turn opened that this turn reported on and that are
        // still open.
        let mut reopened = HashSet::new();
        let mut saw_update = false;
        let ended = loop {
            let signal = tokio::select! {
                biased;
                result = answer(&mut response) => break Ended::Answer(result),
                () = cancel.cancelled(), if !turn.cancelling() => Signal::Cancel,
                () = wait_until(turn.cancel_deadline()) => Signal::CancelExpired,
                () = wait_until(turn.cancel_retry_deadline()) => Signal::CancelRetry,
                () = steer.cancelled(), if turn.accepts_steer() => Signal::Steer,
                () = wait_until(turn.batch_deadline()) => Signal::BatchReady,
                () = wait_until(turn.idle_deadline()) => Signal::IdleExpired,
                Ok(()) = ready.changed() => match self.update_signal(source, &mut pending).await {
                    Some(signal) => {
                        saw_update = true;
                        signal
                    }
                    None => continue,
                },
                Ok(()) = changes.changed() => Signal::Update,
                _ = self.agent.closed(), if matches!(source, QueueKind::Idle) => Signal::Closed,
            };
            let (action, published) = match turn.advance(signal, Instant::now()) {
                Action::Publish => {
                    let publish = TurnPublish {
                        transcript,
                        pending: &mut pending,
                        reopened: &mut reopened,
                        source,
                        idle: matches!(source, QueueKind::Idle),
                        cancel,
                    };
                    match self.publish(publish, &mut turn, updates).await {
                        Ok(result) => result,
                        Err(error) => break Ended::Failed(error),
                    }
                }
                action @ (Action::Wait | Action::Cancel | Action::Timeout | Action::End(_)) => {
                    (action, false)
                }
            };
            saw_update |= published;
            if let Some(end) = self.apply_action(action).await {
                break end;
            }
        };
        let (published, entries, snapshot) = self
            .finish_turn(transcript, source, pending, reopened)
            .await;
        Ran {
            ended,
            cancelling: turn.cancelling(),
            saw_update: saw_update || published,
            entries,
            snapshot,
        }
    }

    /// Carries out a turn action, returning the end it decides.
    async fn apply_action(&self, action: Action) -> Option<Ended> {
        match action {
            Action::Wait | Action::Publish => None,
            Action::Cancel => {
                self.cancel_prompt().await;
                None
            }
            Action::Timeout => Some(Ended::Failed(Error::CancelTimeout)),
            Action::End(end) => Some(Ended::Idle(end)),
        }
    }

    /// Drains updates queued since the last wake and how urgently they should
    /// be published.
    async fn update_signal(
        &self,
        source: QueueKind,
        pending: &mut Vec<ObservedUpdate>,
    ) -> Option<Signal> {
        let updates = self.drain(source).await;
        if updates.is_empty() {
            return None;
        }
        pending.extend(updates);
        Some(if pending.len() >= UPDATE_CAPACITY {
            Signal::BatchReady
        } else {
            Signal::Update
        })
    }

    /// Publishes the output left after the loop, returning whether any arrived
    /// with it.
    async fn finish_turn(
        &self,
        transcript: &mut Transcript,
        source: QueueKind,
        mut pending: Vec<ObservedUpdate>,
        reopened: HashSet<String>,
    ) -> (bool, Vec<Output>, Option<SessionSnapshot>) {
        let before = pending.len();
        pending.extend(self.drain(source).await);
        let saw_update = pending.len() > before;
        let mut entries = transcript.apply(pending);
        entries.extend(transcript.finish());
        let batch = self.prepare(entries, None, reopened).await;
        (saw_update, batch.entries, batch.snapshot)
    }

    /// Publishes the batch a turn has ready, keeping cancellation ordered
    /// ahead of the output it races with.
    async fn publish<F, Fut, E>(
        &self,
        publish: TurnPublish<'_>,
        turn: &mut Turn,
        updates: &mut F,
    ) -> Result<(Action, bool)>
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        let TurnPublish {
            transcript,
            pending,
            reopened,
            source,
            idle,
            cancel,
        } = publish;
        let before = pending.len();
        pending.extend(self.drain(source).await);
        let saw_update = pending.len() > before;
        let had_pending = !pending.is_empty();
        let entries = if had_pending {
            transcript.apply(mem::take(pending))
        } else {
            Vec::new()
        };
        let batch = self
            .prepare(entries, Some(transcript.live()), mem::take(reopened))
            .await;
        *reopened = batch.reopened;
        if had_pending || batch.snapshot.is_some() {
            let publishing = updates(batch.entries, batch.live, batch.snapshot);
            self.publish_during_turn(publishing, cancel, turn, idle)
                .await?;
        }
        let action = turn.after_publish(
            transcript.has_open_tools() || !reopened.is_empty(),
            Instant::now(),
        );
        Ok((action, saw_update))
    }

    async fn drain(&self, kind: QueueKind) -> Vec<ObservedUpdate> {
        self.agent
            .connection
            .session(|reply| SessionCommand::Drain(kind, reply))
            .await
    }

    async fn prepare(
        &self,
        entries: Vec<Output>,
        live: Option<LiveTurn>,
        reopened: HashSet<String>,
    ) -> Batch {
        let batch = Batch {
            entries,
            live,
            reopened,
            snapshot: None,
        };
        self.agent
            .connection
            .session(|reply| SessionCommand::Prepare(Box::new(batch), reply))
            .await
    }

    /// Keeps the publication ordered while delivering a prompt's cancellation
    /// to the harness. An idle turn has no prompt to cancel; its loop ends on
    /// the cancellation instead.
    async fn publish_during_turn<E>(
        &self,
        publishing: impl Future<Output = std::result::Result<(), E>>,
        cancel: &CancellationToken,
        turn: &mut Turn,
        idle: bool,
    ) -> Result<()>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        tokio::pin!(publishing);
        let result = tokio::select! {
            biased;
            () = cancel.cancelled(), if !idle && !turn.cancelling() => {
                turn.advance(Signal::Cancel, Instant::now());
                self.cancel_prompt().await;
                publishing.await
            }
            result = &mut publishing => result,
        };
        result.map_err(|error| Error::Publish(Box::new(error)))
    }

    /// Sends `session/cancel`, logging a closed transport: the turn's own
    /// select stops on the closed session too.
    async fn cancel_prompt(&self) {
        if let Err(error) = self.agent.cancel(&self.id).await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                session = %self.id,
                "sending ACP cancel"
            );
        }
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

/// Cloneable control handle to an active ACP session's connection actor.
///
/// Allows reading the latest session snapshot and cancelling harness-native
/// child subagent sessions concurrently while a parent turn is in flight.
#[derive(Clone)]
pub struct SessionControl {
    connection: Arc<Connection>,
    stop: CancellationToken,
}

impl SessionControl {
    /// Whether the underlying harness transport has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.stop.is_cancelled() || self.connection.closed().is_closed()
    }

    /// Reads the latest session snapshot, returning `None` if the connection
    /// actor has already stopped.
    pub async fn try_snapshot(&self) -> Option<SessionSnapshot> {
        self.connection.try_session(SessionCommand::Snapshot).await
    }

    /// Sends `session/cancel` for a harness-native child subagent session.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel_subagent(&self, session_id: &str) -> Result<()> {
        self.connection.cancel(session_id).await
    }
}

impl fmt::Debug for SessionControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionControl")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

fn send_reply<T>(reply: oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        tracing::trace!("session caller dropped its reply");
    }
}

/// Classifies a prompt failure with whether more input was already queued.
fn prompt_error(error: Error, prose: &str, queued: &mut oneshot::Receiver<()>) -> Error {
    let progress = if queued.try_recv().is_ok() {
        PromptProgress::Queued
    } else {
        PromptProgress::Unqueued
    };
    error.classify(prose, progress)
}

/// The session state viz persists and shows, as last reported by the runner.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent ACP session capabilities reported on the snapshot"
)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub options: Vec<ConfigOption>,
    /// Legacy modes reported separately from config options.
    pub modes: Option<SessionModeState>,
    pub commands: Vec<SlashCommand>,
    /// Whether the runner takes image prompts.
    pub images: bool,
    /// Whether the runner takes audio prompts.
    pub audio: bool,
    /// Whether the runner advertises native `session/fork`.
    pub can_fork: bool,
    /// Harness identity reported during initialization.
    pub agent_info: Option<AgentInfo>,
    pub usage: Option<UsageUpdate>,
    /// The runner's own title for the session, unnormalized.
    pub title: Option<String>,
    /// Harness-native subagent sessions reported on this session, in first-seen
    /// order.
    pub subagents: Vec<SubagentInfo>,
    /// The values the runner first reported in this process, the catalog's
    /// baseline for unseen options.
    pub opened: Desired,
}

/// Maximum number of updates queued for a turn or idle session.
const UPDATE_CAPACITY: usize = 256;
/// Adjacent text chunks coalesce up to one transcript segment before taking a
/// second queue slot.
const COALESCE_TEXT_BYTES: usize = 4096;
const OPENING_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Queue(VecDeque<ObservedUpdate>);

impl Queue {
    fn push(&mut self, mut update: ObservedUpdate) {
        if let Some(last) = self.0.back_mut()
            && try_coalesce(last, &mut update)
        {
            return;
        }
        if self.full() {
            self.0.pop_front();
        }
        self.0.push_back(update);
    }

    fn full(&self) -> bool {
        self.0.len() == UPDATE_CAPACITY
    }

    fn drain(&mut self) -> Vec<ObservedUpdate> {
        self.0.drain(..).collect()
    }
}

fn try_coalesce(last: &mut ObservedUpdate, next: &mut ObservedUpdate) -> bool {
    let (previous, incoming) = match (&mut last.update, &mut next.update) {
        (
            SessionUpdate::AgentMessageChunk(previous),
            SessionUpdate::AgentMessageChunk(incoming),
        )
        | (
            SessionUpdate::AgentThoughtChunk(previous),
            SessionUpdate::AgentThoughtChunk(incoming),
        ) => (&mut previous.content, &incoming.content),
        (
            SessionUpdate::CompactionSummaryChunk(previous),
            SessionUpdate::CompactionSummaryChunk(incoming),
        ) if previous.compaction_id == incoming.compaction_id => {
            (&mut previous.content, &incoming.content)
        }
        (
            SessionUpdate::SessionMessageChunk(previous),
            SessionUpdate::SessionMessageChunk(incoming),
        ) if previous.message_id == incoming.message_id => {
            (&mut previous.content, &incoming.content)
        }
        (SessionUpdate::UsageUpdate(previous), SessionUpdate::UsageUpdate(incoming)) => {
            mem::swap(previous, incoming);
            last.observed_at = next.observed_at;
            return true;
        }
        _ => return false,
    };
    if let (ContentBlock::Text(previous), ContentBlock::Text(incoming)) = (previous, incoming)
        && previous.text.len().saturating_add(incoming.text.len()) <= COALESCE_TEXT_BYTES
    {
        previous.text.push_str(&incoming.text);
        last.observed_at = next.observed_at;
        return true;
    }
    false
}

/// How an ACP session notification routes into turn transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnDelivery {
    /// Session metadata only; never enters a turn or idle queue.
    None,
    /// Telemetry (`UsageUpdate`) needed by an active turn's compaction math;
    /// never queued while idle so trailing usage updates cannot open an
    /// unprompted continuation run.
    ActiveTurnOnly,
    /// Agent transcript output routed to the active turn or buffered as idle
    /// autonomous continuation activity.
    ActiveOrIdle,
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
const fn classify(update: &SessionUpdate) -> (bool, TurnDelivery) {
    match update {
        SessionUpdate::AgentMessageChunk(_)
        | SessionUpdate::AgentThoughtChunk(_)
        | SessionUpdate::ToolCall(_)
        | SessionUpdate::ToolCallUpdate(_)
        | SessionUpdate::Plan(_)
        | SessionUpdate::PlanUpdate(_)
        | SessionUpdate::PlanRemoved(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_)
        | SessionUpdate::SessionMessage(_)
        | SessionUpdate::SessionMessageChunk(_) => (false, TurnDelivery::ActiveOrIdle),
        SessionUpdate::UsageUpdate(_) => (true, TurnDelivery::ActiveTurnOnly),
        SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::CurrentModeUpdate(_)
        | SessionUpdate::SubagentUpdate(_) => (true, TurnDelivery::None),
        // ACP may add notification kinds that are not turn output.
        _ => (false, TurnDelivery::None),
    }
}

/// Whether a replayed update represents agent turn output rather than session
/// metadata or user input.
pub const fn is_replay_agent_update(update: &SessionUpdate) -> bool {
    matches!(classify(update).1, TurnDelivery::ActiveOrIdle)
}

/// Session state the reader task updates as notifications arrive.
#[derive(Default)]
pub struct State {
    /// Updates for other sessions of the process are ignored once the session
    /// is known.
    session_id: Option<String>,
    opening: HashMap<String, Vec<SessionUpdate>>,
    opening_bytes: usize,
    options: Vec<ConfigOption>,
    opened: Option<Desired>,
    modes: Option<SessionModeState>,
    mode_update: Option<SessionModeId>,
    commands: Vec<SlashCommand>,
    usage: Option<UsageUpdate>,
    turn_usage: Option<UsageUpdate>,
    title: Option<String>,
    subagents: Vec<SubagentInfo>,
    /// Session-level state changed since the running turn last published.
    dirty: bool,
    prompting: bool,
    prompt: Queue,
    idle: Queue,
    /// Tool calls whose last report left them pending or in progress. A turn
    /// can report on a call an earlier turn opened.
    open_tools: HashSet<String>,
}

/// Pending output and current context usage when a turn starts.
pub struct BeginTurn {
    pub updates: Vec<ObservedUpdate>,
    pub usage: Option<u64>,
}

/// Capability and identity metadata captured at session bind time.
#[derive(Default, Clone)]
pub struct BoundMeta {
    pub attachments: viz_protocol::AttachmentCapabilities,
    pub can_fork: bool,
    pub agent_info: Option<AgentInfo>,
}

impl BoundMeta {
    fn from_client(agent: &Client) -> Self {
        Self {
            attachments: viz_protocol::AttachmentCapabilities {
                images: agent.capabilities().image,
                audio: agent.capabilities().audio,
            },
            can_fork: agent.capabilities().fork,
            agent_info: agent.agent_info().cloned(),
        }
    }
}

pub enum SessionCommand {
    Bind(Box<OpenedSession>, Box<BoundMeta>, oneshot::Sender<()>),
    Snapshot(oneshot::Sender<SessionSnapshot>),
    Options(oneshot::Sender<Vec<ConfigOption>>),
    HasIdle(oneshot::Sender<bool>),
    Begin(QueueKind, oneshot::Sender<BeginTurn>),
    Drain(QueueKind, oneshot::Sender<Vec<ObservedUpdate>>),
    EndPrompt(oneshot::Sender<Option<UsageUpdate>>),
    Report(Box<SessionUpdate>, oneshot::Sender<()>),
    Prepare(Box<Batch>, oneshot::Sender<Batch>),
}

#[derive(Clone, Copy)]
pub enum QueueKind {
    Idle,
    Prompt,
}

pub struct SessionSink {
    state: State,
    meta: BoundMeta,
    changes: watch::Sender<()>,
    updates: watch::Sender<()>,
    notices: Option<mpsc::Sender<SessionNotice>>,
}

impl SessionSink {
    pub fn new(
        changes: watch::Sender<()>,
        updates: watch::Sender<()>,
        notices: Option<mpsc::Sender<SessionNotice>>,
    ) -> Self {
        Self {
            state: State::default(),
            meta: BoundMeta::default(),
            changes,
            updates,
            notices,
        }
    }

    pub fn command(&mut self, command: SessionCommand, host: &Host) {
        let state = &mut self.state;
        match command {
            SessionCommand::Bind(opened, meta, reply) => {
                state.bind(*opened);
                self.meta = *meta;
                send_reply(reply, ());
            }
            SessionCommand::Snapshot(reply) => {
                send_reply(reply, state.snapshot(&self.meta));
            }
            SessionCommand::Options(reply) => {
                send_reply(reply, state.options());
            }
            SessionCommand::HasIdle(reply) => {
                send_reply(reply, !state.idle.0.is_empty());
            }
            SessionCommand::Begin(kind, reply) => {
                send_reply(reply, state.begin(kind));
            }
            SessionCommand::Drain(kind, reply) => {
                send_reply(
                    reply,
                    match kind {
                        QueueKind::Idle => state.idle.drain(),
                        QueueKind::Prompt => state.prompt.drain(),
                    },
                );
            }
            SessionCommand::EndPrompt(reply) => {
                state.prompting = false;
                send_reply(reply, state.turn_usage.take());
            }
            SessionCommand::Report(report, reply) => {
                state.apply_report(*report);
                state.dirty = true;
                self.changes.send_replace(());
                send_reply(reply, ());
            }
            SessionCommand::Prepare(batch, reply) => {
                let mut batch = *batch;
                state.prepare(&mut batch, host);
                batch.snapshot = mem::take(&mut state.dirty).then(|| state.snapshot(&self.meta));
                send_reply(reply, batch);
            }
        }
    }

    pub const fn prompt_boundary(&mut self) {
        self.state.prompting = false;
    }

    pub fn can_read(&self) -> bool {
        !self.state.prompting || !self.state.prompt.full()
    }

    pub fn deliver(
        &mut self,
        notification: SessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        let state = &mut self.state;
        let (report, delivery) = classify(&notification.update);
        match &state.session_id {
            Some(id) if id.as_str() != notification.session_id.0.as_ref() => return true,
            None => {
                if report {
                    state.opening_bytes += frame_bytes;
                    if state.opening_bytes > OPENING_BYTES {
                        return false;
                    }
                    state
                        .opening
                        .entry(notification.session_id.0.to_string())
                        .or_default()
                        .push(notification.update);
                }
                return true;
            }
            Some(_) => {}
        }
        if let SessionUpdate::Notice(notice) = notification.update {
            if let Some(notices) = &self.notices
                && notices.try_send(map_notice(notice)).is_err()
            {
                tracing::debug!("dropping live ACP notice; receiver full or closed");
            }
            return true;
        }
        if report {
            state.dirty |= state.apply_report(notification.update.clone());
        }
        let mut signal = state.dirty && report;
        let queue = match (delivery, state.prompting) {
            (TurnDelivery::ActiveOrIdle | TurnDelivery::ActiveTurnOnly, true) => {
                Some(&mut state.prompt)
            }
            (TurnDelivery::ActiveOrIdle, false) => {
                signal = true;
                Some(&mut state.idle)
            }
            _ => None,
        };
        if let Some(queue) = queue {
            let was_empty = queue.0.is_empty();
            queue.push(ObservedUpdate {
                update: notification.update,
                observed_at,
            });
            if was_empty {
                self.updates.send_replace(());
            }
        }
        if signal {
            self.changes.send_replace(());
        }
        true
    }
}

impl State {
    /// Starts filling a turn from updates buffered while no turn ran. The
    /// caller owns the returned batch and must apply all of it to that turn.
    fn begin(&mut self, kind: QueueKind) -> BeginTurn {
        if matches!(kind, QueueKind::Prompt) {
            self.prompting = true;
            self.turn_usage = None;
        }
        BeginTurn {
            updates: self.idle.drain(),
            usage: self.usage.as_ref().map(|usage| usage.used),
        }
    }

    pub(super) fn prepare(&mut self, batch: &mut Batch, host: &Host) {
        self.track_tools(&batch.entries, &mut batch.reopened);
        let session = crate::schema::SessionId::new(self.session_id().to_owned());
        for entry in &mut batch.entries {
            if let Output::Entry(entry) = entry
                && let Body::Tool(tool) = &mut entry.body
            {
                host.fill_tool_terminals(&session, tool);
            }
        }
        if let Some(live) = &mut batch.live {
            for entry in &mut live.entries {
                if let Body::Tool(tool) = &mut entry.body {
                    host.fill_tool_terminals(&session, tool);
                }
            }
        }
    }

    /// Records which calls are open in the session, which outlives turns, and
    /// keeps `reopened` to the calls from earlier turns that this turn reported
    /// on and that are still open. A report without a status leaves a call as
    /// it was.
    fn track_tools(&mut self, entries: &[Output], reopened: &mut HashSet<String>) {
        for output in entries {
            match output {
                Output::Entry(entry) => {
                    if let Body::Tool(tool) = &entry.body {
                        self.set_tool_open(&tool.id, !tool.status.is_settled());
                    }
                }
                Output::ToolPatch(patch) => {
                    if let Some(status) = patch.status() {
                        self.set_tool_open(&patch.id, !status.is_settled());
                    }
                    if self.is_tool_open(&patch.id) {
                        reopened.insert(patch.id.clone());
                    } else {
                        reopened.remove(&patch.id);
                    }
                }
            }
        }
    }

    pub(super) fn set_tool_open(&mut self, id: &str, open: bool) {
        if open {
            self.open_tools.insert(id.to_owned());
        } else {
            self.open_tools.remove(id);
        }
    }

    pub(super) fn is_tool_open(&self, id: &str) -> bool {
        self.open_tools.contains(id)
    }

    pub(super) fn session_id(&self) -> &str {
        self.session_id.as_deref().expect("bound ACP session")
    }

    fn bind(&mut self, opened: OpenedSession) {
        let session_id = opened.id.0.to_string();
        if let Some(updates) = mem::take(&mut self.opening).remove(&session_id) {
            for update in updates {
                self.apply_report(update);
            }
        }
        self.session_id = Some(session_id);
        if let Some(mut modes) = opened.modes {
            if let Some(current_id) = self.mode_update.take() {
                modes.current_mode_id = current_id;
            }
            self.modes = Some(modes);
        }
        if let Some(options) = opened.options {
            self.set_options(options);
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        with_legacy_modes(self.options.clone(), self.modes.as_ref())
    }

    fn snapshot(&self, meta: &BoundMeta) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id().to_owned(),
            options: self.options(),
            commands: self.commands.clone(),
            modes: self.modes.clone(),
            images: meta.attachments.images,
            audio: meta.attachments.audio,
            can_fork: meta.can_fork,
            agent_info: meta.agent_info.clone(),
            usage: self.usage.clone(),
            title: self.title.clone(),
            subagents: self.subagents.clone(),
            opened: self.opened.clone().unwrap_or_default(),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    fn apply_report(&mut self, update: SessionUpdate) -> bool {
        match update {
            SessionUpdate::ConfigOptionUpdate(update) => self.set_options(update.config_options),
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.commands = update.available_commands.into_iter().map(command).collect();
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                let before = self.title.clone();
                patch(&mut self.title, update.title);
                return self.title != before;
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                if let Some(modes) = &mut self.modes {
                    modes.current_mode_id = update.current_mode_id;
                } else {
                    self.mode_update = Some(update.current_mode_id);
                }
            }
            SessionUpdate::UsageUpdate(update) => {
                if self.prompting {
                    self.turn_usage = Some(update.clone());
                }
                self.usage = Some(update);
            }
            SessionUpdate::SubagentUpdate(update) => {
                return self.apply_subagent_update(update);
            }
            // ACP may add notifications with no session-level state.
            _ => return false,
        }
        true
    }

    fn apply_subagent_update(&mut self, update: SubagentUpdate) -> bool {
        let session_id = update.session_id.0.to_string();
        let (index, inserted) = if let Some(index) = self
            .subagents
            .iter()
            .position(|existing| existing.session_id == session_id)
        {
            (index, false)
        } else {
            self.subagents.push(SubagentInfo {
                session_id,
                title: None,
                description: None,
                state: None,
                can_cancel: false,
                cwd: None,
            });
            (self.subagents.len() - 1, true)
        };
        let entry = &mut self.subagents[index];
        let before = (!inserted).then(|| entry.clone());
        patch(&mut entry.title, update.title);
        patch(&mut entry.description, update.description);
        match update.capabilities {
            MaybeUndefined::Value(capabilities) => entry.can_cancel = capabilities.cancel.is_some(),
            MaybeUndefined::Null => entry.can_cancel = false,
            MaybeUndefined::Undefined => {}
        }
        match update.state {
            MaybeUndefined::Value(state) => entry.state = Some(map_subagent_state(state)),
            MaybeUndefined::Null => entry.state = None,
            MaybeUndefined::Undefined => {}
        }
        match update.cwd {
            MaybeUndefined::Value(cwd) => entry.cwd = Some(cwd.to_string_lossy().into_owned()),
            MaybeUndefined::Null => entry.cwd = None,
            MaybeUndefined::Undefined => {}
        }
        before.is_none_or(|previous| previous != *entry)
    }

    fn set_options(&mut self, options: Vec<SessionConfigOption>) {
        let options = normalize(options);
        self.opened.get_or_insert_with(|| {
            options
                .iter()
                .map(|option| (option.id.clone(), option.value.clone()))
                .collect()
        });
        self.options = options;
    }
}

fn map_subagent_state(state: StateUpdate) -> SubagentState {
    match state {
        StateUpdate::Running(_) => SubagentState::Running,
        StateUpdate::Idle(idle) => SubagentState::Idle {
            stop_reason: idle.stop_reason.map(map_idle_stop_reason),
        },
        StateUpdate::RequiresAction(_) => SubagentState::RequiresAction,
        StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => SubagentState::Unknown,
    }
}

fn map_idle_stop_reason(reason: IdleStopReason) -> viz_protocol::StopReason {
    match reason {
        IdleStopReason::EndTurn => viz_protocol::StopReason::EndTurn,
        IdleStopReason::MaxTokens => viz_protocol::StopReason::MaxTokens,
        IdleStopReason::MaxTurnRequests => viz_protocol::StopReason::MaxTurnRequests,
        IdleStopReason::Refusal => viz_protocol::StopReason::Refusal,
        IdleStopReason::Cancelled => viz_protocol::StopReason::Cancelled,
        IdleStopReason::Error(_) => viz_protocol::StopReason::Error,
        IdleStopReason::Other(other) => viz_protocol::StopReason::Other(other.stop_reason),
        _ => viz_protocol::StopReason::Other("unknown".to_owned()),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP NoticeSeverity is non-exhaustive; unknown or custom severities map to Info"
)]
fn map_notice(notice: crate::schema::Notice) -> SessionNotice {
    let severity = match notice.severity {
        crate::schema::NoticeSeverity::Warning => NoticeSeverity::Warning,
        crate::schema::NoticeSeverity::Error => NoticeSeverity::Error,
        // `Info` and future/custom ACP severities map to `Info`.
        _ => NoticeSeverity::Info,
    };
    SessionNotice {
        severity,
        title: notice.title,
        description: notice.description,
    }
}

fn patch<T>(value: &mut Option<T>, update: MaybeUndefined<T>) {
    match update {
        MaybeUndefined::Value(new) => *value = Some(new),
        MaybeUndefined::Null => *value = None,
        MaybeUndefined::Undefined => {}
    }
}

fn command(command: AvailableCommand) -> SlashCommand {
    let hint = match command.input {
        Some(AvailableCommandInput::Unstructured(input)) => Some(input.hint),
        _ => None,
    };
    let source = if command.name.starts_with("mcp:") {
        CommandSource::Mcp
    } else {
        CommandSource::Command
    };
    SlashCommand {
        name: command.name,
        description: command.description,
        hint,
        source,
    }
}

pub struct Batch {
    entries: Vec<Output>,
    live: Option<LiveTurn>,
    reopened: HashSet<String>,
    pub(super) snapshot: Option<SessionSnapshot>,
}

struct ActivePrompt<'a> {
    agent: &'a Client,
    id: &'a str,
    settled: bool,
}

/// The inputs for finishing a prompted turn.
struct PromptFinish<'a> {
    result: Result<PromptResponse>,
    settled: bool,
    cancelling: bool,
    entries: Vec<Output>,
    snapshot: Option<SessionSnapshot>,
    transcript: &'a Transcript,
    queued: oneshot::Receiver<()>,
}

/// The request a prompted turn resolves with.
type PromptResponseFuture = Pin<Box<dyn Future<Output = Result<PromptResponse>> + Send>>;

/// A prompted turn's transcript and the request that resolves with its answer.
struct StartedPrompt {
    transcript: Transcript,
    queued: oneshot::Receiver<()>,
    response: PromptResponseFuture,
    /// Idle output drained when the turn started; it belongs to this turn.
    pending: Vec<ObservedUpdate>,
}

impl StartedPrompt {
    /// Takes the turn's starting state together, so buffered updates cannot be
    /// left behind while the turn is built.
    fn begin(&mut self, now: Instant) -> (Turn, Vec<ObservedUpdate>) {
        let pending = mem::take(&mut self.pending);
        (Turn::prompt(now, !pending.is_empty()), pending)
    }
}

/// One batch's state inside the turn loop.
struct TurnPublish<'a> {
    transcript: &'a mut Transcript,
    pending: &'a mut Vec<ObservedUpdate>,
    reopened: &'a mut HashSet<String>,
    source: QueueKind,
    idle: bool,
    cancel: &'a CancellationToken,
}

impl Drop for ActivePrompt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.agent.try_cancel(self.id);
        }
    }
}

/// The prompt's answer, or never for an idle turn.
async fn answer<R: Future + Unpin>(response: &mut Option<R>) -> R::Output {
    match response {
        Some(response) => response.await,
        None => std::future::pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Converts an ACP stop reason into the protocol's typed
/// [`viz_protocol::StopReason`].
#[must_use]
pub fn stop_reason_name(reason: StopReason) -> viz_protocol::StopReason {
    let raw = serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{reason:?}"));
    viz_protocol::StopReason::from_wire(&raw)
}

fn turn_usage(
    update: Option<UsageUpdate>,
    tokens: Option<crate::schema::Usage>,
) -> Option<TurnUsage> {
    if update.is_none() && tokens.is_none() {
        return None;
    }
    Some(TurnUsage {
        context: update.as_ref().map(|update| ContextUsage {
            used: update.used,
            size: update.size,
        }),
        cost: update.and_then(|update| update.cost).and_then(|cost| {
            Some(UsageCost {
                currency: cost.currency,
                amount: serde_json::Number::from_f64(cost.amount)?.into(),
            })
        }),
        tokens: tokens.map(|tokens| TurnTokens {
            total_tokens: tokens.total_tokens,
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            thought_tokens: tokens.thought_tokens,
            cached_read_tokens: tokens.cached_read_tokens,
            cached_write_tokens: tokens.cached_write_tokens,
        }),
    })
}

/// Updates can share one publish until this delay expires.
const BATCH: Duration = Duration::from_millis(75);
/// A cancelled prompt must settle before the session can be reused.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// How often the cancellation is re-delivered while that grace runs. ACP
/// cancel is a notification with no acknowledgment, so one write can be lost
/// or ignored before the harness ends.
const CANCEL_RETRY: Duration = Duration::from_millis(250);
/// An idle turn with no open tools ends after this long without updates.
const QUIET: Duration = Duration::from_secs(4);
/// An idle turn must return control even if its tools never finish.
const TOOLS: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy)]
pub enum Phase {
    Running,
    /// Input is waiting: end the turn once no tools are open.
    Steering,
    Cancelling {
        deadline: Instant,
        retry: Instant,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum Signal {
    Update,
    BatchReady,
    Steer,
    Cancel,
    /// Re-deliver the cancellation; the harness has not ended yet.
    CancelRetry,
    CancelExpired,
    /// The idle turn's deadline passed.
    IdleExpired,
    /// The harness's transport closed during an idle turn.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Wait,
    Publish,
    /// Send `session/cancel` to the harness.
    Cancel,
    Timeout,
    /// End an idle turn.
    End(IdleEnd),
}

/// How an idle turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEnd {
    /// The harness went quiet, or input is waiting and no tools are open.
    Quiet,
    Cancelled,
    /// Tools stayed open past [`TOOLS`].
    ToolDeadline,
    TransportLost,
}

#[derive(Debug, Clone, Copy)]
struct Idle {
    tools_open: bool,
    deadline: Instant,
}

#[derive(Debug)]
pub struct Turn {
    phase: Phase,
    batch: Option<Instant>,
    /// Present for an idle turn.
    idle: Option<Idle>,
}

impl Turn {
    /// A prompt turn, which ends when the harness answers.
    pub fn prompt(now: Instant, has_updates: bool) -> Self {
        Self {
            phase: Phase::Running,
            batch: has_updates.then(|| now + BATCH),
            idle: None,
        }
    }

    /// An idle turn over output the harness sent on its own.
    pub fn idle(now: Instant, has_updates: bool) -> Self {
        Self {
            idle: Some(Idle {
                tools_open: false,
                deadline: now + QUIET,
            }),
            ..Self::prompt(now, has_updates)
        }
    }

    pub const fn batch_deadline(&self) -> Option<Instant> {
        self.batch
    }

    pub const fn cancel_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { deadline, .. } => Some(deadline),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub const fn cancel_retry_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { retry, .. } => Some(retry),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub fn idle_deadline(&self) -> Option<Instant> {
        self.idle.map(|idle| idle.deadline)
    }

    pub const fn accepts_steer(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }

    pub const fn cancelling(&self) -> bool {
        matches!(self.phase, Phase::Cancelling { .. })
    }

    pub fn advance(&mut self, signal: Signal, now: Instant) -> Action {
        match signal {
            Signal::Update if !matches!(self.phase, Phase::Steering) => {
                self.batch.get_or_insert(now + BATCH);
                Action::Wait
            }
            Signal::Update | Signal::BatchReady => {
                self.batch = None;
                Action::Publish
            }
            Signal::Steer => {
                self.phase = Phase::Steering;
                self.batch = None;
                Action::Publish
            }
            // No prompt is running for the harness to cancel.
            Signal::Cancel if self.idle.is_some() => Action::End(IdleEnd::Cancelled),
            Signal::Cancel => {
                self.cancel(now);
                Action::Cancel
            }
            Signal::CancelRetry if self.cancelling() => {
                self.retry(now);
                Action::Cancel
            }
            Signal::CancelRetry => Action::Wait,
            Signal::CancelExpired => Action::Timeout,
            Signal::IdleExpired => match self.idle {
                Some(Idle {
                    tools_open: true, ..
                }) => Action::End(IdleEnd::ToolDeadline),
                Some(_) => Action::End(IdleEnd::Quiet),
                None => Action::Wait,
            },
            Signal::Closed => Action::End(IdleEnd::TransportLost),
        }
    }

    /// Called after every publish with whether any tool call is still open,
    /// including ones from earlier turns that this turn reported on.
    pub fn after_publish(&mut self, has_open_tools: bool, now: Instant) -> Action {
        if let Some(idle) = &mut self.idle {
            idle.deadline = match (has_open_tools, idle.tools_open) {
                (true, true) => idle.deadline,
                (true, false) => now + TOOLS,
                (false, _) => now + QUIET,
            };
            idle.tools_open = has_open_tools;
        }
        match self.phase {
            Phase::Steering if !has_open_tools && self.idle.is_some() => {
                Action::End(IdleEnd::Quiet)
            }
            Phase::Steering if !has_open_tools => {
                self.cancel(now);
                Action::Cancel
            }
            Phase::Running | Phase::Steering | Phase::Cancelling { .. } => Action::Wait,
        }
    }

    fn cancel(&mut self, now: Instant) {
        self.phase = Phase::Cancelling {
            deadline: now + CANCEL_GRACE,
            retry: now + CANCEL_RETRY,
        };
    }

    fn retry(&mut self, now: Instant) {
        if let Phase::Cancelling { retry, .. } = &mut self.phase {
            *retry = now + CANCEL_RETRY;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Updates buffered while the session was idle belong to the prompt that
    /// drains them, including one that arrives as the prompt begins.
    #[test]
    fn idle_updates_drained_at_prompt_start_join_the_prompt_turn() {
        let mut state = State::default();
        state.idle.push(ObservedUpdate {
            update: SessionUpdate::AgentMessageChunk(crate::schema::ContentChunk::new(
                ContentBlock::from("buffered"),
            )),
            observed_at: 1,
        });
        let (_accepted, queued) = oneshot::channel();
        let mut started = StartedPrompt {
            transcript: Transcript::new("turn".to_owned()),
            queued,
            response: Box::pin(async { Err(Error::Closed("test".to_owned())) }),
            pending: state.begin(QueueKind::Prompt).updates,
        };

        let now = Instant::now();
        let (turn, pending) = started.begin(now);
        assert_eq!(pending.len(), 1);
        assert_eq!(turn.batch_deadline(), Some(now + BATCH));
    }

    /// An idle turn waits out its tools, longer than its quiet period, and
    /// times out only if they stay open.
    #[test]
    fn an_idle_turn_waits_for_open_tools_then_gives_up() {
        let start = Instant::now();
        let mut turn = Turn::idle(start, true);
        assert_eq!(turn.idle_deadline(), Some(start + QUIET));

        let later = start + Duration::from_secs(1);
        turn.after_publish(true, later);
        assert_eq!(turn.idle_deadline(), Some(later + TOOLS));
        // Reports from tools still open do not push the deadline back.
        turn.after_publish(true, later + Duration::from_secs(60));
        assert_eq!(turn.idle_deadline(), Some(later + TOOLS));
        assert_eq!(
            turn.advance(Signal::IdleExpired, later + TOOLS),
            Action::End(IdleEnd::ToolDeadline)
        );

        let done = later + Duration::from_secs(90);
        turn.after_publish(false, done);
        assert_eq!(turn.idle_deadline(), Some(done + QUIET));
        assert_eq!(
            turn.advance(Signal::IdleExpired, done + QUIET),
            Action::End(IdleEnd::Quiet)
        );
    }

    /// Pending steering input ends an idle turn only once its tools close,
    /// where a prompt turn would cancel the harness instead.
    #[test]
    fn pending_input_yields_after_tools_close() {
        let now = Instant::now();
        let mut idle = Turn::idle(now, false);
        assert_eq!(idle.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(idle.after_publish(true, now), Action::Wait);
        assert_eq!(idle.after_publish(false, now), Action::End(IdleEnd::Quiet));

        let mut prompt = Turn::prompt(now, false);
        assert_eq!(prompt.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(prompt.after_publish(false, now), Action::Cancel);
        assert_eq!(
            Turn::idle(now, false).advance(Signal::Cancel, now),
            Action::End(IdleEnd::Cancelled)
        );
    }

    /// A cancellation is re-delivered until the grace expires, because ACP's
    /// cancel is a notification with no acknowledgment.
    #[test]
    fn cancellation_is_redelivered_before_the_grace_expires() {
        let now = Instant::now();
        let mut turn = Turn::prompt(now, false);
        assert_eq!(turn.advance(Signal::Cancel, now), Action::Cancel);
        assert_eq!(turn.cancel_retry_deadline(), Some(now + CANCEL_RETRY));

        let retry = now + CANCEL_RETRY;
        assert_eq!(turn.advance(Signal::CancelRetry, retry), Action::Cancel);
        assert_eq!(turn.cancel_retry_deadline(), Some(retry + CANCEL_RETRY));
        assert_eq!(
            turn.advance(Signal::CancelExpired, now + CANCEL_GRACE),
            Action::Timeout
        );
    }
}
