//! The bound ACP session handle: lifecycle, native identity, capabilities,
//! options, and the observed session snapshot.

use std::{fmt, sync::Arc, time::Duration};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AgentInfo, ConfigOption, OptionChange, OptionValue, SlashCommand, SubagentInfo, WorkItem,
};

use super::normalizer::{SessionCommand, SessionSink};
use crate::{
    Client, ClientEvents, Error, FrozenPrompt, HarnessConfig, Harnesses, OpenSession, SessionSetup,
    StoredAttachment, Work,
    client::{SessionOrigin, Startup},
    connection::{Connection, UpdateSink},
    error::Result,
    options::{Desired, Selection, model_option, reconcile, thinking_option},
    schema::{
        CancelTerminalRequest, CancelToolCallRequest, ConfigOptionUpdate, SessionInfoUpdate,
        SessionUpdate, UsageUpdate,
    },
};

/// Whether a restored native session still owes fallback system
/// instructions its harness could not take as a system prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackInstructions {
    /// No context-bearing delivery has reached the segment's session yet.
    Owed,
    /// A prior context-bearing delivery already carried them.
    Delivered,
}

/// Inputs for opening a session on a freshly started harness.
#[derive(Debug)]
pub struct SessionLaunch<'a> {
    pub harnesses: &'a Harnesses,
    pub config: &'a HarnessConfig,
    pub setup: SessionSetup,
    pub operation: OpenSession<'a>,
    pub fallback_instructions: FallbackInstructions,
    pub events: ClientEvents,
}

/// Locates the config option a selection applies to.
type OptionFinder = fn(&[ConfigOption]) -> Option<&ConfigOption>;

/// A thread's open ACP session. Dropping it stops the harness.
pub struct Session {
    pub(super) agent: Client,
    changes: watch::Receiver<()>,
    pub(super) updates: watch::Receiver<()>,
    pub(super) id: String,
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
    pub(super) setup: SessionSetup,
}

impl Session {
    /// Starts the harness in `cwd` and opens the thread's session as
    /// `operation` says. `events` receives the harness's requests. A system
    /// prompt the harness cannot take is sent ahead of a new session's first
    /// prompt. A restore the harness cannot do opens a new session, which
    /// [`Self::fell_back`] reports.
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
            fallback_instructions,
            events,
        } = launch;
        let (changes, subscriptions) = watch::channel(());
        let (updates, ready) = watch::channel(());
        let notices = events.notices.clone();
        let agent = Client::start(Startup {
            harnesses,
            config,
            cwd: &setup.cwd,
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
        // A restored session already saw them in its history unless the
        // segment has had no context-bearing delivery yet.
        let instructions = instructions.filter(|_| {
            !matches!(origin, SessionOrigin::Restored)
                || fallback_instructions == FallbackInstructions::Owed
        });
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

    /// Marks the session broken for the turn about to run.
    pub(super) const fn begin_turn(&mut self) {
        self.broken = true;
    }

    /// Clears fallback instructions once a turn carrying them was taken.
    pub(super) fn consume_instructions(&mut self) {
        self.instructions = None;
    }

    /// Records whether the turn that just ended left the session usable.
    pub(super) fn settle_turn(&mut self, settled: bool) {
        self.broken = !settled || self.agent.is_closed();
    }

    /// Records that a prompt reached the harness, through a reported update or
    /// an idle state ending the turn.
    pub(super) const fn note_prompt_activity(&mut self, observed: bool) {
        self.prompted |= observed;
    }

    /// Fallback system instructions still owed to the harness's first prompt.
    #[must_use]
    pub fn pending_instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// Renders `prompt` and its attachments into the frozen blocks this
    /// session can take, reading workspace files and media now.
    ///
    /// # Errors
    /// Returns an error for an invalid attachment path or unreadable input.
    pub async fn render_prompt(
        &self,
        prompt: &viz_protocol::Prompt,
        cwd: &std::path::Path,
        attachments: &[StoredAttachment],
    ) -> Result<FrozenPrompt> {
        FrozenPrompt::render(prompt, cwd, attachments, self.agent.capabilities()).await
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
                .is_some_and(|option| option.value() == OptionValue::Select(model.to_owned()));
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
            .is_none_or(|option| option.value() == *value || !option.accepts(value));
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
            Some(applied) if applied.holds(&wanted) => Ok(applied.id.clone()),
            _ => Err(Error::Selection(format!(
                "{} {value:?}",
                label.to_lowercase()
            ))),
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
