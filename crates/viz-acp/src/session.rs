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
use base64::Engine as _;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::sleep_until,
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AgentInfo, CommandSource, ConfigOption, ContextUsage, Exit, NoticeSeverity, OptionChange,
    OptionValue, SessionNotice, SlashCommand, StopReason, SubagentInfo, SubagentState, Terminal,
    TurnTokens, TurnUsage, UsageCost, WorkItem,
};

use crate::{
    Body, Client, ClientEvents, Error, HarnessConfig, Harnesses, LiveTurn, ObservedUpdate,
    OpenSession, Output, SessionSetup, Sighting, StoredAttachment, Transcript, UpdateSink,
    client::{OpenedSession, SessionOrigin, Startup},
    connection::{Connection, Protocol},
    error::Result,
    failure::PromptProgress,
    options::{Desired, Selection, model_option, normalize, reconcile, thinking_option},
    prompt::build_prompt,
    schema::{
        self, AvailableCommand, AvailableCommandInput, CancelTerminalRequest,
        CancelToolCallRequest, ConfigOptionUpdate, ContentBlock, IdempotencyKey, IdleStateUpdate,
        PromptRequest, PromptResponse, ReplayFrom, ReplayFromStart, ResumeSessionRequest,
        SessionConfigOption, SessionInfoUpdate, SessionUpdate, StateUpdate, SubagentUpdate,
        TerminalOutputChunk, TerminalUpdate, UpdateSessionNotification, UsageUpdate,
    },
    v1::quiet::{Expired, Quiet},
    work::Work,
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
    /// Earlier history the session has not seen, sent ahead of the prompt.
    pub seed: Option<&'a str>,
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
    /// An earlier prompt a crash may have left undelivered, which this turn
    /// sends again first. See [`Retry`].
    pub retry: Option<Retry<'a>>,
}

/// A prompt interrupted by a crash, retried before the turn's own prompt.
///
/// On ACP v2 the session's history is replayed to learn which user messages
/// the harness holds, and the prompt is resent under its original turn as
/// the idempotency key. If the harness answers with a message it already
/// held, the prompt ran before the crash and the turn sends its own prompt
/// (a continuation) instead; otherwise the retried prompt is the turn. On
/// v1, which cannot tell, the turn sends only its own prompt.
#[derive(Debug)]
pub struct Retry<'a> {
    /// The interrupted turn's identity, its prompt's idempotency key.
    pub turn: String,
    pub prompt: &'a viz_protocol::Prompt,
    pub attachments: &'a [StoredAttachment],
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The agent's message text.
    pub answer: String,
    /// Why the turn stopped, such as `end_turn` or `cancelled`.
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

/// The output of a turn its caller has not acknowledged committing.
#[derive(Debug)]
pub struct FinalOutput {
    /// The ACP session the entries belong to.
    pub session: String,
    /// The batches the caller did not acknowledge, in order, ending with the
    /// turn's final one, which has no live tail.
    pub batches: Vec<OutputBatch>,
}

/// One batch of a turn's output.
///
/// A turn numbers its batches from 1 in the order it produces them and keeps
/// each until the caller acknowledges committing it. A batch that comes again
/// is one whose acknowledgement was lost: a caller that records the highest
/// number it committed recognizes it.
#[derive(Debug, Clone)]
pub struct OutputBatch {
    pub number: u64,
    /// Entries in commit order.
    pub entries: Vec<Output>,
    /// Session state to persist with the entries, when it changed.
    pub snapshot: Option<SessionSnapshot>,
    /// The message a v2 harness accepted the turn's prompt as, once it has.
    /// A v1 harness never confirms a prompt, so its turns carry none.
    pub accepted: Option<String>,
}

/// Where a turn sends its output: commits a copy of each batch, with the live
/// tail that follows it, and resolves once the commit is durable. Calls are
/// serial, in batch order.
pub trait Publish: Send {
    type Error: std::error::Error + Send + Sync + 'static;

    fn publish(
        &mut self,
        batch: OutputBatch,
        live: Option<LiveTurn>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;
}

impl<F, Fut, E> Publish for F
where
    F: FnMut(OutputBatch, Option<LiveTurn>) -> Fut + Send,
    Fut: Future<Output = std::result::Result<(), E>> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = E;

    fn publish(
        &mut self,
        batch: OutputBatch,
        live: Option<LiveTurn>,
    ) -> impl Future<Output = std::result::Result<(), E>> + Send {
        self(batch, live)
    }
}

/// A turn's output on its way to the caller: the batches it has not
/// acknowledged committing.
struct Outbox<'a, P> {
    publish: &'a mut P,
    /// How many batches the turn has produced.
    produced: u64,
    unacknowledged: VecDeque<OutputBatch>,
}

impl<'a, P: Publish> Outbox<'a, P> {
    const fn new(publish: &'a mut P) -> Self {
        Self {
            publish,
            produced: 0,
            unacknowledged: VecDeque::new(),
        }
    }

    /// Numbers what `batch` carries as the turn's next batch.
    fn seal(&mut self, batch: Batch) {
        self.produced += 1;
        self.unacknowledged.push_back(OutputBatch {
            number: self.produced,
            entries: batch.entries,
            snapshot: batch.snapshot,
            accepted: batch.accepted,
        });
    }

    /// Publishes the unacknowledged batches in order, `live` with the last,
    /// keeping each until its commit is acknowledged.
    async fn flush(&mut self, mut live: Option<LiveTurn>) -> Result<()> {
        while let Some(batch) = self.unacknowledged.front() {
            let live = if self.unacknowledged.len() == 1 {
                live.take()
            } else {
                None
            };
            self.publish
                .publish(batch.clone(), live)
                .await
                .map_err(|error| Error::Publish(Box::new(error)))?;
            self.unacknowledged.pop_front();
        }
        Ok(())
    }

    fn into_output(self, session: &str) -> FinalOutput {
        FinalOutput {
            session: session.to_owned(),
            batches: self.unacknowledged.into(),
        }
    }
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
}

enum Ended {
    /// The prompt's turn went idle, or failed to.
    Prompt(PromptEnd),
    Follow(FollowEnd),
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
    /// How the session was opened, to resume it again for a replay.
    setup: SessionSetup,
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
        let instructions = setup.fit(agent.capabilities());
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
        let session_id = opened.id.clone();
        let origin = opened.origin;
        let meta = BoundMeta::from_client(&agent);
        if let Err(error) = agent
            .connection
            .session(|reply| SessionCommand::Bind(Box::new(opened), Box::new(meta), reply))
            .await
        {
            agent.close().await;
            return Err(error);
        }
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
            setup,
        })
    }

    ///
    /// # Errors
    /// Returns [`Error::Closed`] once the connection actor has stopped.
    pub async fn snapshot(&self) -> Result<SessionSnapshot> {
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

    /// Whether unsolicited transcript updates are buffered. A stopped
    /// connection actor holds none.
    pub async fn has_idle_updates(&self) -> bool {
        self.agent
            .connection
            .session(SessionCommand::HasIdle)
            .await
            .is_ok_and(|idle| idle)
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
            self.config.defaults(&self.options().await?)
        };
        base.extend(
            desired
                .iter()
                .map(|(id, value)| (id.clone(), value.clone())),
        );
        let model = selection.and_then(|selection| selection.model.as_deref());
        let thinking = selection.and_then(|selection| selection.thinking.as_deref());
        let mut preferred = base.clone();
        let mut model_id = model_option(&self.options().await?).map(|option| option.id.clone());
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
            let mut with_defaults = self.config.defaults(&self.options().await?);
            with_defaults.extend(preferred);
            preferred = with_defaults;
        }
        let thinking_id = if thinking.is_some() {
            thinking_option(&self.options().await?).map(|option| option.id.clone())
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
            let retained = model_option(&self.options().await?)
                .is_some_and(|option| option.value == OptionValue::Select(model.to_owned()));
            if !retained {
                return Err(Error::Selection(format!("model {model:?}")));
            }
        }
        Ok(reconcile(&self.options().await?, &preferred))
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
            let options = self.options().await?;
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
                && let Some(thinking) = thinking_option(&self.options().await?)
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
        Ok(reconcile(&self.options().await?, &desired))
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
            .unwrap_or_else(|| title.to_owned());
        self.report(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title(title.clone()),
        ))
        .await?;
        Ok(title)
    }

    async fn options(&self) -> Result<Vec<ConfigOption>> {
        self.agent.connection.session(SessionCommand::Options).await
    }

    async fn report(&self, update: SessionUpdate) -> Result<()> {
        self.agent
            .connection
            .session(|reply| SessionCommand::Report(Box::new(update), reply))
            .await
    }

    async fn set_option(&self, id: &str, value: &OptionValue) -> Result<()> {
        let unchanged = self
            .options()
            .await?
            .iter()
            .find(|option| option.id == id)
            .is_none_or(|option| option.value == *value || !option.accepts(value));
        if unchanged {
            return Ok(());
        }
        let options = self.agent.set_option(&self.id, id, value).await?;
        self.report(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
            options,
        )))
        .await
    }

    /// Sets the option `find` locates to exactly `value`, returning its id.
    async fn set_exact(&self, find: OptionFinder, label: &str, value: &str) -> Result<String> {
        let wanted = OptionValue::Select(value.to_owned());
        let id = find(&self.options().await?)
            .filter(|option| option.accepts(&wanted))
            .map(|option| option.id.clone())
            .ok_or_else(|| Error::Unavailable(format!("{label} {value:?}")))?;
        self.set_option(&id, &wanted).await?;
        let options = self.options().await?;
        match find(&options) {
            Some(applied) if applied.value == wanted => Ok(applied.id.clone()),
            _ => Err(Error::Selection(format!(
                "{} {value:?}",
                label.to_lowercase()
            ))),
        }
    }

    /// Runs one prompt turn. `publish` receives its output in numbered
    /// batches, about every 75 ms, with the live tail that follows each and a
    /// snapshot when session state changed. The final batch, and any whose
    /// commit failed, are returned in [`Finished::output`] instead, so the
    /// caller can commit them with the settlement. A failed commit ends the
    /// turn. A v2 prompt carries the turn's identity as its idempotency key.
    ///
    /// # Errors
    ///
    /// When the turn could not begin. A turn that began returns failures in
    /// [`Finished::outcome`] with its final output, so it can be settled; the
    /// session is then no longer alive.
    pub async fn prompt<P: Publish>(
        &mut self,
        input: Prompt<'_>,
        mut publish: P,
    ) -> Result<Finished> {
        if !self.is_alive() {
            return Err(Error::Closed(
                "the session cannot take another turn".to_owned(),
            ));
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        // The first message sent leads with the preamble: the retry when
        // there is one, else the prompt. Neither repeats it.
        let mut preamble = self.preamble(input.seed);
        let retry = match (&input.retry, self.agent.protocol()) {
            (Some(retry), Protocol::V2) => Some(Attempt {
                key: retry.turn.clone(),
                blocks: self
                    .blocks(retry.prompt, input.cwd, retry.attachments, preamble.take())
                    .await?,
            }),
            (Some(_), Protocol::V1) | (None, Protocol::V1 | Protocol::V2) => None,
        };
        let blocks = self
            .blocks(input.prompt, input.cwd, input.attachments, preamble)
            .await?;
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.broken = true;
        self.instructions = None;
        let own = Attempt {
            key: input.turn.clone(),
            blocks,
        };
        // The output a delivered retry published belongs to the turn, so
        // both prompts share its batches.
        let mut outbox = Outbox::new(&mut publish);
        let retried = match retry {
            Some(retry) => self.retry(&input, retry, &mut outbox).await,
            None => Turned::Continue,
        };
        let (outcome, settled) = match retried {
            Turned::Finished(outcome, settled) => (outcome, settled),
            Turned::Continue => match self.prompt_turn(&input, own, None, &mut outbox).await {
                Turned::Finished(outcome, settled) => (outcome, settled),
                Turned::Continue => (
                    Err(Error::Closed(
                        "the harness answered a new prompt with an old message".to_owned(),
                    )),
                    false,
                ),
            },
        };
        self.broken = !settled || self.agent.is_closed();
        Ok(Finished {
            outcome,
            output: outbox.into_output(&self.id),
        })
    }

    /// Retries an interrupted prompt under its own key, after learning from
    /// a replay which messages the harness already holds.
    async fn retry<P: Publish>(
        &mut self,
        input: &Prompt<'_>,
        retry: Attempt,
        outbox: &mut Outbox<'_, P>,
    ) -> Turned {
        match self.replayed().await {
            Ok(replayed) => self.prompt_turn(input, retry, Some(replayed), outbox).await,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "replaying the session failed; continuing without retrying its prompt"
                );
                Turned::Continue
            }
        }
    }

    /// What leads the first message of a turn: any instructions not yet
    /// sent, and `seed`.
    fn preamble(&self, seed: Option<&str>) -> Option<String> {
        let mut preamble = String::new();
        for text in [self.instructions.as_deref(), seed].into_iter().flatten() {
            preamble.push_str(text.trim_end());
            preamble.push_str("\n\n");
        }
        (!preamble.is_empty()).then_some(preamble)
    }

    /// A prompt's content blocks, led by `preamble`.
    async fn blocks(
        &self,
        prompt: &viz_protocol::Prompt,
        cwd: &std::path::Path,
        attachments: &[StoredAttachment],
        preamble: Option<String>,
    ) -> Result<Vec<ContentBlock>> {
        let mut blocks = build_prompt(prompt, cwd, attachments, self.agent.capabilities()).await?;
        if let Some(preamble) = preamble {
            match blocks.first_mut() {
                Some(ContentBlock::Text(text)) => text.text.insert_str(0, &preamble),
                _ => blocks.insert(0, ContentBlock::from(preamble)),
            }
        }
        Ok(blocks)
    }

    /// Replays the session's history from the start and returns the ids of
    /// the user messages the harness holds. The replayed updates are not
    /// folded: the transcript already has them.
    async fn replayed(&self) -> Result<HashSet<String>> {
        let (done, ids) = oneshot::channel();
        self.agent
            .connection
            .session(|reply| SessionCommand::Replay(Some(done), reply))
            .await?;
        let request = ResumeSessionRequest::new(self.id.clone(), &self.setup.cwd)
            .additional_directories(self.setup.additional_directories.clone())
            .system_prompt(self.setup.system_prompt())
            .replay_from(ReplayFrom::Start(ReplayFromStart::new()));
        let replayed = async {
            self.agent.request(request).await?;
            ids.await.map_err(|_closed| {
                Error::Closed("the harness answered the replay without completing it".to_owned())
            })
        };
        let result = self
            .agent
            .with_deadline("session/resume replay".to_owned(), replayed)
            .await;
        if result.is_err() {
            self.agent
                .connection
                .session(|reply| SessionCommand::Replay(None, reply))
                .await?;
        }
        result
    }

    /// Follows output the harness sends with no prompt running, as one turn:
    /// the same fold, batching, and terminal output as [`Self::prompt`],
    /// ending once the harness goes quiet. The final output is returned for
    /// the caller to commit with the settlement. Works on a session whose
    /// transport has closed, to save what it buffered.
    pub async fn follow<P: Publish>(&self, input: Follow, mut publish: P) -> Finished {
        let mut outbox = Outbox::new(&mut publish);
        let BeginTurn {
            updates: pending,
            usage,
        } = match self.begin(Begin::Follow).await {
            Ok(begun) => begun,
            Err(error) => {
                return Finished {
                    outcome: Err(error),
                    output: outbox.into_output(&self.id),
                };
            }
        };
        let end = match self.agent.protocol() {
            Protocol::V1 => Close::Quiet(Quiet::new(Instant::now())),
            Protocol::V2 => Close::Signalled,
        };
        let turn = Turn::follow(Instant::now(), !pending.is_empty(), end);
        let mut transcript = Transcript::new(input.turn).with_usage(usage);
        let ran = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Idle,
                pending,
                None::<Pin<&mut Ready<PromptEnd>>>,
                (&input.cancel, &input.steer),
                &mut outbox,
            )
            .await;
        let stop_reason = match ran.ended {
            Ended::Follow(FollowEnd::Settled) => Ok(StopReason::EndTurn),
            Ended::Follow(FollowEnd::Cancelled) => Ok(StopReason::Cancelled),
            Ended::Follow(FollowEnd::ToolDeadline) => {
                Err(Error::Timeout("autonomous turn tools".to_owned()))
            }
            Ended::Follow(FollowEnd::TransportLost) => Err(Error::Closed(
                "the harness closed during an autonomous turn".to_owned(),
            )),
            Ended::Failed(error) => Err(error),
            // A followed turn has no prompt to end.
            Ended::Prompt(_) => Err(Error::Closed(
                "the harness ended a prompt during an autonomous turn".to_owned(),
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
            output: outbox.into_output(&self.id),
        }
    }

    /// Starts a prompted turn: drains pending output into a transcript and
    /// sends the request that resolves when the harness answers.
    async fn start_prompt(
        &self,
        turn: String,
        attempt: Attempt,
        replayed: Option<HashSet<String>>,
    ) -> Result<StartedPrompt> {
        let (ended, idle) = oneshot::channel();
        let BeginTurn {
            updates: pending,
            usage,
        } = self.begin(Begin::Prompt(ended)).await?;
        let key = IdempotencyKey::new(attempt.key).ok();
        let transcript = Transcript::new(turn).with_usage(usage);
        let (written, queued) = oneshot::channel();
        let request = PromptRequest::new(self.id.clone(), attempt.blocks).idempotency_key(key);
        let accepted = self.agent.prompt_request(request, written);
        let response = Box::pin(prompt_end(accepted, idle, replayed));
        Ok(StartedPrompt {
            transcript,
            queued,
            response,
            pending,
        })
    }

    /// Runs one prompt of a turn. With `replayed`, a prompt the harness
    /// answers with one of those messages was delivered before and ends at
    /// once as [`Turned::Continue`].
    async fn prompt_turn<P: Publish>(
        &mut self,
        input: &Prompt<'_>,
        attempt: Attempt,
        replayed: Option<HashSet<String>>,
        outbox: &mut Outbox<'_, P>,
    ) -> Turned {
        let mut guard = ActivePrompt {
            agent: &self.agent,
            id: &self.id,
            settled: false,
        };
        let mut started = match self
            .start_prompt(input.turn.clone(), attempt, replayed)
            .await
        {
            Ok(started) => started,
            Err(error) => return Turned::Finished(Err(error), false),
        };
        let (turn, pending) = started.begin(Instant::now());
        let StartedPrompt {
            mut transcript,
            queued,
            mut response,
            ..
        } = started;
        let Ran {
            ended,
            cancelling,
            saw_update,
        } = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Prompt,
                pending,
                Some(response.as_mut()),
                (&input.cancel, &input.steer),
                outbox,
            )
            .await;
        let (result, settled) = prompt_ending(ended);
        guard.settled = settled;
        drop(guard);
        if matches!(result, PromptEnd::Delivered) {
            return match self.end_prompt().await {
                Ok(_) => Turned::Continue,
                Err(error) => Turned::Finished(Err(error), false),
            };
        }
        self.prompted |= saw_update || matches!(result, PromptEnd::Idle(_));
        let (outcome, settled) = self
            .finish_prompt(PromptFinish {
                result,
                settled,
                cancelling,
                transcript: &transcript,
                queued,
            })
            .await;
        Turned::Finished(outcome, settled)
    }

    async fn finish_prompt(&self, finish: PromptFinish<'_>) -> (Result<Outcome>, bool) {
        let PromptFinish {
            result,
            settled,
            cancelling,
            transcript,
            mut queued,
        } = finish;
        let usage = match self.end_prompt().await {
            Ok(usage) => usage,
            Err(error) => return (Err(error), false),
        };
        let answer = transcript.answer().to_owned();
        let prose = transcript.last_prose().to_owned();
        let (error, progress) = match result {
            PromptEnd::Idle(idle) => {
                return (idle_outcome(idle, answer, &prose, usage), settled);
            }
            PromptEnd::Rejected(error) => (error, PromptProgress::Rejected),
            PromptEnd::Lost(error) => (error, PromptProgress::Accepted),
            PromptEnd::Delivered => (
                Error::Closed("the retried prompt had already run".to_owned()),
                PromptProgress::Accepted,
            ),
            PromptEnd::Unaccepted(error) => {
                let progress = if queued.try_recv().is_ok() {
                    PromptProgress::Sent
                } else {
                    PromptProgress::Unsent
                };
                (error, progress)
            }
        };
        let cancelled = cancelling && matches!(error, Error::CancelTimeout | Error::Closed(_));
        let outcome = if cancelled {
            Ok(Outcome {
                answer,
                stop_reason: StopReason::Cancelled,
                usage: turn_usage(usage, None),
            })
        } else {
            Err(error.classify(&prose, progress))
        };
        (outcome, settled)
    }

    /// The one turn loop. Folds `source`'s updates into `transcript` and
    /// publishes them in batches, with terminal output filled in, until the
    /// prompt's `response` arrives or, for an idle turn (no `response`), the
    /// [`Turn`] decides it is over. Then it publishes what is left.
    #[expect(
        clippy::too_many_arguments,
        reason = "the loop's inputs differ only in where prompt and idle turns get them"
    )]
    async fn run_turn<P: Publish, R>(
        &self,
        mut turn: Turn,
        transcript: &mut Transcript,
        source: QueueKind,
        mut pending: Vec<ObservedUpdate>,
        mut response: Option<Pin<&mut R>>,
        (cancel, steer): (&CancellationToken, &CancellationToken),
        outbox: &mut Outbox<'_, P>,
    ) -> Ran
    where
        R: Future<Output = PromptEnd> + ?Sized,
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
                end = answer(&mut response) => break Ended::Prompt(end),
                () = cancel.cancelled(), if !turn.cancelling() => Signal::Cancel,
                () = wait_until(turn.cancel_deadline()) => Signal::CancelExpired,
                () = wait_until(turn.cancel_retry_deadline()) => Signal::CancelRetry,
                () = steer.cancelled(), if turn.accepts_steer() => Signal::Steer,
                () = wait_until(turn.batch_deadline()) => Signal::BatchReady,
                () = wait_until(turn.quiet_deadline()) => Signal::QuietExpired,
                Ok(()) = ready.changed() => match self.update_signal(source, &mut pending).await {
                    Ok(Some(signal)) => {
                        saw_update = true;
                        signal
                    }
                    Ok(None) => continue,
                    Err(error) => break Ended::Failed(error),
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
                        cancel,
                        outbox,
                    };
                    match self.publish(publish, &mut turn).await {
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
        let left = TurnPublish {
            transcript,
            pending: &mut pending,
            reopened: &mut reopened,
            source,
            cancel,
            outbox,
        };
        self.finish_turn(ended, &turn, saw_update, left).await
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
            Action::End(end) => Some(Ended::Follow(end)),
        }
    }

    /// Drains updates queued since the last wake and how urgently they should
    /// be published.
    async fn update_signal(
        &self,
        source: QueueKind,
        pending: &mut Vec<ObservedUpdate>,
    ) -> Result<Option<Signal>> {
        let updates = self.drain(source).await?;
        if updates.is_empty() {
            return Ok(None);
        }
        pending.extend(updates);
        Ok(Some(if pending.len() >= UPDATE_CAPACITY {
            Signal::BatchReady
        } else {
            Signal::Update
        }))
    }

    /// Ends the turn with the output left after its loop. A connection actor
    /// that stopped fails the turn.
    async fn finish_turn<P: Publish>(
        &self,
        ended: Ended,
        turn: &Turn,
        saw_update: bool,
        left: TurnPublish<'_, '_, P>,
    ) -> Ran {
        let mut ran = Ran {
            ended,
            cancelling: turn.cancelling(),
            saw_update,
        };
        let TurnPublish {
            transcript,
            pending,
            reopened,
            source,
            outbox,
            ..
        } = left;
        let finished = async {
            let before = pending.len();
            pending.extend(self.drain(source).await?);
            ran.saw_update |= pending.len() > before;
            let mut entries = transcript.apply(mem::take(pending));
            entries.extend(transcript.finish());
            self.prepare(entries, None, mem::take(reopened)).await
        };
        match finished.await {
            Ok(batch) => outbox.seal(batch),
            Err(error) => ran.ended = Ended::Failed(error),
        }
        ran
    }

    /// Publishes the batch a turn has ready, keeping cancellation ordered
    /// ahead of the output it races with.
    async fn publish<P: Publish>(
        &self,
        publish: TurnPublish<'_, '_, P>,
        turn: &mut Turn,
    ) -> Result<(Action, bool)> {
        let TurnPublish {
            transcript,
            pending,
            reopened,
            source,
            cancel,
            outbox,
        } = publish;
        let follow = matches!(source, QueueKind::Idle);
        let before = pending.len();
        pending.extend(self.drain(source).await?);
        let saw_update = pending.len() > before;
        let had_pending = !pending.is_empty();
        let entries = if had_pending {
            transcript.apply(mem::take(pending))
        } else {
            Vec::new()
        };
        let mut batch = self
            .prepare(entries, Some(transcript.live()), mem::take(reopened))
            .await?;
        *reopened = mem::take(&mut batch.reopened);
        let foreground = batch.foreground;
        if had_pending || batch.snapshot.is_some() || batch.accepted.is_some() {
            let live = batch.live.take();
            outbox.seal(batch);
            self.publish_during_turn(outbox.flush(live), cancel, turn, follow)
                .await?;
        }
        let action = turn.after_publish(
            transcript.has_open_tools() || !reopened.is_empty(),
            foreground,
            Instant::now(),
        );
        Ok((action, saw_update))
    }

    async fn begin(&self, begin: Begin) -> Result<BeginTurn> {
        self.agent
            .connection
            .session(|reply| SessionCommand::Begin(begin, reply))
            .await
    }

    /// Ends the prompt's turn, returning its usage.
    async fn end_prompt(&self) -> Result<Option<UsageUpdate>> {
        self.agent
            .connection
            .session(SessionCommand::EndPrompt)
            .await
    }

    async fn drain(&self, kind: QueueKind) -> Result<Vec<ObservedUpdate>> {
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
    ) -> Result<Batch> {
        let batch = Batch {
            entries,
            live,
            reopened,
            snapshot: None,
            accepted: None,
            foreground: Foreground::Unknown,
        };
        self.agent
            .connection
            .session(|reply| SessionCommand::Prepare(Box::new(batch), reply))
            .await
    }

    /// Keeps the publication ordered while delivering a prompt's cancellation
    /// to the harness. A followed turn has no prompt to cancel; its loop ends
    /// on the cancellation instead.
    async fn publish_during_turn(
        &self,
        publishing: impl Future<Output = Result<()>>,
        cancel: &CancellationToken,
        turn: &mut Turn,
        follow: bool,
    ) -> Result<()> {
        tokio::pin!(publishing);
        tokio::select! {
            biased;
            () = cancel.cancelled(), if !follow && !turn.cancelling() => {
                turn.advance(Signal::Cancel, Instant::now());
                self.cancel_prompt().await;
                publishing.await
            }
            result = &mut publishing => result,
        }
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

    /// Reads the latest session snapshot.
    ///
    /// # Errors
    /// Returns [`Error::Closed`] once the connection actor has stopped.
    pub async fn snapshot(&self) -> Result<SessionSnapshot> {
        self.connection.session(SessionCommand::Snapshot).await
    }

    /// Cancels one piece of `session`'s work: `session/cancel` for a child
    /// subagent session, `terminal/cancel` or `tool_call/cancel` for a
    /// terminal or tool call. The caller checks the harness allows it.
    ///
    /// # Errors
    /// Returns an error when the harness cannot be reached or rejects the
    /// cancellation.
    pub async fn cancel_work(&self, session: &str, item: &WorkItem) -> Result<()> {
        match item {
            WorkItem::Subagent { session_id } => self.connection.cancel(session_id).await,
            WorkItem::Terminal { id } => self
                .connection
                .request(CancelTerminalRequest::new(session.to_owned(), id.clone()))
                .await
                .map(drop),
            WorkItem::ToolCall { id } => self
                .connection
                .request(CancelToolCallRequest::new(session.to_owned(), id.clone()))
                .await
                .map(drop),
        }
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

/// The session state viz persists and shows, as last reported by the runner.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent ACP session capabilities reported on the snapshot"
)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub options: Vec<ConfigOption>,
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
    /// Background and cancellable work the harness last reported.
    pub work: Work,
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
        ) if previous.message_id == incoming.message_id => {
            (&mut previous.content, &incoming.content)
        }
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
    /// Telemetry, terminal output, and state reports that wake a running
    /// turn; never queued while idle, so they cannot open an unprompted
    /// continuation run on their own.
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
        | SessionUpdate::AgentMessage(_)
        | SessionUpdate::AgentThought(_)
        | SessionUpdate::ToolCallUpdate(_)
        | SessionUpdate::ToolCallContentChunk(_)
        | SessionUpdate::PlanUpdate(_)
        | SessionUpdate::PlanRemoved(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_)
        | SessionUpdate::SessionMessage(_)
        | SessionUpdate::SessionMessageChunk(_) => (false, TurnDelivery::ActiveOrIdle),
        SessionUpdate::UsageUpdate(_)
        | SessionUpdate::StateUpdate(_)
        | SessionUpdate::TerminalUpdate(_)
        | SessionUpdate::TerminalOutputChunk(_) => (true, TurnDelivery::ActiveTurnOnly),
        SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::SubagentUpdate(_) => (true, TurnDelivery::None),
        // User messages echo what viz sent; ACP may add other kinds.
        _ => (false, TurnDelivery::None),
    }
}

/// What the harness last said it is doing in the foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Foreground {
    /// No state reported, or a state this client does not know.
    #[default]
    Unknown,
    Running,
    RequiresAction,
    Idle,
}

impl Foreground {
    const fn busy(self) -> bool {
        matches!(self, Self::Running | Self::RequiresAction)
    }
}

/// Where a prompt's turn is in the harness's state reports. A turn ends at
/// the first idle report after the harness accepted the prompt and ran it.
#[derive(Debug)]
enum PromptPhase {
    /// No running report since the prompt began; an idle report now is left
    /// over from before it, unless the prompt was already accepted.
    Unobserved,
    Active,
    /// Went idle before the acceptance arrived.
    Idle(IdleStateUpdate),
}

/// The prompt whose turn the session is routing updates to.
struct PromptTurn {
    /// The harness has the prompt, so an idle report can end its turn: a v2
    /// harness accepted it, or a v1 prompt was written.
    taken: bool,
    phase: PromptPhase,
    ended: oneshot::Sender<IdleStateUpdate>,
}

/// The latest state of one terminal, as the harness reported it.
#[derive(Debug, Default)]
struct TerminalRecord {
    output: Vec<u8>,
    truncated: bool,
    exit: Option<Exit>,
}

impl TerminalRecord {
    fn append(&mut self, bytes: &[u8]) {
        self.output.extend_from_slice(bytes);
        let excess = self.output.len().saturating_sub(TERMINAL_OUTPUT_BYTES);
        if excess > 0 {
            self.output.drain(..excess);
            self.truncated = true;
        }
    }

    fn snapshot(&self, id: &str) -> Terminal {
        Terminal {
            id: id.to_owned(),
            output: String::from_utf8_lossy(&self.output).into_owned(),
            truncated: self.truncated,
            exit: self.exit.clone(),
        }
    }
}

/// Retained output per terminal, like a host terminal's tail.
const TERMINAL_OUTPUT_BYTES: usize = 1024 * 1024;
/// Exited terminals kept for calls that report them later.
const EXITED_TERMINALS: usize = 16;

/// Decodes a terminal update's base64 bytes.
fn terminal_bytes(data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .inspect_err(|error| {
            tracing::debug!(
                error = error as &dyn std::error::Error,
                "dropping terminal output that is not base64"
            );
        })
        .ok()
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
    commands: Vec<SlashCommand>,
    usage: Option<UsageUpdate>,
    turn_usage: Option<UsageUpdate>,
    title: Option<String>,
    subagents: Vec<SubagentInfo>,
    work: Work,
    /// Session-level state changed since the running turn last published.
    dirty: bool,
    /// The message a v2 harness accepted the running prompt as, until the
    /// turn publishes it.
    accepted: Option<String>,
    foreground: Foreground,
    /// The prompt whose turn is running, which takes the session's output.
    turn: Option<PromptTurn>,
    prompt: Queue,
    idle: Queue,
    /// Tool calls whose last report left them pending or in progress. A turn
    /// can report on a call an earlier turn opened.
    open_tools: HashSet<String>,
    /// Every tool call the session reported.
    seen_tools: HashSet<String>,
    terminals: HashMap<String, TerminalRecord>,
    /// Exited terminals, oldest first.
    exited: VecDeque<String>,
    /// The terminals each tool call's content links.
    tool_terminals: HashMap<String, Vec<String>>,
    /// A history replay being collected.
    replay: Option<Replay>,
}

/// The user messages a history replay has shown so far.
struct Replay {
    ids: HashSet<String>,
    done: oneshot::Sender<HashSet<String>>,
}

impl Replay {
    /// Notes a replayed update, returning the ids once the replay completes.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only user messages and the completion marker matter to a replay"
    )]
    fn see(&mut self, update: &SessionUpdate) -> bool {
        match update {
            SessionUpdate::UserMessage(message) => {
                self.ids.insert(message.message_id.0.to_string());
                false
            }
            SessionUpdate::UserMessageChunk(chunk) => {
                self.ids.insert(chunk.message_id.0.to_string());
                false
            }
            SessionUpdate::ReplayComplete(_) => true,
            _ => false,
        }
    }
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
    Begin(Begin, oneshot::Sender<BeginTurn>),
    Drain(QueueKind, oneshot::Sender<Vec<ObservedUpdate>>),
    EndPrompt(oneshot::Sender<Option<UsageUpdate>>),
    Report(Box<SessionUpdate>, oneshot::Sender<()>),
    Prepare(Box<Batch>, oneshot::Sender<Batch>),
    /// Starts collecting a history replay, which then reaches no turn, or
    /// abandons one.
    Replay(
        Option<oneshot::Sender<HashSet<String>>>,
        oneshot::Sender<()>,
    ),
}

#[derive(Clone, Copy)]
pub enum QueueKind {
    Idle,
    Prompt,
}

/// A turn starting: a followed turn, or a prompt's, which hears of its idle
/// report through the sender.
pub enum Begin {
    Follow,
    Prompt(oneshot::Sender<IdleStateUpdate>),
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

    pub fn command(&mut self, command: SessionCommand) {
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
                state.turn = None;
                send_reply(reply, state.turn_usage.take());
            }
            SessionCommand::Report(report, reply) => {
                state.apply_report(*report);
                state.dirty = true;
                self.changes.send_replace(());
                send_reply(reply, ());
            }
            SessionCommand::Replay(done, reply) => {
                state.replay = done.map(|done| Replay {
                    ids: HashSet::new(),
                    done,
                });
                send_reply(reply, ());
            }
            SessionCommand::Prepare(batch, reply) => {
                let mut batch = *batch;
                state.prepare(&mut batch);
                batch.snapshot = mem::take(&mut state.dirty).then(|| state.snapshot(&self.meta));
                batch.accepted = state.accepted.take();
                send_reply(reply, batch);
            }
        }
    }

    /// Stops routing output to the prompt's turn, which is over.
    pub fn prompt_boundary(&mut self) {
        self.state.turn = None;
    }

    /// A v1 prompt is on the harness's pipe. Its answer ends the turn, so the
    /// turn takes an idle report from here; nothing confirms the harness took
    /// the prompt.
    pub fn prompt_written(&mut self) {
        self.prompt_taken();
    }

    /// A v2 harness inserted the running prompt as `message`: the evidence a
    /// recovery can rely on, published with the turn's next batch.
    pub fn prompt_accepted(&mut self, message: String) {
        if self.state.turn.is_none() {
            return;
        }
        self.state.accepted = Some(message);
        self.changes.send_replace(());
        self.prompt_taken();
    }

    fn prompt_taken(&mut self) {
        let Some(turn) = &mut self.state.turn else {
            return;
        };
        turn.taken = true;
        if matches!(turn.phase, PromptPhase::Idle(_))
            && let Some(turn) = self.state.turn.take()
            && let PromptPhase::Idle(idle) = turn.phase
        {
            send_reply(turn.ended, idle);
        }
    }

    pub fn can_read(&self) -> bool {
        self.state.turn.is_none() || !self.state.prompt.full()
    }

    /// Applies a session-level report without routing it to a turn.
    pub fn observe(&mut self, notification: UpdateSessionNotification) {
        if self.state.session_id.as_deref() == Some(notification.session_id.0.as_ref()) {
            self.state.apply_report(notification.update);
        }
    }

    pub fn deliver(
        &mut self,
        notification: UpdateSessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        let state = &mut self.state;
        let (report, delivery) = classify(&notification.update);
        match &state.session_id {
            Some(id) if id.as_str() != notification.session_id.0.as_ref() => return true,
            None if report => return state.buffer_opening(notification, frame_bytes),
            None => return true,
            Some(_) => {}
        }
        if state.replaying(&notification.update) {
            return true;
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
        let sighting = state.sight(&notification.update);
        if let SessionUpdate::ToolCallUpdate(update) = &notification.update
            && state.work.tool(update)
        {
            state.dirty = true;
            self.changes.send_replace(());
        }
        let mut signal =
            (state.dirty && report) || matches!(notification.update, SessionUpdate::StateUpdate(_));
        if let SessionUpdate::StateUpdate(update) = &notification.update {
            state.track_prompt(update);
        }
        let queue = match (delivery, state.turn.is_some()) {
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
                sighting,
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
    /// Whether `update` belongs to a history replay, which reaches no turn.
    fn replaying(&mut self, update: &SessionUpdate) -> bool {
        let Some(replay) = &mut self.replay else {
            return false;
        };
        if replay.see(update)
            && let Some(replay) = self.replay.take()
        {
            send_reply(replay.done, replay.ids);
        }
        true
    }

    /// Starts filling a turn from updates buffered while no turn ran. The
    /// caller owns the returned batch and must apply all of it to that turn.
    fn begin(&mut self, begin: Begin) -> BeginTurn {
        if let Begin::Prompt(ended) = begin {
            self.turn = Some(PromptTurn {
                taken: false,
                phase: PromptPhase::Unobserved,
                ended,
            });
            self.turn_usage = None;
            self.accepted = None;
        }
        BeginTurn {
            updates: self.idle.drain(),
            usage: self.usage.as_ref().map(|usage| usage.used),
        }
    }

    /// Keeps a report that arrived before the session was bound, returning
    /// `false` once the buffer overflows.
    fn buffer_opening(&mut self, notification: UpdateSessionNotification, bytes: usize) -> bool {
        self.opening_bytes += bytes;
        if self.opening_bytes > OPENING_BYTES {
            return false;
        }
        self.opening
            .entry(notification.session_id.0.to_string())
            .or_default()
            .push(notification.update);
        true
    }

    /// Readies a batch for publishing: terminal output filled into its
    /// calls, and the harness's foreground state.
    pub(super) fn prepare(&mut self, batch: &mut Batch) {
        self.track_tools(&batch.entries, &mut batch.reopened);
        let lookup = |id: &str| self.terminals.get(id).map(|record| record.snapshot(id));
        for output in &mut batch.entries {
            match output {
                Output::Entry(entry) => {
                    if let Body::Tool(tool) = &mut entry.body {
                        crate::tool::fill_terminals(tool, lookup);
                    }
                }
                Output::ToolPatch(patch) => {
                    let terminals = self
                        .tool_terminals
                        .get(&patch.id)
                        .into_iter()
                        .flatten()
                        .filter_map(|id| lookup(id))
                        .collect();
                    patch.fields.set_terminals(terminals);
                }
            }
        }
        if let Some(live) = &mut batch.live {
            for entry in &mut live.entries {
                if let Body::Tool(tool) = &mut entry.body {
                    crate::tool::fill_terminals(tool, lookup);
                }
            }
        }
        batch.foreground = self.foreground;
    }

    /// Whether a tool report is the session's first for its call, recording
    /// the terminals its content links.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only tool reports name tool calls; other and future kinds are not sightings"
    )]
    fn sight(&mut self, update: &SessionUpdate) -> Sighting {
        let (id, content) = match update {
            SessionUpdate::ToolCallUpdate(update) => (
                &update.tool_call_id,
                match &update.content {
                    MaybeUndefined::Value(content) => content.iter().collect(),
                    MaybeUndefined::Null | MaybeUndefined::Undefined => Vec::new(),
                },
            ),
            SessionUpdate::ToolCallContentChunk(chunk) => {
                (&chunk.tool_call_id, vec![&chunk.content])
            }
            _ => return Sighting::Known,
        };
        let id = id.0.to_string();
        for item in content {
            if let schema::ToolCallContent::Terminal(terminal) = item {
                let linked = self.tool_terminals.entry(id.clone()).or_default();
                let terminal = terminal.terminal_id.0.to_string();
                if !linked.contains(&terminal) {
                    linked.push(terminal);
                }
            }
        }
        if self.seen_tools.insert(id) {
            Sighting::New
        } else {
            Sighting::Known
        }
    }

    /// Ends the prompt's turn at its idle report.
    fn track_prompt(&mut self, update: &StateUpdate) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        match update {
            StateUpdate::Running(_) | StateUpdate::RequiresAction(_) => {
                turn.phase = PromptPhase::Active;
            }
            StateUpdate::Idle(idle) => match (&turn.phase, turn.taken) {
                (PromptPhase::Active | PromptPhase::Unobserved, true) => {
                    if let Some(turn) = self.turn.take() {
                        send_reply(turn.ended, idle.clone());
                    }
                }
                (PromptPhase::Active | PromptPhase::Idle(_), false) => {
                    turn.phase = PromptPhase::Idle(idle.clone());
                }
                (PromptPhase::Unobserved, false) | (PromptPhase::Idle(_), true) => {}
            },
            StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => {}
        }
    }

    fn apply_terminal(&mut self, update: TerminalUpdate) {
        let id = update.terminal_id.0.to_string();
        let record = self.terminals.entry(id.clone()).or_default();
        if let MaybeUndefined::Value(output) = update.output
            && let Some(bytes) = terminal_bytes(&output.data)
        {
            record.output.clear();
            record.truncated = false;
            record.append(&bytes);
        }
        if let MaybeUndefined::Value(status) = update.exit_status {
            let exited = record.exit.is_none();
            record.exit = Some(Exit {
                code: status.exit_code,
                signal: status.signal,
            });
            if exited {
                self.exited.push_back(id);
                if self.exited.len() > EXITED_TERMINALS
                    && let Some(oldest) = self.exited.pop_front()
                {
                    self.terminals.remove(&oldest);
                }
            }
        }
    }

    fn append_terminal(&mut self, chunk: &TerminalOutputChunk) {
        if let Some(bytes) = terminal_bytes(&chunk.data) {
            self.terminals
                .entry(chunk.terminal_id.0.to_string())
                .or_default()
                .append(&bytes);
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
        let session_id = opened.id.clone();
        if let Some(updates) = mem::take(&mut self.opening).remove(&session_id) {
            for update in updates {
                self.apply_report(update);
            }
        }
        self.session_id = Some(session_id);
        if let Some(options) = opened.options {
            self.set_options(options);
        }
        if !opened.commands.is_empty() {
            self.commands = opened.commands.iter().map(command).collect();
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        self.options.clone()
    }

    fn snapshot(&self, meta: &BoundMeta) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id().to_owned(),
            options: self.options(),
            commands: self.commands.clone(),
            images: meta.attachments.images,
            audio: meta.attachments.audio,
            can_fork: meta.can_fork,
            agent_info: meta.agent_info.clone(),
            usage: self.usage.clone(),
            title: self.title.clone(),
            subagents: self.subagents.clone(),
            work: self.work.clone(),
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
                self.commands = update.available_commands.iter().map(command).collect();
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                let before = self.title.clone();
                patch(&mut self.title, update.title);
                return self.title != before;
            }
            SessionUpdate::StateUpdate(update) => {
                let changed = self.work.state(&update);
                self.foreground = match update {
                    StateUpdate::Running(_) => Foreground::Running,
                    StateUpdate::RequiresAction(_) => Foreground::RequiresAction,
                    StateUpdate::Idle(_) => Foreground::Idle,
                    StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => Foreground::Unknown,
                };
                return changed;
            }
            SessionUpdate::TerminalUpdate(update) => {
                let changed = self.work.terminal(&update);
                self.apply_terminal(update);
                return changed;
            }
            SessionUpdate::TerminalOutputChunk(chunk) => {
                self.append_terminal(&chunk);
                return false;
            }
            SessionUpdate::UsageUpdate(update) => {
                if self.turn.is_some() {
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
            MaybeUndefined::Value(cwd) => {
                entry.cwd = Some(cwd.into_inner().to_string_lossy().into_owned());
            }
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
            stop_reason: idle.stop_reason.map(stop_reason),
        },
        StateUpdate::RequiresAction(_) => SubagentState::RequiresAction,
        StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => SubagentState::Unknown,
    }
}

/// How a prompt's turn ended once the harness went idle: a stop on an error
/// is a failure of the accepted prompt.
fn idle_outcome(
    idle: IdleStateUpdate,
    answer: String,
    prose: &str,
    usage: Option<UsageUpdate>,
) -> Result<Outcome> {
    let tokens = idle.usage.map(|usage| *usage);
    match idle.stop_reason {
        Some(schema::StopReason::Error(error)) => {
            let source = error.error.map_or_else(
                || {
                    agent_client_protocol::Error::internal_error()
                        .data("the harness stopped the turn on an error")
                },
                |error| agent_client_protocol::Error::from(*error),
            );
            Err(Error::protocol("session/prompt", source).classify(prose, PromptProgress::Accepted))
        }
        reason => Ok(Outcome {
            answer,
            stop_reason: reason.map_or(StopReason::EndTurn, stop_reason),
            usage: turn_usage(usage, tokens),
        }),
    }
}

/// The stop reason viz records for one the harness reported.
fn stop_reason(reason: schema::StopReason) -> StopReason {
    match reason {
        schema::StopReason::EndTurn => StopReason::EndTurn,
        schema::StopReason::MaxTokens => StopReason::MaxTokens,
        schema::StopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
        schema::StopReason::Refusal => StopReason::Refusal,
        schema::StopReason::Cancelled => StopReason::Cancelled,
        schema::StopReason::Error(_) => StopReason::Error,
        schema::StopReason::Other(other) => StopReason::Other(other.stop_reason),
        _ => StopReason::Other("unknown".to_owned()),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP NoticeSeverity is non-exhaustive; unknown or custom severities map to Info"
)]
fn map_notice(notice: schema::Notice) -> SessionNotice {
    let severity = match notice.severity {
        schema::NoticeSeverity::Warning => NoticeSeverity::Warning,
        schema::NoticeSeverity::Error => NoticeSeverity::Error,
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

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; other commands and inputs carry no hint"
)]
fn command(command: &AvailableCommand) -> SlashCommand {
    let hint = match &command {
        AvailableCommand::Command(command) => match &command.input {
            Some(AvailableCommandInput::Text(input)) => Some(input.hint.clone()),
            _ => None,
        },
        _ => None,
    };
    let source = if command.name().starts_with("mcp:") {
        CommandSource::Mcp
    } else {
        CommandSource::Command
    };
    SlashCommand {
        name: command.name().to_owned(),
        description: command.description().to_owned(),
        hint,
        source,
    }
}

pub struct Batch {
    entries: Vec<Output>,
    live: Option<LiveTurn>,
    reopened: HashSet<String>,
    pub(super) snapshot: Option<SessionSnapshot>,
    accepted: Option<String>,
    foreground: Foreground,
}

struct ActivePrompt<'a> {
    agent: &'a Client,
    id: &'a str,
    settled: bool,
}

/// The inputs for finishing a prompted turn.
struct PromptFinish<'a> {
    result: PromptEnd,
    settled: bool,
    cancelling: bool,
    transcript: &'a Transcript,
    queued: oneshot::Receiver<()>,
}

/// How a prompt's turn ended.
enum PromptEnd {
    /// The harness accepted the prompt and went idle.
    Idle(IdleStateUpdate),
    /// The harness refused the prompt before inserting it.
    Rejected(Error),
    /// The prompt failed before the harness accepted it.
    Unaccepted(Error),
    /// The harness accepted the prompt, then the session failed.
    Lost(Error),
    /// The harness answered a retried prompt with a message it already
    /// held: the prompt ran before, and nothing more comes of it.
    Delivered,
}

/// One prompt to send: its idempotency key and content.
struct Attempt {
    key: String,
    blocks: Vec<ContentBlock>,
}

/// How one prompt of a turn went.
enum Turned {
    /// The turn is over with this outcome, and whether its prompt settled.
    Finished(Result<Outcome>, bool),
    /// The turn goes on to its own prompt: the retried one was delivered
    /// before, or could not be retried.
    Continue,
}

/// The request a prompted turn resolves with.
type PromptResponseFuture = Pin<Box<dyn Future<Output = PromptEnd> + Send>>;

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
struct TurnPublish<'a, 'p, P> {
    transcript: &'a mut Transcript,
    pending: &'a mut Vec<ObservedUpdate>,
    reopened: &'a mut HashSet<String>,
    source: QueueKind,
    cancel: &'a CancellationToken,
    outbox: &'a mut Outbox<'p, P>,
}

impl Drop for ActivePrompt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.agent.try_cancel(self.id);
        }
    }
}

/// How a prompt turn's loop ending ends its prompt, and whether the prompt
/// settled.
fn prompt_ending(ended: Ended) -> (PromptEnd, bool) {
    match ended {
        Ended::Prompt(
            end @ (PromptEnd::Idle(_) | PromptEnd::Rejected(_) | PromptEnd::Delivered),
        ) => (end, true),
        Ended::Prompt(end @ (PromptEnd::Unaccepted(_) | PromptEnd::Lost(_))) => (end, false),
        Ended::Failed(error) => (PromptEnd::Unaccepted(error), false),
        // A prompt turn ends with its prompt.
        Ended::Follow(_) => (
            PromptEnd::Lost(Error::Closed(
                "the prompt turn ended without its prompt".to_owned(),
            )),
            false,
        ),
    }
}

/// How a prompt ends: refused or lost on the way in, or at the idle report
/// once the harness accepted it.
async fn prompt_end(
    accepted: impl Future<Output = Result<Option<PromptResponse>>>,
    idle: oneshot::Receiver<IdleStateUpdate>,
    replayed: Option<HashSet<String>>,
) -> PromptEnd {
    match accepted.await {
        Ok(Some(response))
            if replayed
                .as_ref()
                .is_some_and(|replayed| replayed.contains(response.message_id.0.as_ref())) =>
        {
            PromptEnd::Delivered
        }
        Ok(_) => idle.await.map_or_else(
            |_| {
                PromptEnd::Lost(Error::Closed(
                    "the harness stopped reporting the prompt's turn".to_owned(),
                ))
            },
            PromptEnd::Idle,
        ),
        Err(error @ Error::Protocol { .. }) => PromptEnd::Rejected(error),
        Err(
            error @ (Error::Spawn { .. }
            | Error::MissingPipe(_)
            | Error::Closed(_)
            | Error::FrameTooLarge
            | Error::Json(_)
            | Error::Version(_)
            | Error::Unsupported(_)
            | Error::Path(_)
            | Error::Io { .. }
            | Error::Environment(_)
            | Error::Unavailable(_)
            | Error::Selection(_)
            | Error::InvalidOption(_)
            | Error::Timeout(_)
            | Error::Cancelled
            | Error::Turn(_)
            | Error::CancelTimeout
            | Error::Publish(_)),
        ) => PromptEnd::Unaccepted(error),
    }
}

/// The prompt's end, or never for a followed turn.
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

fn turn_usage(update: Option<UsageUpdate>, tokens: Option<schema::Usage>) -> Option<TurnUsage> {
    if update.is_none() && tokens.is_none() {
        return None;
    }
    Some(TurnUsage {
        context: update.as_ref().map(|update| ContextUsage {
            used: update.used,
            size: update.size,
        }),
        cost: update
            .and_then(|update| match update.cost {
                MaybeUndefined::Value(cost) => Some(cost),
                MaybeUndefined::Null | MaybeUndefined::Undefined => None,
            })
            .and_then(|cost| {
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
    /// A v1 followed turn's quiet deadline passed.
    QuietExpired,
    /// The harness's transport closed during a followed turn.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Wait,
    Publish,
    /// Send `session/cancel` to the harness.
    Cancel,
    Timeout,
    /// End a followed turn.
    End(FollowEnd),
}

/// How a followed turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowEnd {
    /// The harness is no longer busy, or input is waiting and no tools are
    /// open.
    Settled,
    Cancelled,
    /// A v1 harness kept tools open past the quiet inference's limit.
    ToolDeadline,
    TransportLost,
}

/// How a followed turn learns the harness is done.
#[derive(Debug, Clone, Copy)]
pub enum Close {
    /// The harness reports its state: the turn ends once it is not busy.
    Signalled,
    /// A v1 harness reports no state outside a prompt.
    Quiet(Quiet),
}

#[derive(Debug)]
pub struct Turn {
    phase: Phase,
    batch: Option<Instant>,
    /// Present for a followed turn.
    follow: Option<Close>,
}

impl Turn {
    /// A prompt turn, which ends when the harness reports its prompt idle.
    pub fn prompt(now: Instant, has_updates: bool) -> Self {
        Self {
            phase: Phase::Running,
            batch: has_updates.then(|| now + BATCH),
            follow: None,
        }
    }

    /// A turn over output the harness sent on its own.
    pub fn follow(now: Instant, has_updates: bool, close: Close) -> Self {
        Self {
            follow: Some(close),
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

    pub const fn quiet_deadline(&self) -> Option<Instant> {
        match &self.follow {
            Some(Close::Quiet(quiet)) => Some(quiet.deadline()),
            Some(Close::Signalled) | None => None,
        }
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
            Signal::Cancel if self.follow.is_some() => Action::End(FollowEnd::Cancelled),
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
            Signal::QuietExpired => match &self.follow {
                Some(Close::Quiet(quiet)) => match quiet.expired() {
                    Expired::Tools => Action::End(FollowEnd::ToolDeadline),
                    Expired::Quiet => Action::End(FollowEnd::Settled),
                },
                Some(Close::Signalled) | None => Action::Wait,
            },
            Signal::Closed => Action::End(FollowEnd::TransportLost),
        }
    }

    /// Called after every publish with whether any tool call is still open,
    /// including ones from earlier turns that this turn reported on, and
    /// what the harness last said it is doing.
    pub fn after_publish(
        &mut self,
        has_open_tools: bool,
        foreground: Foreground,
        now: Instant,
    ) -> Action {
        let steering = matches!(self.phase, Phase::Steering);
        match &mut self.follow {
            Some(Close::Quiet(quiet)) => {
                quiet.published(has_open_tools, now);
                if steering && !has_open_tools {
                    return Action::End(FollowEnd::Settled);
                }
                Action::Wait
            }
            // Waiting input goes in as a new prompt, which the harness takes
            // while it works.
            Some(Close::Signalled) if steering || !foreground.busy() => {
                Action::End(FollowEnd::Settled)
            }
            None if steering && !has_open_tools => {
                self.cancel(now);
                Action::Cancel
            }
            Some(Close::Signalled) | None => Action::Wait,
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
            update: SessionUpdate::AgentMessageChunk(schema::ContentChunk::new(
                ContentBlock::from("buffered"),
                "message",
            )),
            observed_at: 1,
            sighting: Sighting::Known,
        });
        let (_accepted, queued) = oneshot::channel();
        let (ended, _idle) = oneshot::channel();
        let mut started = StartedPrompt {
            transcript: Transcript::new("turn".to_owned()),
            queued,
            response: Box::pin(async { PromptEnd::Lost(Error::Closed("test".to_owned())) }),
            pending: state.begin(Begin::Prompt(ended)).updates,
        };

        let now = Instant::now();
        let (turn, pending) = started.begin(now);
        assert_eq!(pending.len(), 1);
        assert_eq!(turn.batch_deadline(), Some(now + BATCH));
    }

    /// Pending steering input ends a followed turn only once its tools
    /// close, where a prompt turn would cancel the harness instead; a v2
    /// followed turn yields at once, since the harness takes the input as a
    /// new prompt.
    #[test]
    fn pending_input_yields_after_tools_close() {
        let now = Instant::now();
        let mut quiet = Turn::follow(now, false, Close::Quiet(Quiet::new(now)));
        assert_eq!(quiet.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(
            quiet.after_publish(true, Foreground::Unknown, now),
            Action::Wait
        );
        assert_eq!(
            quiet.after_publish(false, Foreground::Unknown, now),
            Action::End(FollowEnd::Settled)
        );

        let mut signalled = Turn::follow(now, false, Close::Signalled);
        assert_eq!(
            signalled.after_publish(true, Foreground::Running, now),
            Action::Wait
        );
        assert_eq!(signalled.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(
            signalled.after_publish(true, Foreground::Running, now),
            Action::End(FollowEnd::Settled)
        );

        let mut prompt = Turn::prompt(now, false);
        assert_eq!(prompt.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(
            prompt.after_publish(false, Foreground::Running, now),
            Action::Cancel
        );
        assert_eq!(
            Turn::follow(now, false, Close::Signalled).advance(Signal::Cancel, now),
            Action::End(FollowEnd::Cancelled)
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
