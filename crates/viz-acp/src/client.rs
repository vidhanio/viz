//! ACP client handle, initialization handshake, and session lifecycle.

#![expect(
    clippy::multiple_inherent_impl,
    reason = "`Client` impls split between `client` and `options`; the connection handle lives here"
)]

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent_client_protocol::{JsonRpcRequest, schema::ProtocolVersion};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use viz_protocol::{AgentInfo, ConfigOption, OptionValue};

use crate::{
    Error, HarnessConfig,
    connection::{Connection, OUTGOING_CAPACITY, UpdateSink},
    error::Result,
    interaction::{ClientEvents, Incoming},
    local_io::Host,
    options::{Capabilities, agent_info, normalize, with_legacy_modes},
    process::{Harnesses, LaunchRequest},
    schema::{
        ArchiveSessionRequest, ArchiveSessionResponse, CloseSessionRequest, CloseSessionResponse,
        ContentBlock, DeleteSessionRequest, DeleteSessionResponse, ForkSessionRequest,
        Implementation, InitialSessionConfigOption, InitializeRequest, LoadSessionRequest,
        LoadSessionResponse, NewSessionRequest, NewSessionResponse, ResumeSessionRequest,
        ResumeSessionResponse, SessionConfigOption, SessionConfigOptionValue, SessionId,
        SessionModeState, SessionOptionsRequest, SessionOptionsResponse,
        SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
        SetSessionModeResponse, SetSessionTitleRequest, SetSessionTitleResponse, SystemPrompt,
        SystemPromptMode, UnarchiveSessionRequest, UnarchiveSessionResponse,
    },
    session::SessionSink,
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// Everything needed to launch one initialized harness client.
pub struct Startup<'a> {
    pub harnesses: &'a Harnesses,
    pub config: &'a HarnessConfig,
    pub cwd: &'a Path,
    /// Extra environment variables for the harness process.
    pub env: &'a [(String, String)],
    pub updates: UpdateSink,
    pub session: Option<Box<SessionSink>>,
    pub events: ClientEvents,
}

/// Inputs shared by new, load, and resume.
#[derive(Clone)]
pub struct SessionSetup {
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub system_prompt: Option<SystemPrompt>,
    pub config_options: Vec<InitialSessionConfigOption>,
}

impl SessionSetup {
    /// Starts with a workspace root and no optional session inputs.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            additional_directories: Vec::new(),
            system_prompt: None,
            config_options: Vec::new(),
        }
    }

    /// Joins a system prompt's text for harnesses that only accept
    /// instructions as prompt text, consuming the prompt.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    pub(crate) fn take_instruction_text(&mut self) -> Option<String> {
        self.system_prompt.take().map(|prompt| {
            prompt
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    // System instructions only take text blocks.
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        })
    }
}

impl fmt::Debug for SessionSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSetup")
            .field("cwd", &self.cwd)
            .field("additional_directories", &self.additional_directories)
            .finish_non_exhaustive()
    }
}

/// How to open a bound session.
#[derive(Debug, Clone, Copy)]
pub enum OpenSession<'a> {
    New,
    /// Reopen session `id`, or open a new one when the harness cannot: the
    /// caller then hands the new session the thread's history.
    Restore {
        id: &'a str,
    },
}

/// A session's initial state.
#[derive(Debug, Clone)]
pub struct OpenedSession {
    pub id: SessionId,
    pub modes: Option<SessionModeState>,
    pub options: Option<Vec<SessionConfigOption>>,
    /// Whether the harness resumed or loaded it, or `New`/`Fallback`.
    pub origin: SessionOrigin,
}

impl OpenedSession {
    /// A session the harness reopened with its own retained history.
    fn restored(
        id: &str,
        modes: Option<SessionModeState>,
        options: Option<Vec<SessionConfigOption>>,
    ) -> Self {
        Self {
            id: SessionId::new(id.to_owned()),
            modes,
            options,
            origin: SessionOrigin::Restored,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SessionOrigin {
    New,
    Restored,
    Fallback,
}

/// A running, initialized ACP harness. Dropping it shuts the process down.
pub struct Client {
    pub(super) connection: Arc<Connection>,
    capabilities: Capabilities,
    agent_info: Option<AgentInfo>,
    label: String,
    stop: CancellationToken,
    dead: CancellationToken,
    _shutdown: DropGuard,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Launches the harness in `cwd` and negotiates ACP v1.
    ///
    /// # Errors
    /// Returns an error when the process cannot start or initialization fails.
    pub async fn start(startup: Startup<'_>) -> Result<Self> {
        let Startup {
            harnesses,
            config,
            cwd,
            env,
            updates,
            session,
            events,
        } = startup;
        let label = config.command.clone();
        let host = Host::new(events.terminals, cwd, harnesses.exits()).await?;
        let (outgoing, lines) = mpsc::channel(OUTGOING_CAPACITY);
        let capabilities = events.capabilities();
        let (connection, actor) =
            Connection::new(outgoing, Incoming::new(events), host, updates, session);
        let connection = Arc::new(connection);
        let stop = CancellationToken::new();
        let shutdown = stop.clone().drop_guard();
        let dead = harnesses
            .launch(LaunchRequest {
                config,
                cwd,
                env,
                actor,
                lines,
                stop: stop.clone(),
            })
            .await?;

        let hello = connection.request(
            InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")).title("viz")),
        );
        let hello = match tokio::time::timeout(INITIALIZE_TIMEOUT, hello).await {
            Ok(Ok(hello)) if hello.protocol_version == ProtocolVersion::V1 => Ok(hello),
            Ok(Ok(hello)) => Err(Error::Version(hello.protocol_version.as_u16())),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(Error::Timeout("initialize".to_owned())),
        };
        if hello.is_err() {
            stop.cancel();
            dead.cancelled().await;
        }
        let hello = hello?;
        let capabilities = Capabilities::from(&hello);
        let agent_info = agent_info(&hello);
        Ok(Self {
            connection,
            capabilities,
            agent_info,
            label,
            stop,
            dead,
            _shutdown: shutdown,
        })
    }

    /// Capability decisions for optional methods and content.
    #[must_use]
    pub const fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// Implementation identity reported during `initialize`, if any.
    #[must_use]
    pub const fn agent_info(&self) -> Option<&AgentInfo> {
        self.agent_info.as_ref()
    }

    /// The harness command, for messages.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether the ACP reader has terminated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.stop.is_cancelled() || self.connection.closed().is_closed()
    }

    pub(super) fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    /// Resolves after stdout has been drained or the connection fails.
    pub fn closed(&self) -> impl Future<Output = String> + Send + 'static {
        self.connection.closed().clone().reason()
    }

    /// Sends a typed ACP request. Dropping the future sends `$/cancel_request`.
    ///
    /// # Errors
    /// Returns transport, protocol, or decoding errors.
    pub async fn request<R: JsonRpcRequest>(&self, request: R) -> Result<R::Response> {
        let method = request.method().to_owned();
        self.with_deadline(method, self.connection.request(request))
            .await
    }

    pub(crate) async fn with_deadline<T>(
        &self,
        operation: String,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if let Ok(result) = tokio::time::timeout(CONTROL_TIMEOUT, work).await {
            result
        } else {
            self.close().await;
            Err(Error::Timeout(operation))
        }
    }

    /// Stops the harness and waits for process and host cleanup.
    pub async fn close(&self) {
        self.stop.cancel();
        self.dead.cancelled().await;
    }

    pub(super) fn prompt_request(
        &self,
        request: crate::schema::PromptRequest,
        queued: oneshot::Sender<()>,
    ) -> impl Future<Output = Result<crate::schema::PromptResponse>> + Send + 'static {
        let connection = Arc::clone(&self.connection);
        async move { connection.prompt(request, queued).await }
    }

    /// Cancels the active turn and pending permission requests for that
    /// session.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel(&self, session: &str) -> Result<()> {
        self.connection.cancel(session).await
    }

    /// Sends `session/cancel` for an arbitrary session ID (such as a
    /// harness-native child subagent) on this active connection.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel_session_id(&self, session_id: &str) -> Result<()> {
        self.connection.cancel(session_id).await
    }

    /// Best-effort synchronous cancellation for `Drop` guards.
    pub fn try_cancel(&self, session: &str) {
        self.connection.try_cancel(session);
    }

    /// Opens a session using the lifecycle decision table in the crate docs.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn open(
        &self,
        setup: &SessionSetup,
        operation: OpenSession<'_>,
    ) -> Result<OpenedSession> {
        let origin = match operation {
            OpenSession::New => SessionOrigin::New,
            OpenSession::Restore { id } => match self.reopen(id, setup).await? {
                Some(opened) => return Ok(opened),
                None => SessionOrigin::Fallback,
            },
        };
        let response = self.new_session(setup).await?;
        Ok(OpenedSession {
            id: response.session_id,
            modes: response.modes,
            options: response.config_options,
            origin,
        })
    }

    /// Resumes or loads an existing session, or returns `None` when the harness
    /// supports neither or no longer has it.
    async fn reopen(&self, id: &str, setup: &SessionSetup) -> Result<Option<OpenedSession>> {
        if self.capabilities().resume {
            match self.resume_session(id, setup).await {
                Ok(response) => {
                    return Ok(Some(OpenedSession::restored(
                        id,
                        response.modes,
                        response.config_options,
                    )));
                }
                Err(error) if error.is_method_missing() || error.is_session_missing() => {}
                Err(error) => return Err(error),
            }
        }
        if self.capabilities().load {
            match self.load_session(id, setup).await {
                Ok(response) => {
                    return Ok(Some(OpenedSession::restored(
                        id,
                        response.modes,
                        response.config_options,
                    )));
                }
                Err(error) if error.is_method_missing() || error.is_session_missing() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Creates a session with the requested workspace and negotiated options.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn new_session(&self, setup: &SessionSetup) -> Result<NewSessionResponse> {
        self.validate_setup(setup)?;
        let request = NewSessionRequest::new(&setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(setup.system_prompt.clone())
            .config_options(setup.config_options.clone());
        self.request(request).await
    }

    /// Loads the session and streams its history through the update sink.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn load_session(
        &self,
        id: &str,
        setup: &SessionSetup,
    ) -> Result<LoadSessionResponse> {
        require(self.capabilities().load, "session/load")?;
        self.validate_setup(setup)?;
        let request = LoadSessionRequest::new(id.to_owned(), &setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(setup.system_prompt.clone())
            .config_options(setup.config_options.clone());
        self.with_deadline("session/load".to_owned(), self.connection.load(request, id))
            .await
    }

    /// Reopens the session without replaying history.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn resume_session(
        &self,
        id: &str,
        setup: &SessionSetup,
    ) -> Result<ResumeSessionResponse> {
        require(self.capabilities().resume, "session/resume")?;
        self.validate_setup(setup)?;
        let request = ResumeSessionRequest::new(id.to_owned(), &setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(setup.system_prompt.clone())
            .config_options(setup.config_options.clone());
        self.request(request).await
    }

    /// Forks an existing session into a new session with the same history.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn fork_session(
        &self,
        session_id: &str,
        setup: &SessionSetup,
    ) -> Result<OpenedSession> {
        require(self.capabilities().fork, "session/fork")?;
        self.validate_setup(setup)?;
        let request = ForkSessionRequest::new(session_id.to_owned(), &setup.cwd)
            .additional_directories(setup.additional_directories.clone())
            .system_prompt(setup.system_prompt.clone())
            .config_options(setup.config_options.clone());
        let response = self.request(request).await?;
        Ok(OpenedSession {
            id: response.session_id,
            modes: response.modes,
            options: response.config_options,
            origin: SessionOrigin::Restored,
        })
    }

    /// Queries prompt-free session options, including legacy mode choices.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn session_options(&self, cwd: &Path) -> Result<Option<SessionOptionsResponse>> {
        if !self.capabilities().options {
            return Ok(None);
        }
        validate_path(cwd)?;
        match self.request(SessionOptionsRequest::new(cwd)).await {
            Ok(response) => Ok(Some(response)),
            Err(error) if error.is_method_missing() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Changes the session's advertised mode.
    ///
    /// # Errors
    /// Returns ACP request errors.
    pub async fn set_mode(&self, session: &str, mode: &str) -> Result<SetSessionModeResponse> {
        self.request(SetSessionModeRequest::new(
            session.to_owned(),
            mode.to_owned(),
        ))
        .await
    }

    /// Sets one typed session config option.
    ///
    /// # Errors
    /// Returns ACP request errors.
    pub async fn set_option(
        &self,
        session: &str,
        id: &str,
        value: &OptionValue,
    ) -> Result<SetSessionConfigOptionResponse> {
        let value = match value {
            OptionValue::Boolean(value) => SessionConfigOptionValue::boolean(*value),
            OptionValue::Select(value) => SessionConfigOptionValue::value_id(value.clone()),
        };
        self.request(SetSessionConfigOptionRequest::new(
            session.to_owned(),
            id.to_owned(),
            value,
        ))
        .await
    }

    /// Sets a native title, or returns `None` so the caller can persist it
    /// locally.
    ///
    /// # Errors
    /// Returns ACP request errors other than method-not-found.
    pub async fn set_title(
        &self,
        session: &str,
        title: &str,
    ) -> Result<Option<SetSessionTitleResponse>> {
        if !self.capabilities().title {
            return Ok(None);
        }
        match self
            .request(SetSessionTitleRequest::new(session.to_owned(), title))
            .await
        {
            Ok(response) => Ok(Some(response)),
            Err(error) if error.is_method_missing() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn validate_setup(&self, setup: &SessionSetup) -> Result<()> {
        let caps = self.capabilities();
        validate_path(&setup.cwd)?;
        require(
            setup.additional_directories.is_empty() || caps.additional_directories,
            "additionalDirectories",
        )?;
        for path in &setup.additional_directories {
            validate_path(path)?;
        }
        if let Some(prompt) = &setup.system_prompt {
            require(caps.system_prompt, "systemPrompt")?;
            require(
                prompt.mode != SystemPromptMode::Override || caps.system_prompt_override,
                "systemPrompt override",
            )?;
        }
        require(
            setup.config_options.is_empty() || caps.options,
            "initial configOptions",
        )?;
        Ok(())
    }

    /// Sends `session/close` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn close_session(&self, id: &str) -> Result<CloseSessionResponse> {
        require(self.capabilities().close, "session/close")?;
        self.request(CloseSessionRequest::new(id.to_owned())).await
    }

    /// Sends `session/delete` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn delete_session(&self, id: &str) -> Result<DeleteSessionResponse> {
        require(self.capabilities().delete, "session/delete")?;
        self.request(DeleteSessionRequest::new(id.to_owned())).await
    }

    /// Sends `session/archive` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn archive_session(&self, id: &str) -> Result<ArchiveSessionResponse> {
        require(self.capabilities().archive, "session/archive")?;
        self.request(ArchiveSessionRequest::new(id.to_owned()))
            .await
    }

    /// Sends `session/unarchive` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn unarchive_session(&self, id: &str) -> Result<UnarchiveSessionResponse> {
        require(self.capabilities().archive, "session/unarchive")?;
        self.request(UnarchiveSessionRequest::new(id.to_owned()))
            .await
    }
}

/// Result of a native `session/fork` call on a disposable harness process.
#[derive(Debug, Clone)]
pub struct ForkedSession {
    pub session_id: String,
    pub options: Vec<ConfigOption>,
    pub attachments: viz_protocol::AttachmentCapabilities,
    pub can_fork: bool,
    pub agent_info: Option<AgentInfo>,
}

/// Attempts a native `session/fork` in a disposable harness process.
///
/// Returns `Ok(None)` when the harness does not advertise `session/fork`,
/// rejects it with method-not-found, or no longer recognizes `session_id`.
///
/// # Errors
/// Returns startup, timeout, or non-fallback ACP errors.
pub async fn fork_session(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    session_id: &str,
    mut setup: SessionSetup,
    env: &[(String, String)],
) -> Result<Option<ForkedSession>> {
    let startup = Startup {
        harnesses,
        config,
        cwd: &setup.cwd,
        env,
        updates: UpdateSink::Ignore,
        session: None,
        events: ClientEvents::default(),
    };
    let agent = Client::start(startup).await?;
    let caps = agent.capabilities().clone();
    let result = if caps.fork {
        if !caps.additional_directories {
            setup.additional_directories.clear();
        }
        if !caps.system_prompt {
            setup.system_prompt = None;
        }
        match agent.fork_session(session_id, &setup).await {
            Ok(opened) => Ok(Some(ForkedSession {
                session_id: opened.id.0.to_string(),
                options: with_legacy_modes(
                    opened.options.map_or_else(Vec::new, normalize),
                    opened.modes.as_ref(),
                ),
                attachments: viz_protocol::AttachmentCapabilities {
                    images: caps.image,
                    audio: caps.audio,
                },
                can_fork: caps.fork,
                agent_info: agent.agent_info().cloned(),
            })),
            Err(error) if error.is_method_missing() || error.is_session_missing() => Ok(None),
            Err(error) => Err(error),
        }
    } else {
        Ok(None)
    };
    agent.close().await;
    result
}

/// Inputs for one disposable harness operation.
pub struct Disposable<'a> {
    pub harnesses: &'a Harnesses,
    pub config: &'a HarnessConfig,
    pub cwd: &'a Path,
    pub timeout: Duration,
    pub updates: UpdateSink,
}

impl Disposable<'_> {
    /// Runs one disposable harness operation within a shared startup and RPC
    /// budget.
    pub async fn run<T>(self, work: impl AsyncFnOnce(&Client) -> Result<T>) -> Result<T> {
        let Disposable {
            harnesses,
            config,
            cwd,
            timeout,
            updates,
        } = self;
        let deadline = tokio::time::Instant::now() + timeout;
        let timed_out = || Error::Timeout(format!("{} disposable operation", config.command));
        let startup = Startup {
            harnesses,
            config,
            cwd,
            env: &[],
            updates,
            session: None,
            events: ClientEvents::default(),
        };
        let agent = tokio::time::timeout_at(deadline, Client::start(startup))
            .await
            .map_err(|_error| timed_out())??;
        let result = tokio::time::timeout_at(deadline, work(&agent)).await;
        agent.close().await;
        result.map_err(|_error| timed_out())?
    }
}

const fn require(supported: bool, capability: &'static str) -> Result<()> {
    if supported {
        Ok(())
    } else {
        Err(Error::Unsupported(capability))
    }
}

fn validate_path(path: &Path) -> Result<()> {
    if path.is_absolute() && path.to_str().is_some() {
        Ok(())
    } else {
        Err(Error::Path(path.to_owned()))
    }
}
