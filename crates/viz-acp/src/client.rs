//! ACP client handle, version negotiation, and session lifecycle.
//!
//! A client offers v2 at `initialize` and runs the connection in whichever
//! version the harness answers with. Session requests take the core's v2
//! shapes; a v1 connection goes through [`crate::v1`].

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
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use viz_protocol::{AgentInfo, ConfigOption, OptionValue};

use crate::{
    Error, HarnessConfig,
    connection::{Connection, OUTGOING_CAPACITY, Protocol, UpdateSink},
    error::Result,
    interaction::{ClientEvents, Incoming},
    local_io::Host,
    options::{Capabilities, normalize},
    process::{Harnesses, LaunchRequest},
    schema::{
        ArchiveSessionRequest, AvailableCommand, CloseSessionRequest, ContentBlock,
        DeleteSessionRequest, EnvVariable, ForkSessionRequest, Implementation, InitializeRequest,
        InitializeResponse, McpServer, McpServerStdio, NewSessionRequest, PromptRequest,
        PromptResponse, ResumeSessionRequest, SessionConfigOption, SessionConfigOptionValue,
        SessionOptionsRequest, SetSessionConfigOptionRequest, SetSessionTitleRequest, SystemPrompt,
        UnarchiveSessionRequest,
    },
    session::SessionSink,
    v1,
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// Everything needed to launch one initialized harness client.
pub struct Startup<'a> {
    pub harnesses: &'a Harnesses,
    pub config: &'a HarnessConfig,
    pub cwd: &'a Path,
    pub updates: UpdateSink,
    pub session: Option<Box<SessionSink>>,
    pub events: ClientEvents,
}

/// Inputs shared by new, restored, and forked sessions.
#[derive(Clone)]
pub struct SessionSetup {
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    /// Text appended to the harness's own system instructions.
    pub instructions: Option<String>,
    /// viz's MCP server for the session's thread.
    pub tools: Option<ToolServer>,
}

/// viz's MCP server for one thread, which the harness runs as a stdio
/// subprocess named `viz`.
#[derive(Clone)]
pub struct ToolServer {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Holds the thread's binding, so it stays out of argv and logs.
    pub env: Vec<(String, String)>,
}

impl ToolServer {
    pub(crate) const NAME: &str = "viz";
}

/// Leaves out `env`, which holds the binding.
impl fmt::Debug for ToolServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolServer")
            .field("command", &self.command)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

impl SessionSetup {
    /// Starts with a workspace root and no optional session inputs.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            additional_directories: Vec::new(),
            instructions: None,
            tools: None,
        }
    }

    /// The instructions as a v2 system prompt.
    /// Drops what the harness cannot take, returning the instructions it
    /// cannot take as a system prompt, to send ahead of the first prompt.
    pub(crate) fn fit(&mut self, capabilities: &Capabilities) -> Option<String> {
        if !capabilities.additional_directories {
            self.additional_directories.clear();
        }
        if !capabilities.mcp_stdio && self.tools.take().is_some() {
            tracing::warn!("the harness runs no stdio MCP servers, so its thread has no viz tools");
        }
        if capabilities.system_prompt {
            None
        } else {
            self.instructions.take()
        }
    }

    pub(crate) fn system_prompt(&self) -> Option<SystemPrompt> {
        self.instructions
            .as_ref()
            .map(|text| SystemPrompt::new(vec![ContentBlock::from(text.clone())]))
    }

    pub(crate) fn mcp_servers(&self) -> Vec<McpServer> {
        self.tools
            .iter()
            .map(|tools| {
                McpServer::Stdio(
                    McpServerStdio::new(ToolServer::NAME, &tools.command)
                        .args(tools.args.clone())
                        .env(
                            tools
                                .env
                                .iter()
                                .map(|(name, value)| EnvVariable::new(name, value))
                                .collect(),
                        ),
                )
            })
            .collect()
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
    pub id: String,
    /// The options the harness reported on opening, if it reported any.
    pub options: Option<Vec<SessionConfigOption>>,
    pub commands: Vec<AvailableCommand>,
    /// Whether the harness resumed or loaded it, or `New`/`Fallback`.
    pub origin: SessionOrigin,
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
    protocol: Protocol,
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
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

/// What `initialize` settled.
struct Initialized {
    protocol: Protocol,
    capabilities: Capabilities,
    agent_info: Option<AgentInfo>,
}

impl Client {
    /// Launches the harness in `cwd` and negotiates the ACP version.
    ///
    /// # Errors
    /// Returns an error when the process cannot start or initialization fails.
    pub async fn start(startup: Startup<'_>) -> Result<Self> {
        let Startup {
            harnesses,
            config,
            cwd,
            updates,
            session,
            events,
        } = startup;
        let label = config.command.clone();
        let host = Host::new(events.terminals, cwd, harnesses.exits()).await?;
        let (outgoing, lines) = mpsc::channel(OUTGOING_CAPACITY);
        let v2 = InitializeRequest::new(
            ProtocolVersion::V2,
            Implementation::new("viz", env!("CARGO_PKG_VERSION")).title("viz".to_owned()),
        )
        .capabilities(events.capabilities());
        let v1 = v1::initialize(&events);
        let (connection, actor) =
            Connection::new(outgoing, Incoming::new(events), host, updates, session);
        let connection = Arc::new(connection);
        let stop = CancellationToken::new();
        let shutdown = stop.clone().drop_guard();
        let dead = harnesses
            .launch(LaunchRequest {
                config,
                cwd,
                actor,
                lines,
                stop: stop.clone(),
            })
            .await?;
        let initialized = tokio::time::timeout(INITIALIZE_TIMEOUT, negotiate(&connection, &v2, v1))
            .await
            .unwrap_or_else(|_| Err(Error::Timeout("initialize".to_owned())));
        let initialized = match initialized {
            Ok(initialized) => initialized,
            Err(error) => {
                stop.cancel();
                dead.cancelled().await;
                return Err(error);
            }
        };
        Ok(Self {
            connection,
            protocol: initialized.protocol,
            capabilities: initialized.capabilities,
            agent_info: initialized.agent_info,
            label,
            stop,
            dead,
            _shutdown: shutdown,
        })
    }

    /// The ACP version this connection runs.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        self.protocol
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

    /// Sends a prompt, resolving once the harness accepts it: v2 answers
    /// with the inserted message, and a v1 prompt counts once written, since
    /// its answer ends the turn. `queued` fires once the prompt is written.
    pub(super) fn prompt_request(
        &self,
        request: PromptRequest,
        queued: oneshot::Sender<()>,
    ) -> impl Future<Output = Result<Option<PromptResponse>>> + Send + 'static {
        let connection = Arc::clone(&self.connection);
        let protocol = self.protocol;
        async move {
            match protocol {
                Protocol::V2 => connection.prompt(request, queued).await.map(Some),
                Protocol::V1 => {
                    let request = v1::prompt(&request)?;
                    let written = connection.v1_prompt(request).await;
                    if written.is_ok() && queued.send(()).is_err() {
                        tracing::trace!("prompt caller stopped waiting");
                    }
                    written.map(|()| None)
                }
            }
        }
    }

    /// Cancels the active turn and pending permission requests for that
    /// session.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel(&self, session: &str) -> Result<()> {
        self.connection.cancel(session).await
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
        self.validate_setup(setup)?;
        match self.protocol {
            Protocol::V1 => v1::open(self, setup, operation).await,
            Protocol::V2 => {
                let origin = match operation {
                    OpenSession::New => SessionOrigin::New,
                    OpenSession::Restore { id } => {
                        let request = ResumeSessionRequest::new(id.to_owned(), &setup.cwd)
                            .additional_directories(setup.additional_directories.clone())
                            .system_prompt(setup.system_prompt())
                            .mcp_servers(setup.mcp_servers());
                        match self.request(request).await {
                            Ok(response) => {
                                return Ok(OpenedSession {
                                    id: id.to_owned(),
                                    options: Some(response.config_options),
                                    commands: response.available_commands,
                                    origin: SessionOrigin::Restored,
                                });
                            }
                            Err(error) if error.is_session_missing() => SessionOrigin::Fallback,
                            Err(error) => return Err(error),
                        }
                    }
                };
                let request = NewSessionRequest::new(&setup.cwd)
                    .additional_directories(setup.additional_directories.clone())
                    .system_prompt(setup.system_prompt())
                    .mcp_servers(setup.mcp_servers());
                let response = self.request(request).await?;
                Ok(OpenedSession {
                    id: response.session_id.0.to_string(),
                    options: Some(response.config_options),
                    commands: response.available_commands,
                    origin,
                })
            }
        }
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
        match self.protocol {
            Protocol::V1 => v1::fork(self, session_id, setup).await,
            Protocol::V2 => {
                let request = ForkSessionRequest::new(session_id.to_owned(), &setup.cwd)
                    .additional_directories(setup.additional_directories.clone())
                    .system_prompt(setup.system_prompt())
                    .mcp_servers(setup.mcp_servers());
                let response = self.request(request).await?;
                Ok(OpenedSession {
                    id: response.session_id.0.to_string(),
                    options: Some(response.config_options),
                    commands: response.available_commands,
                    origin: SessionOrigin::Restored,
                })
            }
        }
    }

    /// Queries prompt-free session options.
    ///
    /// # Errors
    /// Returns capability, path, or ACP request errors.
    pub async fn session_options(&self, cwd: &Path) -> Result<Option<Vec<SessionConfigOption>>> {
        if !self.capabilities().options {
            return Ok(None);
        }
        validate_path(cwd)?;
        let options = match self.protocol {
            Protocol::V1 => v1::session_options(self, cwd).await,
            Protocol::V2 => self
                .request(SessionOptionsRequest::new(cwd))
                .await
                .map(|response| Some(response.config_options)),
        };
        match options {
            Err(error) if error.is_method_missing() => Ok(None),
            options => options,
        }
    }

    /// Sets one typed session config option, returning the option list it
    /// leaves.
    ///
    /// # Errors
    /// Returns ACP request errors.
    pub async fn set_option(
        &self,
        session: &str,
        id: &str,
        value: &OptionValue,
    ) -> Result<Vec<SessionConfigOption>> {
        match self.protocol {
            Protocol::V1 => v1::set_option(self, session, id, value).await,
            Protocol::V2 => {
                let value = match value {
                    OptionValue::Boolean(value) => SessionConfigOptionValue::boolean(*value),
                    OptionValue::Select(value) => SessionConfigOptionValue::id(value.clone()),
                };
                self.request(SetSessionConfigOptionRequest::new(
                    session.to_owned(),
                    id.to_owned(),
                    value,
                ))
                .await
                .map(|response| response.config_options)
            }
        }
    }

    /// Sets a native title, or returns `None` so the caller can persist it
    /// locally.
    ///
    /// # Errors
    /// Returns ACP request errors other than method-not-found.
    pub async fn set_title(&self, session: &str, title: &str) -> Result<Option<String>> {
        if !self.capabilities().title {
            return Ok(None);
        }
        let titled = match self.protocol {
            Protocol::V1 => self
                .request(v1::wire::SetSessionTitleRequest::new(
                    session.to_owned(),
                    title,
                ))
                .await
                .map(|response| response.title),
            Protocol::V2 => self
                .request(SetSessionTitleRequest::new(session.to_owned(), title))
                .await
                .map(|response| response.title),
        };
        match titled {
            Ok(title) => Ok(Some(title)),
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
        require(
            setup.instructions.is_none() || caps.system_prompt,
            "systemPrompt",
        )?;
        Ok(())
    }

    /// Sends `session/close` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn close_session(&self, id: &str) -> Result<()> {
        require(self.capabilities().close, "session/close")?;
        match self.protocol {
            Protocol::V1 => self
                .request(v1::wire::CloseSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
            Protocol::V2 => self
                .request(CloseSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
        }
    }

    /// Sends `session/delete` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn delete_session(&self, id: &str) -> Result<()> {
        require(self.capabilities().delete, "session/delete")?;
        match self.protocol {
            Protocol::V1 => self
                .request(v1::wire::DeleteSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
            Protocol::V2 => self
                .request(DeleteSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
        }
    }

    /// Sends `session/archive` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn archive_session(&self, id: &str) -> Result<()> {
        require(self.capabilities().archive, "session/archive")?;
        match self.protocol {
            Protocol::V1 => self
                .request(v1::wire::ArchiveSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
            Protocol::V2 => self
                .request(ArchiveSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
        }
    }

    /// Sends `session/unarchive` to the bound harness.
    ///
    /// # Errors
    /// Returns capability or ACP request errors.
    pub async fn unarchive_session(&self, id: &str) -> Result<()> {
        require(self.capabilities().archive, "session/unarchive")?;
        match self.protocol {
            Protocol::V1 => self
                .request(v1::wire::UnarchiveSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
            Protocol::V2 => self
                .request(UnarchiveSessionRequest::new(id.to_owned()))
                .await
                .map(drop),
        }
    }
}

/// Offers v2, falling back to v1 when the harness answers with v1 or
/// rejects the v2 request. v1 reads its capabilities from fields v2 renamed,
/// so a v1 harness gets a second, v1-shaped `initialize`.
async fn negotiate(
    connection: &Connection,
    v2: &InitializeRequest,
    v1: v1::wire::InitializeRequest,
) -> Result<Initialized> {
    let answered = connection.initialize(serde_json::to_value(v2)?).await;
    let version = match &answered {
        Ok(value) => value.get("protocolVersion").and_then(Value::as_u64),
        Err(Error::Protocol { .. }) => Some(1),
        Err(_) => None,
    };
    match version {
        Some(2) => {
            let response: InitializeResponse = serde_json::from_value(answered?)?;
            connection.negotiated(Protocol::V2);
            Ok(Initialized {
                protocol: Protocol::V2,
                capabilities: Capabilities::v2(&response),
                agent_info: Some(AgentInfo {
                    name: response.info.name.clone(),
                    version: response.info.version.clone(),
                    title: response.info.title.clone(),
                }),
            })
        }
        Some(1) => {
            connection.negotiated(Protocol::V1);
            let response = connection.request(v1).await?;
            if response.protocol_version != ProtocolVersion::V1 {
                return Err(Error::Version(response.protocol_version.as_u16()));
            }
            Ok(Initialized {
                protocol: Protocol::V1,
                capabilities: v1::capabilities(&response),
                agent_info: v1::agent_info(&response),
            })
        }
        Some(other) => Err(Error::Version(u16::try_from(other).unwrap_or(u16::MAX))),
        None => Err(answered.err().unwrap_or_else(|| {
            Error::protocol(
                "initialize",
                agent_client_protocol::Error::invalid_params().data("missing protocolVersion"),
            )
        })),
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
) -> Result<Option<ForkedSession>> {
    let startup = Startup {
        harnesses,
        config,
        cwd: &setup.cwd,
        updates: UpdateSink::Ignore,
        session: None,
        events: ClientEvents::default(),
    };
    let agent = Client::start(startup).await?;
    let caps = agent.capabilities().clone();
    let result = if caps.fork {
        // The fork answers no prompt here, so instructions the harness cannot
        // take as a system prompt have nowhere to go.
        drop(setup.fit(&caps));
        match agent.fork_session(session_id, &setup).await {
            Ok(opened) => Ok(Some(ForkedSession {
                session_id: opened.id,
                options: opened.options.map_or_else(Vec::new, normalize),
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
