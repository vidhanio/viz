//! A live harness session: its process, ACP connection, and commands.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Responder,
        schema::{
            AgentCapabilities, AudioContent, BlobResourceContents, CancelNotification,
            ClientCapabilities, ContentBlock, CreateElicitationRequest, ElicitationCapabilities,
            ElicitationFormCapabilities, EmbeddedResource, EmbeddedResourceResource, ImageContent,
            Implementation, InitializeRequest, LoadSessionRequest, McpServer, MessageMcpRequest,
            MessageMcpResponse, NewSessionRequest, PromptCapabilities, PromptRequest,
            RequestPermissionRequest, ResumeSessionRequest, SessionConfigKind, SessionConfigOption,
            SessionConfigOptionCategory, SessionId, SessionNotification,
            SetSessionConfigOptionRequest, TextContent, TextResourceContents,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tokio::{
    process::{ChildStdin, ChildStdout},
    sync::{Semaphore, oneshot},
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _},
    sync::{CancellationToken, DropGuard},
};
use viz_protocol::{NoticeLevel, OptionValue};

use crate::{
    Error, Events, HarnessConfig, McpTools,
    adapter::{Adapter, Inbound, Inbox},
    harness::Process,
};

/// What a session opens with.
#[derive(Debug, Clone)]
pub struct SessionSetup {
    /// Absolute working directory.
    pub cwd: PathBuf,
    /// Native session to restore, if the thread has one.
    pub resume: Option<String>,
    /// The thread's transcript as plain text. If no native session could be
    /// restored, it is given to the harness with the first prompt.
    pub seed: Option<String>,
    /// Model to select, overriding the harness's configured default.
    pub model: Option<String>,
    /// Option values to select, by option id, applied after the model.
    pub options: BTreeMap<String, OptionValue>,
    /// viz's MCP tools, offered to the harness.
    pub tools: Option<McpTools>,
}

/// One prompt: text and attached files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInput {
    /// Prompt text.
    pub text: String,
    /// Attached files.
    pub attachments: Vec<Attachment>,
}

/// A file attached to a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Original file name.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    /// File contents.
    pub data: Vec<u8>,
}

impl Attachment {
    /// The attachment as the harness can take it: an image or audio block,
    /// an embedded resource, or a note that it was left out.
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

/// An option value to select when a session opens.
#[derive(Debug)]
struct Desired {
    /// The option's id, or the category naming it when the id is unknown.
    target: Result<String, SessionConfigOptionCategory>,
    value: OptionValue,
}

impl Desired {
    /// Selects `value` for the option in `category`.
    const fn category(category: SessionConfigOptionCategory, value: String) -> Self {
        Self {
            target: Err(category),
            value: OptionValue::Select(value),
        }
    }

    /// The option this targets in `options`, unless it already has the value.
    fn pending<'a>(&self, options: &'a [SessionConfigOption]) -> Option<&'a SessionConfigOption> {
        let option = options.iter().find(|option| match &self.target {
            Ok(id) => option.id.0.as_ref() == id,
            Err(category) => option.category.as_ref() == Some(category),
        })?;
        let current = match (&option.kind, &self.value) {
            (SessionConfigKind::Select(select), OptionValue::Select(value)) => {
                select.current_value.0.as_ref() == value
            }
            (SessionConfigKind::Boolean(boolean), OptionValue::Boolean(value)) => {
                boolean.current_value == *value
            }
            _ => false,
        };
        (!current).then_some(option)
    }
}

/// A running harness session. Dropping it kills the harness.
///
/// Commands are sent from the owner; everything the harness reports arrives
/// on the [`Events`] stream returned by [`Session::open`].
#[derive(Debug)]
pub struct Session {
    id: SessionId,
    connection: ConnectionTo<Agent>,
    accepts: PromptCapabilities,
    inbox: Inbox,
    /// Transcript for the first prompt of a session that was not restored.
    seed: Option<String>,
    /// Held by the running turn.
    turn: Arc<Semaphore>,
    _stop: DropGuard,
}

/// The harness process and everything its connection task serves.
struct Driver {
    process: Process,
    stdin: ChildStdin,
    stdout: ChildStdout,
    inbox: Inbox,
    stop: CancellationToken,
    tools: Option<McpTools>,
}

impl Driver {
    /// Runs the ACP connection until the harness exits or the session is
    /// dropped, then kills the process group and describes how it ended.
    async fn run(self, connected: oneshot::Sender<ConnectionTo<Agent>>) -> String {
        let Self {
            process,
            stdin,
            stdout,
            inbox,
            stop,
            tools,
        } = self;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let result = Self::connect(transport, &inbox, tools, async |connection| {
            if connected.send(connection.clone()).is_ok() {
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = connection.incoming_closed() => {}
                }
            }
            Ok(())
        })
        .await;
        let mut exit = process.finish().await;
        if let Err(error) = result {
            exit = format!("{exit}\nconnection: {error}");
        }
        if !stop.is_cancelled() {
            inbox.send(Inbound::Exited(exit.clone()));
        }
        exit
    }

    /// Connects as an ACP client: updates and questions go to the adapter,
    /// MCP messages to `tools`.
    async fn connect(
        transport: impl ConnectTo<Client> + 'static,
        inbox: &Inbox,
        tools: Option<McpTools>,
        main: impl AsyncFnOnce(ConnectionTo<Agent>) -> Result<(), agent_client_protocol::Error>,
    ) -> Result<(), agent_client_protocol::Error> {
        let (updates, permissions, elicitations) = (inbox.clone(), inbox.clone(), inbox.clone());
        Client
            .v1()
            .name("viz")
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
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
            .on_receive_request(
                async move |request: MessageMcpRequest,
                            responder: Responder<MessageMcpResponse>,
                            connection| {
                    let Some(tools) = tools.clone() else {
                        let error = agent_client_protocol::Error::method_not_found();
                        return responder.respond_with_error(error);
                    };
                    connection.spawn(async move { responder.respond(tools.serve(request).await) })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, main)
            .await
    }
}

/// A session being opened on an initialized connection.
struct Opening<'a> {
    connection: &'a ConnectionTo<Agent>,
    inbox: &'a Inbox,
    agent: AgentCapabilities,
    cwd: &'a Path,
    mcp_servers: Vec<McpServer>,
}

/// A session's id and its options as its setup response reported them.
type Opened = (SessionId, Option<Vec<SessionConfigOption>>);

impl Opening<'_> {
    /// Restores session `id` with `session/resume`, else `session/load` with
    /// its replay muted. Returns `None` when the harness cannot restore it.
    async fn restore(&self, id: &str) -> Option<Opened> {
        let id = SessionId::new(id);
        let mcp_servers = self.mcp_servers.clone();
        let restored = if self.agent.session_capabilities.resume.is_some() {
            let request = ResumeSessionRequest::new(id.clone(), self.cwd).mcp_servers(mcp_servers);
            let resumed = self.connection.send_request(request).block_task().await;
            resumed.map(|resumed| resumed.config_options)
        } else if self.agent.load_session {
            let request = LoadSessionRequest::new(id.clone(), self.cwd).mcp_servers(mcp_servers);
            self.inbox.send(Inbound::Replaying(true));
            let loaded = self.connection.send_request(request).block_task().await;
            self.inbox.send(Inbound::Replaying(false));
            loaded.map(|loaded| loaded.config_options)
        } else {
            return None;
        };
        match restored {
            Ok(options) => Some((id, options)),
            Err(error) => {
                self.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    format!("could not restore harness session {id}, started a new one: {error}"),
                ));
                None
            }
        }
    }

    async fn create(&self) -> Result<Opened, agent_client_protocol::Error> {
        let request = NewSessionRequest::new(self.cwd).mcp_servers(self.mcp_servers.clone());
        let created = self.connection.send_request(request).block_task().await?;
        Ok((created.session_id, created.config_options))
    }

    /// Selects each desired value the session does not already have, in
    /// order, since one option's choices can depend on another's value.
    async fn select(
        &self,
        id: &SessionId,
        mut options: Vec<SessionConfigOption>,
        desired: impl IntoIterator<Item = Desired>,
    ) {
        self.inbox.send(Inbound::Options(options.clone()));
        for desired in desired {
            let Some(option) = desired.pending(&options) else {
                continue;
            };
            let name = option.name.clone();
            let request = SetSessionConfigOptionRequest::new(
                id.clone(),
                option.id.clone(),
                Session::value(&desired.value),
            );
            match self.connection.send_request(request).block_task().await {
                Ok(response) => {
                    options = response.config_options;
                    self.inbox.send(Inbound::Options(options.clone()));
                }
                Err(error) => self.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    format!("could not set {name}: {error}"),
                )),
            }
        }
    }
}

impl Session {
    /// Starts `harness` and opens a session: restores `setup.resume` when the
    /// harness can, otherwise creates one, then selects the desired options.
    ///
    /// # Errors
    ///
    /// Returns an error if the harness cannot be started or rejects the new
    /// session. A failed restore or option selection is reported as a
    /// [`Notice`](crate::HarnessEvent::Notice) instead.
    pub async fn open(
        harness: &HarnessConfig,
        setup: SessionSetup,
    ) -> Result<(Self, Events), Error> {
        let (process, stdin, stdout) = harness.spawn(&setup.cwd)?;
        let (inbox, events) = Adapter::spawn();
        let stop = CancellationToken::new();
        let (connected, connection) = oneshot::channel();
        let driver = Driver {
            process,
            stdin,
            stdout,
            inbox: inbox.clone(),
            stop: stop.clone(),
            tools: setup.tools.clone(),
        };
        let driver = tokio::spawn(driver.run(connected));
        let opened = async {
            let connection = connection.await.map_err(|_closed| {
                agent_client_protocol::Error::internal_error().data("the connection closed")
            })?;
            Self::start(connection, inbox, harness, setup, stop.clone().drop_guard()).await
        };
        match opened.await {
            Ok(session) => Ok((session, events)),
            Err(error) => {
                stop.cancel();
                let exit = driver.await.unwrap_or_default();
                Err(Error::Startup {
                    error: Box::new(error),
                    exit,
                })
            }
        }
    }

    /// Initializes the connection, opens the session, and selects options.
    /// The session owns `stop`, so dropping it ends the harness.
    async fn start(
        connection: ConnectionTo<Agent>,
        inbox: Inbox,
        harness: &HarnessConfig,
        setup: SessionSetup,
        stop: DropGuard,
    ) -> Result<Self, agent_client_protocol::Error> {
        let capabilities = ClientCapabilities::new()
            .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
        let initialize = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(capabilities)
            .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")));
        let agent = connection
            .send_request(initialize)
            .block_task()
            .await?
            .agent_capabilities;
        let opening = Opening {
            connection: &connection,
            inbox: &inbox,
            mcp_servers: (setup.tools.iter())
                .map(|tools| tools.declare(agent.mcp_capabilities.acp))
                .collect(),
            agent,
            cwd: &setup.cwd,
        };
        let restored = match &setup.resume {
            Some(id) => opening.restore(id).await,
            None => None,
        };
        let seed = restored.is_none().then_some(setup.seed).flatten();
        let (id, options) = match restored {
            Some(restored) => restored,
            None => opening.create().await?,
        };
        let desired = [
            (setup.model.or_else(|| harness.model.clone()))
                .map(|model| Desired::category(SessionConfigOptionCategory::Model, model)),
            (harness.effort.clone())
                .map(|effort| Desired::category(SessionConfigOptionCategory::ThoughtLevel, effort)),
        ];
        let desired = desired
            .into_iter()
            .flatten()
            .chain((setup.options.into_iter()).map(|(id, value)| Desired {
                target: Ok(id),
                value,
            }));
        opening
            .select(&id, options.unwrap_or_default(), desired)
            .await;
        let accepts = opening.agent.prompt_capabilities;
        Ok(Self {
            id,
            connection,
            accepts,
            inbox,
            seed,
            turn: Arc::new(Semaphore::new(1)),
            _stop: stop,
        })
    }

    fn value(value: &OptionValue) -> agent_client_protocol::v1::schema::SessionConfigOptionValue {
        use agent_client_protocol::v1::schema::SessionConfigOptionValue;
        match value {
            OptionValue::Select(value) => SessionConfigOptionValue::value_id(value.clone()),
            OptionValue::Boolean(value) => SessionConfigOptionValue::boolean(*value),
        }
    }

    /// The harness's native id for this session, to restore it later.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id.0
    }

    /// Starts a turn. Its output arrives as events, ending with
    /// [`TurnDone`](crate::HarnessEvent::TurnDone).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Busy`] while the previous turn is still running.
    pub fn prompt(&mut self, input: PromptInput) -> Result<(), Error> {
        let running = Arc::clone(&self.turn)
            .try_acquire_owned()
            .map_err(|_busy| Error::Busy)?;
        let text = match self.seed.take() {
            Some(seed) => format!(
                "<context>\nThis conversation continues from an earlier session whose \
                 transcript follows.\n\n{seed}\n</context>\n\n{}",
                input.text
            ),
            None => input.text,
        };
        let blocks = std::iter::once(ContentBlock::Text(TextContent::new(text)))
            .chain(
                input
                    .attachments
                    .iter()
                    .map(|file| file.block(&self.accepts)),
            )
            .collect();
        let sent = self
            .connection
            .send_request(PromptRequest::new(self.id.clone(), blocks));
        let inbox = self.inbox.clone();
        tokio::spawn(async move {
            let response = sent.block_task().await;
            drop(running);
            inbox.send(Inbound::TurnDone(response));
        });
        Ok(())
    }

    /// Asks the harness to stop the running turn. The turn still ends with
    /// [`TurnDone`](crate::HarnessEvent::TurnDone). Drop pending question
    /// replies too, so the harness is not left waiting on them.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed.
    pub fn cancel(&self) -> Result<(), Error> {
        self.connection
            .send_notification(CancelNotification::new(self.id.clone()))?;
        Ok(())
    }

    /// Selects `value` for option `id`. The resulting options arrive as an
    /// [`Options`](crate::HarnessEvent::Options) event.
    ///
    /// # Errors
    ///
    /// Returns an error if the harness rejects the value.
    pub async fn set_option(&self, id: &str, value: &OptionValue) -> Result<(), Error> {
        let response = self
            .connection
            .send_request(SetSessionConfigOptionRequest::new(
                self.id.clone(),
                id.to_owned(),
                Self::value(value),
            ))
            .block_task()
            .await?;
        self.inbox.send(Inbound::Options(response.config_options));
        Ok(())
    }
}
