//! A live harness session: its process, ACP connection, and commands.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Responder,
        schema::{
            AgentCapabilities, AudioContent, BlobResourceContents, CancelNotification,
            ClientCapabilities, ContentBlock, CreateElicitationRequest, ElicitationCapabilities,
            ElicitationFormCapabilities, EmbeddedResource, EmbeddedResourceResource, ImageContent,
            Implementation, InitializeRequest, LoadSessionRequest, LoadSessionResponse, McpServer,
            MessageMcpRequest, MessageMcpResponse, NewSessionRequest, NewSessionResponse,
            PromptCapabilities, PromptRequest, RequestPermissionRequest, ResumeSessionRequest,
            ResumeSessionResponse, SessionConfigKind, SessionConfigOption,
            SessionConfigOptionCategory, SessionId, SessionNotification,
            SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, TextContent,
            TextResourceContents,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tokio::{
    process::{ChildStdin, ChildStdout},
    sync::oneshot,
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _},
    sync::{CancellationToken, DropGuard},
};
use viz_protocol::{NoticeLevel, OptionValue};

use crate::{
    Error, Events, HarnessConfig, McpTools,
    adapter::{Adapter, Gate, Inbound, Inbox, Origin, Stage},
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

/// The option a desired value is for.
#[derive(Debug)]
enum OptionTarget {
    /// The option with this id.
    Id(String),
    /// The harness's option in this category, whatever its id.
    Category(SessionConfigOptionCategory),
}

/// An option value to select when a session opens.
#[derive(Debug)]
struct Desired {
    target: OptionTarget,
    value: OptionValue,
}

impl Desired {
    /// The option this targets in `options`, unless it already has the value.
    fn pending<'a>(&self, options: &'a [SessionConfigOption]) -> Option<&'a SessionConfigOption> {
        let option = options.iter().find(|option| match &self.target {
            OptionTarget::Id(id) => option.id.0.as_ref() == id,
            OptionTarget::Category(category) => option.category.as_ref() == Some(category),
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

/// The connection to the harness, and the adapter its traffic goes to.
#[derive(Debug)]
struct Link {
    connection: ConnectionTo<Agent>,
    inbox: Inbox,
}

impl Link {
    /// Sends `request` and waits for its response. `report` hands the
    /// adapter what the response says in order with the harness's
    /// notifications: after everything sent before the response and before
    /// anything sent after it.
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
                // Nobody waits when opening was abandoned.
                let _abandoned = sender.send(result);
                Ok(())
            })?;
        receiver.await.unwrap_or_else(|_closed| {
            Err(agent_client_protocol::Error::internal_error().data("the connection closed"))
        })
    }

    /// Reports the options a setup response carries, if it carries any.
    fn report_options<T>(
        options: impl FnOnce(&T) -> Option<&Vec<SessionConfigOption>>,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) {
        move |result, inbox| {
            if let Some(options) = result.as_ref().ok().and_then(options) {
                inbox.send(Inbound::Options(options.clone()));
            }
        }
    }
}

/// A running harness session. Dropping it kills the harness.
///
/// Commands are sent from the owner; everything the harness reports arrives
/// on the [`Events`] stream returned by [`Session::open`]. The stream ends
/// after [`Exited`](crate::HarnessEvent::Exited) or once the session is
/// dropped, so a reader that outlives the session still terminates.
#[derive(Debug)]
pub struct Session {
    id: SessionId,
    link: Link,
    accepts: PromptCapabilities,
    /// Transcript for the first prompt of a session that was not restored.
    seed: Option<String>,
    gate: Gate,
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
    ///
    /// A dropped session abandons the connection at once, even mid-write to
    /// a harness that stopped reading.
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
        let connection = Self::connect(transport, &inbox, tools, async |connection| {
            if connected.send(connection.clone()).is_ok() {
                connection.incoming_closed().await;
            }
            Ok(())
        });
        let ended = tokio::select! {
            ended = connection => Some(ended),
            () = stop.cancelled() => None,
        };
        let mut exit = process.finish().await;
        if let Some(Err(error)) = ended {
            exit = format!("{exit}\nconnection: {error}");
        }
        inbox.send(Inbound::Exited(exit.clone()));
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
                    connection.spawn(async move {
                        // A cancelled request drops its handler and answers
                        // `request_cancelled`.
                        let served = (responder.cancellation())
                            .run_until_cancelled(async { Ok(tools.serve(request).await) })
                            .await;
                        responder.respond_with_result(served)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, main)
            .await
    }
}

/// A session being opened on an initialized connection.
struct Opening<'a> {
    link: &'a Link,
    agent: AgentCapabilities,
    cwd: &'a Path,
    mcp_servers: Vec<McpServer>,
}

/// A session's id and its options, if its setup response reported them.
type Opened = (SessionId, Option<Vec<SessionConfigOption>>);

impl Opening<'_> {
    /// Restores session `id` with `session/resume`, else with `session/load`
    /// and its replay muted, as far as the harness supports either. Returns
    /// `None` when neither restores it.
    async fn restore(&self, id: &str) -> Option<Opened> {
        let id = SessionId::new(id);
        let mut failures = Vec::new();
        if self.agent.session_capabilities.resume.is_some() {
            let request = ResumeSessionRequest::new(id.clone(), self.cwd)
                .mcp_servers(self.mcp_servers.clone());
            let report = Link::report_options(|resumed: &ResumeSessionResponse| {
                resumed.config_options.as_ref()
            });
            match self.link.call(request, report).await {
                Ok(resumed) => return Some((id, resumed.config_options)),
                Err(error) => failures.push(format!("resume failed: {error}")),
            }
        }
        if self.agent.load_session {
            let request =
                LoadSessionRequest::new(id.clone(), self.cwd).mcp_servers(self.mcp_servers.clone());
            let options =
                Link::report_options(|loaded: &LoadSessionResponse| loaded.config_options.as_ref());
            self.link.inbox.send(Inbound::Stage(Stage::Replaying));
            let loaded = (self.link)
                .call(request, |result, inbox| {
                    inbox.send(Inbound::Stage(Stage::Opening));
                    options(result, inbox);
                })
                .await;
            match loaded {
                Ok(loaded) => return Some((id, loaded.config_options)),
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

    async fn create(&self) -> Result<Opened, agent_client_protocol::Error> {
        let request = NewSessionRequest::new(self.cwd).mcp_servers(self.mcp_servers.clone());
        let report =
            Link::report_options(|created: &NewSessionResponse| created.config_options.as_ref());
        let created = self.link.call(request, report).await?;
        Ok((created.session_id, created.config_options))
    }

    /// Selects each desired value the session does not already have, in
    /// order, since one option's choices can depend on another's value.
    async fn select(
        &self,
        id: &SessionId,
        options: Option<Vec<SessionConfigOption>>,
        desired: impl IntoIterator<Item = Desired>,
    ) {
        let Some(mut options) = options else {
            return;
        };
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
            match self.link.call(request, Session::report_selected).await {
                Ok(response) => options = response.config_options,
                Err(error) => self.link.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    format!("could not set {name}: {error}"),
                )),
            }
        }
    }
}

/// What opening a session settled.
struct Started {
    id: SessionId,
    accepts: PromptCapabilities,
    seed: Option<String>,
}

impl Session {
    /// Starts `harness` and opens a session: restores `setup.resume` when the
    /// harness can, otherwise creates one, then selects the desired options.
    ///
    /// Questions the harness asks before this returns are cancelled, since
    /// nobody can answer them yet. To bound startup, wrap this in
    /// [`tokio::time::timeout`]: dropping the future kills the harness.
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
        let (process, stdin, stdout) = Process::spawn(harness, &setup.cwd)?;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let gate = Gate::new();
        let (inbox, events) = Adapter::spawn(gate.clone());
        let (connected, connection) = oneshot::channel();
        let driver = Driver {
            process,
            stdin,
            stdout,
            inbox: inbox.clone(),
            stop,
            tools: setup.tools.clone(),
        };
        let driver = tokio::spawn(driver.run(connected));
        let opened = async {
            let connection = connection.await.map_err(|_closed| {
                agent_client_protocol::Error::internal_error().data("the connection closed")
            })?;
            let link = Link { connection, inbox };
            let started = Self::start(&link, harness, setup).await?;
            Ok::<_, agent_client_protocol::Error>((link, started))
        };
        match opened.await {
            Ok((link, started)) => {
                let session = Self {
                    id: started.id,
                    link,
                    accepts: started.accepts,
                    seed: started.seed,
                    gate,
                    _stop: guard,
                };
                Ok((session, events))
            }
            Err(error) => {
                drop(guard);
                let exit = driver.await.unwrap_or_default();
                Err(Error::Startup {
                    error: Box::new(error),
                    exit,
                })
            }
        }
    }

    /// Initializes the connection, opens the session, and selects options.
    async fn start(
        link: &Link,
        harness: &HarnessConfig,
        setup: SessionSetup,
    ) -> Result<Started, agent_client_protocol::Error> {
        let capabilities = ClientCapabilities::new()
            .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
        let initialize = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(capabilities)
            .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")));
        let agent = link.call(initialize, |_, _| {}).await?.agent_capabilities;
        let opening = Opening {
            link,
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
        let (origin, (id, options)) = match restored {
            Some(restored) => (Origin::Restored, restored),
            None => (Origin::Created, opening.create().await?),
        };
        let desired = [
            (setup.model.or_else(|| harness.model.clone())).map(|model| Desired {
                target: OptionTarget::Category(SessionConfigOptionCategory::Model),
                value: OptionValue::Select(model),
            }),
            (harness.effort.clone()).map(|effort| Desired {
                target: OptionTarget::Category(SessionConfigOptionCategory::ThoughtLevel),
                value: OptionValue::Select(effort),
            }),
        ];
        let desired = (desired.into_iter().flatten()).chain((setup.options.into_iter()).map(
            |(id, value)| Desired {
                target: OptionTarget::Id(id),
                value,
            },
        ));
        opening.select(&id, options, desired).await;
        link.inbox.send(Inbound::Stage(Stage::Ready(origin)));
        Ok(Started {
            id,
            accepts: opening.agent.prompt_capabilities,
            seed: match origin {
                Origin::Created => setup.seed,
                Origin::Restored => None,
            },
        })
    }

    fn value(value: &OptionValue) -> agent_client_protocol::v1::schema::SessionConfigOptionValue {
        use agent_client_protocol::v1::schema::SessionConfigOptionValue;
        match value {
            OptionValue::Select(value) => SessionConfigOptionValue::value_id(value.clone()),
            OptionValue::Boolean(value) => SessionConfigOptionValue::boolean(*value),
        }
    }

    /// Reports the options a `set_config_option` response carries.
    fn report_selected(
        result: &Result<SetSessionConfigOptionResponse, agent_client_protocol::Error>,
        inbox: &Inbox,
    ) {
        if let Ok(response) = result {
            inbox.send(Inbound::Options(response.config_options.clone()));
        }
    }

    /// The harness's native id for this session, to restore it later.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id.0
    }

    /// Starts a turn. Once this returns `Ok`, the turn's events arrive,
    /// ending with exactly one [`TurnDone`](crate::HarnessEvent::TurnDone).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Busy`] while the previous turn is running, and
    /// [`Error::Exited`] once the harness is gone.
    pub fn prompt(&mut self, input: PromptInput) -> Result<(), Error> {
        self.gate.start()?;
        let text = match self.seed.take() {
            Some(seed) => format!(
                "<context>\nThis conversation continues from an earlier session whose \
                 transcript follows.\n\n{seed}\n</context>\n\n{}",
                input.text
            ),
            None => input.text,
        };
        let blocks = std::iter::once(ContentBlock::Text(TextContent::new(text)))
            .chain((input.attachments.iter()).map(|attachment| attachment.block(&self.accepts)))
            .collect();
        let inbox = self.link.inbox.clone();
        let sent = (self.link.connection)
            .prepare_request(PromptRequest::new(self.id.clone(), blocks))
            .on_receiving_result(async move |result| {
                inbox.send(Inbound::TurnDone(result));
                Ok(())
            });
        if let Err(error) = sent {
            // Not sent: the turn ends at once.
            self.link.inbox.send(Inbound::TurnDone(Err(error)));
        }
        Ok(())
    }

    /// Asks the harness to stop the running turn, and cancels the questions
    /// it is waiting on, which are then
    /// [`Withdrawn`](crate::HarnessEvent::Withdrawn). The turn still ends
    /// with [`TurnDone`](crate::HarnessEvent::TurnDone).
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed.
    pub fn cancel(&self) -> Result<(), Error> {
        self.link.inbox.send(Inbound::Cancel);
        (self.link.connection).send_notification(CancelNotification::new(self.id.clone()))?;
        Ok(())
    }

    /// Selects `value` for option `id`. The resulting options arrive as an
    /// [`Options`](crate::HarnessEvent::Options) event.
    ///
    /// # Errors
    ///
    /// Returns an error if the harness rejects the value.
    pub async fn set_option(&self, id: &str, value: &OptionValue) -> Result<(), Error> {
        let request =
            SetSessionConfigOptionRequest::new(self.id.clone(), id.to_owned(), Self::value(value));
        self.link.call(request, Self::report_selected).await?;
        Ok(())
    }
}
