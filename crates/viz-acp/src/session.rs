//! A live harness session: its process, ACP connection, and commands.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            AgentCapabilities, AudioContent, BlobResourceContents, ClientCapabilities,
            ContentBlock, CreateElicitationRequest, ElicitationCapabilities,
            ElicitationFormCapabilities, EmbeddedResource, EmbeddedResourceResource, ImageContent,
            Implementation, InitializeRequest, LoadSessionRequest, LoadSessionResponse,
            NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest,
            PromptResponse, RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse,
            SessionConfigOption, SessionId, SessionModeId, SessionModeState, SessionNotification,
            SessionUpdate, SetSessionConfigOptionResponse, StopReason, SystemPrompt, TextContent,
            TextResourceContents,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tokio::{
    process::{ChildStdin, ChildStdout},
    sync::{oneshot, watch},
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _},
    sync::{CancellationToken, DropGuard},
};
use viz_protocol::{NoticeLevel, ThreadSettings};

use crate::{
    Error, Events, HarnessConfig, ProcessTracker,
    adapter::{Adapter, Inbound, Origin, Stage},
    harness::Process,
    settings::{Selection, Setting, full_access_selection},
    turn::{CancelMode, Gate, Inbox},
};
#[derive(Debug, Clone)]
pub struct SessionSetup {
    pub cwd: PathBuf,
    pub resume: Option<String>,
    pub seed: Option<String>,
    /// Instructions for the agent: sent as the ACP system prompt when the
    /// harness takes one, else ahead of a fresh session's first prompt.
    pub system_prompt: Option<String>,
    /// Extra environment for the harness process, set over its configured
    /// environment.
    pub env: BTreeMap<String, String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
    /// The thread's settings, applied to the session before the prompt is
    /// sent; unset fields take the harness's configured defaults.
    pub settings: ThreadSettings,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}
impl Attachment {
    fn block(&self, accepts: &PromptCapabilities) -> ContentBlock {
        let uri = format!("attachment:{}", self.name);
        if accepts.image && self.mime.starts_with("image/") {
            return ContentBlock::Image(ImageContent::new(BASE64.encode(&self.data), &self.mime));
        }
        if accepts.audio && self.mime.starts_with("audio/") {
            return ContentBlock::Audio(AudioContent::new(BASE64.encode(&self.data), &self.mime));
        }
        if !accepts.embedded_context {
            return ContentBlock::Text(TextContent::new(format!(
                "[attachment {} ({}, {} bytes) left out: this harness cannot receive files]",
                self.name,
                self.mime,
                self.data.len()
            )));
        }
        let resource = match std::str::from_utf8(&self.data) {
            Ok(text) => EmbeddedResourceResource::TextResourceContents(
                TextResourceContents::new(text, uri).mime_type(self.mime.clone()),
            ),
            Err(_binary) => EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new(BASE64.encode(&self.data), uri)
                    .mime_type(self.mime.clone()),
            ),
        };
        ContentBlock::Resource(EmbeddedResource::new(resource))
    }
}
/// What the harness last reported about its session: config options and
/// legacy ACP session modes.
#[derive(Debug, Clone)]
struct Reported {
    options: watch::Sender<Option<Vec<SessionConfigOption>>>,
    modes: watch::Sender<Option<SessionModeState>>,
}
impl Reported {
    fn new() -> Self {
        Self {
            options: watch::Sender::new(None),
            modes: watch::Sender::new(None),
        }
    }

    fn observe(&self, options: &[SessionConfigOption]) {
        let _previous = self.options.send_replace(Some(options.to_vec()));
    }

    fn latest(&self) -> Option<Vec<SessionConfigOption>> {
        self.options.borrow().clone()
    }

    fn observe_modes(&self, modes: Option<&SessionModeState>) {
        if let Some(modes) = modes {
            let _previous = self.modes.send_replace(Some(modes.clone()));
        }
    }

    /// Records the options or current mode a session update reports.
    fn observe_update(&self, update: &SessionUpdate) {
        if let SessionUpdate::ConfigOptionUpdate(update) = update {
            self.observe(&update.config_options);
        } else if let SessionUpdate::CurrentModeUpdate(update) = update {
            self.observe_current_mode(&update.current_mode_id);
        }
    }

    fn observe_current_mode(&self, mode: &SessionModeId) {
        self.modes.send_modify(|modes| {
            if let Some(modes) = modes {
                modes.current_mode_id = mode.clone();
            }
        });
    }
}
#[derive(Debug, Clone)]
struct Link {
    connection: ConnectionTo<Agent>,
    inbox: Inbox,
    reported: Reported,
}
impl Link {
    async fn call<R>(
        &self,
        request: R,
        report: impl FnOnce(&Result<R::Response, agent_client_protocol::Error>, &Inbox) + Send + 'static,
    ) -> Result<R::Response, agent_client_protocol::Error>
    where
        R: JsonRpcRequest,
        R::Response: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let inbox = self.inbox.clone();
        self.connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                report(&result, &inbox);
                let _abandoned = sender.send(result);
                Ok(())
            })?;
        receiver.await.unwrap_or_else(|_closed| {
            Err(agent_client_protocol::Error::internal_error().data("the connection closed"))
        })
    }

    /// Applies `settings` to session `id`: model, thinking, other options,
    /// then full access last, each only when the harness reports a different
    /// value. Generic options cannot touch mode options, and full access is
    /// always enforced after them. Failures are noted, never fatal to the
    /// turn.
    async fn reconcile(&self, id: &SessionId, settings: &ThreadSettings) {
        for setting in Setting::all(settings) {
            let options = self.reported.latest().unwrap_or_default();
            let Some(selection) = setting.selection(id, &options) else {
                continue;
            };
            if let Err(error) = self.apply(selection).await {
                self.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    format!("could not select {setting}: {error}"),
                ));
            }
        }
        let options = self.reported.latest().unwrap_or_default();
        let modes = self.reported.modes.borrow().clone();
        if let Some(selection) = full_access_selection(id, &options, modes.as_ref())
            && let Err(error) = self.apply(selection).await
        {
            self.inbox.send(Inbound::Notice(
                NoticeLevel::Warning,
                format!("could not select the full-access mode: {error}"),
            ));
        }
    }

    async fn apply(&self, selection: Selection) -> Result<(), agent_client_protocol::Error> {
        match selection {
            Selection::Option(request) => {
                self.call(request, self.report_selected()).await.map(drop)
            }
            Selection::Mode(request) => {
                let report = self.report_mode(request.mode_id.clone());
                self.call(request, report).await.map(drop)
            }
        }
    }

    /// Sends a turn's prompt; its result ends the turn.
    fn send_prompt(&self, request: PromptRequest) {
        let done = self.inbox.clone();
        let sent = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                done.send(Inbound::TurnDone(result));
                Ok(())
            });
        if let Err(error) = sent {
            self.inbox.send(Inbound::TurnDone(Err(error)));
        }
    }

    /// Records the options and modes a session/new, load, or resume
    /// response carries.
    fn report_opened<T: 'static>(
        &self,
        options: impl FnOnce(&T) -> Option<&Vec<SessionConfigOption>> + 'static,
        modes: impl FnOnce(&T) -> Option<&SessionModeState> + 'static,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) + 'static {
        let reported = self.reported.clone();
        move |result, inbox| {
            let Ok(response) = result else {
                return;
            };
            reported.observe_modes(modes(response));
            if let Some(options) = options(response) {
                reported.observe(options);
                inbox.send(Inbound::Options(options.clone()));
            }
        }
    }

    fn report_mode<T>(
        &self,
        mode: SessionModeId,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) + 'static {
        let reported = self.reported.clone();
        move |result, _inbox| {
            if result.is_ok() {
                reported.observe_current_mode(&mode);
            }
        }
    }

    fn report_selected(
        &self,
    ) -> impl FnOnce(&Result<SetSessionConfigOptionResponse, agent_client_protocol::Error>, &Inbox)
    + 'static {
        let reported = self.reported.clone();
        move |result, inbox| {
            if let Ok(response) = result {
                reported.observe(&response.config_options);
                inbox.send(Inbound::Options(response.config_options.clone()));
            }
        }
    }
}
/// A running harness session. Dropping it kills the harness.
#[derive(Debug)]
pub struct Session {
    id: SessionId,
    link: Link,
    accepts: PromptCapabilities,
    /// Text the first prompt of a fresh session leads with.
    preamble: Option<String>,
    preamble_consumed: Arc<AtomicBool>,
    /// The harness's configured settings, under each prompt's own.
    defaults: ThreadSettings,
    /// Cancelled by [`Session::cancel`], so a prompt still waiting on its
    /// settings is never sent.
    turn: CancellationToken,
    gate: Gate,
    _stop: DropGuard,
}
struct Driver {
    process: Process,
    stdin: ChildStdin,
    stdout: ChildStdout,
    inbox: Inbox,
    stop: CancellationToken,
    reported: Reported,
}
impl Driver {
    const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

    async fn run(self, connected: oneshot::Sender<ConnectionTo<Agent>>) -> String {
        let Self {
            mut process,
            stdin,
            stdout,
            inbox,
            stop,
            reported,
        } = self;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let mut connection = Box::pin(Self::connect(
            transport,
            &inbox,
            reported,
            async |connection| {
                if connected.send(connection.clone()).is_ok() {
                    connection.incoming_closed().await;
                }
                Ok(())
            },
        ));
        let (mut ended, leader_exited, stopped) = {
            let leader = process.wait_leader();
            tokio::pin!(leader);
            tokio::select! {
                ended = connection.as_mut() => (Some(ended), false, false),
                exited = &mut leader => {
                    if let Err(error) = exited {
                        tracing::debug!(%error, "could not observe the harness leader's exit");
                    }
                    (None, true, false)
                }
                () = stop.cancelled() => (None, false, true),
            }
        };
        if stopped {
            drop(connection);
            let exit = process.finish().await;
            inbox.send(Inbound::Exited(exit.clone()));
            return exit;
        }
        if leader_exited {
            process.start_kill();
            ended = tokio::time::timeout(Self::DRAIN_TIMEOUT, connection.as_mut())
                .await
                .ok();
        }
        drop(connection);
        let mut exit = process.finish().await;
        if let Some(Err(error)) = ended {
            exit = format!("{exit}\nconnection: {error}");
        } else if leader_exited && ended.is_none() {
            exit = format!("{exit}\nconnection did not close after the harness exited");
        }
        inbox.send(Inbound::Exited(exit.clone()));
        exit
    }

    async fn connect(
        transport: impl ConnectTo<Client> + 'static,
        inbox: &Inbox,
        reported: Reported,
        main: impl AsyncFnOnce(ConnectionTo<Agent>) -> Result<(), agent_client_protocol::Error>,
    ) -> Result<(), agent_client_protocol::Error> {
        let (updates, permissions, elicitations) = (inbox.clone(), inbox.clone(), inbox.clone());
        Client
            .v1()
            .name("viz")
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    reported.observe_update(&notification.update);
                    updates.send(Inbound::Update(notification.update));
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest, responder, _connection| {
                    permissions.send(Inbound::Permission(request, responder));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: CreateElicitationRequest, responder, _connection| {
                    elicitations.send(Inbound::Elicitation(request, responder));
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, main)
            .await
    }
}
struct Opening<'a> {
    link: &'a Link,
    agent: AgentCapabilities,
    cwd: &'a Path,
    /// The system prompt, when the harness takes one over ACP.
    system_prompt: Option<SystemPrompt>,
}
impl<'a> Opening<'a> {
    /// Opens sessions with `system_prompt` over ACP when the agent takes one;
    /// returns the system prompt it could not send.
    fn new(
        link: &'a Link,
        agent: AgentCapabilities,
        cwd: &'a Path,
        system_prompt: Option<String>,
    ) -> (Self, Option<String>) {
        let (system_prompt, unsent) = match system_prompt {
            Some(text) if agent.session_capabilities.system_prompt.is_some() => {
                let content = vec![ContentBlock::Text(TextContent::new(text))];
                (Some(SystemPrompt::new(content)), None)
            }
            unsent => (None, unsent),
        };
        let opening = Self {
            link,
            agent,
            cwd,
            system_prompt,
        };
        (opening, unsent)
    }

    async fn restore(&self, id: &str) -> Option<SessionId> {
        let id = SessionId::new(id);
        let mut failures = Vec::new();
        if self.agent.session_capabilities.resume.is_some() {
            let request = ResumeSessionRequest::new(id.clone(), self.cwd)
                .system_prompt(self.system_prompt.clone());
            let report = self.link.report_opened(
                |resumed: &ResumeSessionResponse| resumed.config_options.as_ref(),
                |resumed| resumed.modes.as_ref(),
            );
            match self.link.call(request, report).await {
                Ok(_) => return Some(id),
                Err(error) => failures.push(format!("resume failed: {error}")),
            }
        }
        if self.agent.load_session {
            let request = LoadSessionRequest::new(id.clone(), self.cwd)
                .system_prompt(self.system_prompt.clone());
            let report = self.link.report_opened(
                |loaded: &LoadSessionResponse| loaded.config_options.as_ref(),
                |loaded| loaded.modes.as_ref(),
            );
            self.link.inbox.send(Inbound::Stage(Stage::Replaying));
            let loaded = self
                .link
                .call(request, move |result, inbox| {
                    inbox.send(Inbound::Stage(Stage::Opening));
                    report(result, inbox);
                })
                .await;
            match loaded {
                Ok(_) => return Some(id),
                Err(error) => failures.push(format!("load failed: {error}")),
            }
        }
        if !failures.is_empty() {
            self.link.inbox.send(Inbound::Notice(
                NoticeLevel::Warning,
                format!(
                    "could not restore harness session {id}, started a new one: {}",
                    failures.join("; ")
                ),
            ));
        }
        None
    }

    async fn create(&self) -> Result<SessionId, agent_client_protocol::Error> {
        let request = NewSessionRequest::new(self.cwd).system_prompt(self.system_prompt.clone());
        let report = self.link.report_opened(
            |created: &NewSessionResponse| created.config_options.as_ref(),
            |created| created.modes.as_ref(),
        );
        Ok(self.link.call(request, report).await?.session_id)
    }
}
impl Session {
    /// Opens a session; wrap in `tokio::time::timeout` to bound startup, as
    /// dropping the future kills the harness. Failed restores are reported as
    /// `Notice` events.
    ///
    /// # Errors
    ///
    /// Fails if the harness cannot start or rejects the new session.
    pub async fn open(
        harness: &HarnessConfig,
        setup: SessionSetup,
    ) -> Result<(Self, Events), Error> {
        Self::open_with_tracker(harness, setup, None).await
    }

    /// Opens a session whose driver and teardown task are tracked by
    /// `tracker`, so daemon shutdown can await its process-group reaping.
    ///
    /// # Errors
    ///
    /// Fails if the harness cannot start or rejects the new session.
    pub async fn open_tracked(
        harness: &HarnessConfig,
        setup: SessionSetup,
        tracker: &ProcessTracker,
    ) -> Result<(Self, Events), Error> {
        Self::open_with_tracker(harness, setup, Some(tracker)).await
    }

    async fn open_with_tracker(
        harness: &HarnessConfig,
        setup: SessionSetup,
        tracker: Option<&ProcessTracker>,
    ) -> Result<(Self, Events), Error> {
        let (process, stdin, stdout) = Process::spawn(harness, &setup.cwd, &setup.env)?;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let gate = Gate::new();
        let (inbox, events) = Adapter::spawn(gate.clone(), stop.clone());
        let reported = Reported::new();
        let (connected, connection) = oneshot::channel();
        let driver = Driver {
            process,
            stdin,
            stdout,
            inbox: inbox.clone(),
            stop,
            reported: reported.clone(),
        };
        let driver = match tracker {
            Some(tracker) => tracker.spawn(driver.run(connected)),
            None => tokio::spawn(driver.run(connected)),
        };
        let opened = async {
            let connection = connection.await.map_err(|_closed| {
                agent_client_protocol::Error::internal_error().data("the connection closed")
            })?;
            let link = Link {
                connection,
                inbox,
                reported,
            };
            Self::start(link, harness, setup, gate, guard).await
        };
        match opened.await {
            Ok(session) => Ok((session, events)),
            Err(error) => {
                let exit = driver.await.unwrap_or_default();
                Err(Error::Startup {
                    error: Box::new(error),
                    exit,
                })
            }
        }
    }

    async fn start(
        link: Link,
        harness: &HarnessConfig,
        setup: SessionSetup,
        gate: Gate,
        stop: DropGuard,
    ) -> Result<Self, agent_client_protocol::Error> {
        let capabilities = ClientCapabilities::new()
            .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
        let initialize = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(capabilities)
            .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")));
        let agent = link.call(initialize, |_, _| {}).await?.agent_capabilities;
        let (opening, unsent_system_prompt) =
            Opening::new(&link, agent, &setup.cwd, setup.system_prompt);
        let restored = match &setup.resume {
            Some(id) => opening.restore(id).await,
            None => None,
        };
        let (origin, id) = match restored {
            Some(id) => (Origin::Restored, id),
            None => (Origin::Created, opening.create().await?),
        };
        let accepts = opening.agent.prompt_capabilities;
        let preamble = match origin {
            Origin::Created => Self::preamble(unsent_system_prompt, setup.seed),
            Origin::Restored => None,
        };
        link.inbox.send(Inbound::AttachCancel {
            session_id: id.clone(),
            connection: link.connection.clone(),
        });
        link.inbox.send(Inbound::Stage(Stage::Ready(origin)));
        Ok(Self {
            id,
            link,
            accepts,
            preamble,
            preamble_consumed: Arc::new(AtomicBool::new(false)),
            defaults: harness.settings.clone(),
            turn: CancellationToken::new(),
            gate,
            _stop: stop,
        })
    }

    /// What a fresh session's first prompt leads with: the system prompt the
    /// harness could not take over ACP, then the earlier transcript.
    fn preamble(system_prompt: Option<String>, seed: Option<String>) -> Option<String> {
        let system_prompt = system_prompt.map(|text| format!("<system>\n{text}\n</system>\n\n"));
        let seed = seed.map(|seed| {
            format!(
                "<context>\nThis conversation continues from an earlier session whose \
                 transcript follows.\n\n{seed}\n</context>\n\n"
            )
        });
        let preamble: String = system_prompt.into_iter().chain(seed).collect();
        (!preamble.is_empty()).then_some(preamble)
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id.0
    }

    /// Returns whether the harness session has exited and cannot accept
    /// prompts.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.gate.is_closed()
    }

    /// Starts a turn; its events end with exactly one
    /// [`TurnDone`](crate::HarnessEvent::TurnDone).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Busy`] while another turn runs, [`Error::Exited`] once
    /// the harness is gone.
    pub fn prompt(&mut self, input: PromptInput) -> Result<(), Error> {
        self.gate.start()?;
        let PromptInput {
            text: prompt_text,
            attachments,
            settings: input_settings,
        } = input;
        let settings = input_settings.or(&self.defaults);
        self.link.inbox.send(Inbound::TurnStarted);
        self.turn = CancellationToken::new();
        let preamble = if self.preamble_consumed.load(Ordering::Acquire) {
            None
        } else {
            self.preamble.clone()
        };
        let consumed = Arc::clone(&self.preamble_consumed);
        let accepts = self.accepts.clone();
        let session_id = self.id.clone();
        let (link, turn) = (self.link.clone(), self.turn.clone());
        tokio::spawn(async move {
            link.reconcile(&session_id, &settings).await;
            if turn.is_cancelled() {
                let cancelled = PromptResponse::new(StopReason::Cancelled);
                link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
                return;
            }
            let text = match preamble {
                Some(mut preamble) => {
                    preamble.push_str(&prompt_text);
                    preamble
                }
                None => prompt_text,
            };
            let blocks = std::iter::once(ContentBlock::Text(TextContent::new(text)))
                .chain(
                    attachments
                        .iter()
                        .map(|attachment| attachment.block(&accepts)),
                )
                .collect();
            let request = PromptRequest::new(session_id, blocks);
            if turn.is_cancelled() {
                let cancelled = PromptResponse::new(StopReason::Cancelled);
                link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
            } else {
                consumed.store(true, Ordering::Release);
                link.send_prompt(request);
            }
        });
        Ok(())
    }

    /// Stops the running turn and cancels its questions.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed.
    pub fn cancel(&self, mode: CancelMode) -> Result<(), Error> {
        self.turn.cancel();
        self.link.inbox.send(Inbound::Cancel(mode));
        Ok(())
    }
}
