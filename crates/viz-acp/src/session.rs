//! A live harness session: its process, ACP connection, and commands.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            AgentCapabilities, AudioContent, BlobResourceContents, CancelNotification,
            ClientCapabilities, ContentBlock, CreateElicitationRequest, ElicitationCapabilities,
            ElicitationFormCapabilities, EmbeddedResource, EmbeddedResourceResource, ImageContent,
            Implementation, InitializeRequest, LoadSessionRequest, LoadSessionResponse,
            NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest,
            RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse,
            SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionId,
            SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
            SetSessionConfigOptionResponse, SystemPrompt, TextContent, TextResourceContents,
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
use viz_protocol::{NoticeLevel, OptionValue};

use crate::{
    Error, Events, HarnessConfig,
    adapter::{Adapter, Gate, Inbound, Inbox, Origin, Stage},
    harness::Process,
};
#[derive(Debug, Clone)]
pub struct SessionSetup {
    pub cwd: PathBuf,
    pub resume: Option<String>,
    pub seed: Option<String>,
    /// Instructions for the agent: sent as the ACP system prompt when the
    /// harness takes one, else ahead of a fresh session's first prompt.
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub options: BTreeMap<String, OptionValue>,
    /// Extra environment for the harness process, set over its configured
    /// environment.
    pub env: BTreeMap<String, String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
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
#[derive(Debug)]
enum OptionTarget {
    Id(String),
    Category(SessionConfigOptionCategory),
}
#[derive(Debug)]
struct Desired {
    target: OptionTarget,
    value: OptionValue,
}
impl Desired {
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
#[derive(Debug, Clone)]
struct OptionsWatch {
    tx: watch::Sender<Option<Vec<SessionConfigOption>>>,
    rx: watch::Receiver<Option<Vec<SessionConfigOption>>>,
}
impl OptionsWatch {
    fn new() -> Self {
        let (tx, rx) = watch::channel(None);
        Self { tx, rx }
    }

    fn observe(&self, options: &[SessionConfigOption]) {
        let _previous = self.tx.send_replace(Some(options.to_vec()));
    }

    fn latest(&self) -> Option<Vec<SessionConfigOption>> {
        self.rx.borrow().clone()
    }
}
#[derive(Debug)]
struct Link {
    connection: ConnectionTo<Agent>,
    inbox: Inbox,
    options: OptionsWatch,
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

    fn report_options<T: 'static>(
        &self,
        options: impl FnOnce(&T) -> Option<&Vec<SessionConfigOption>> + 'static,
    ) -> impl FnOnce(&Result<T, agent_client_protocol::Error>, &Inbox) + 'static {
        let watch = self.options.clone();
        move |result, inbox| {
            if let Some(options) = result.as_ref().ok().and_then(options) {
                watch.observe(options);
                inbox.send(Inbound::Options(options.clone()));
            }
        }
    }

    fn report_selected(
        &self,
    ) -> impl FnOnce(&Result<SetSessionConfigOptionResponse, agent_client_protocol::Error>, &Inbox)
    + 'static {
        let watch = self.options.clone();
        move |result, inbox| {
            if let Ok(response) = result {
                watch.observe(&response.config_options);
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
    gate: Gate,
    _stop: DropGuard,
}
struct Driver {
    process: Process,
    stdin: ChildStdin,
    stdout: ChildStdout,
    inbox: Inbox,
    stop: CancellationToken,
    options: OptionsWatch,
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
            options,
        } = self;
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let connection = Self::connect(transport, &inbox, options, async |connection| {
            if connected.send(connection.clone()).is_ok() {
                connection.incoming_closed().await;
            }
            Ok(())
        });
        tokio::pin!(connection);
        let (mut ended, leader_exited, stopped) = {
            let leader = process.wait_leader();
            tokio::pin!(leader);
            tokio::select! {
                ended = &mut connection => (Some(ended), false, false),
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
            let exit = process.finish().await;
            inbox.send(Inbound::Exited(exit.clone()));
            return exit;
        }
        if leader_exited {
            process.start_kill();
            ended = tokio::time::timeout(Self::DRAIN_TIMEOUT, &mut connection)
                .await
                .ok();
        }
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
        options: OptionsWatch,
        main: impl AsyncFnOnce(ConnectionTo<Agent>) -> Result<(), agent_client_protocol::Error>,
    ) -> Result<(), agent_client_protocol::Error> {
        let (updates, permissions, elicitations) = (inbox.clone(), inbox.clone(), inbox.clone());
        Client
            .v1()
            .name("viz")
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    if let SessionUpdate::ConfigOptionUpdate(update) = &notification.update {
                        options.observe(&update.config_options);
                    }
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
            let report = self
                .link
                .report_options(|resumed: &ResumeSessionResponse| resumed.config_options.as_ref());
            match self.link.call(request, report).await {
                Ok(_) => return Some(id),
                Err(error) => failures.push(format!("resume failed: {error}")),
            }
        }
        if self.agent.load_session {
            let request = LoadSessionRequest::new(id.clone(), self.cwd)
                .system_prompt(self.system_prompt.clone());
            let report = self
                .link
                .report_options(|loaded: &LoadSessionResponse| loaded.config_options.as_ref());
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
        let report = self
            .link
            .report_options(|created: &NewSessionResponse| created.config_options.as_ref());
        Ok(self.link.call(request, report).await?.session_id)
    }

    async fn select(&self, id: &SessionId, desired: impl IntoIterator<Item = Desired>) {
        for desired in desired {
            let Some(options) = self.link.options.latest() else {
                continue;
            };
            let Some(option) = desired.pending(&options) else {
                continue;
            };
            let name = option.name.clone();
            let request = SetSessionConfigOptionRequest::new(
                id.clone(),
                option.id.clone(),
                Session::value(&desired.value),
            );
            if let Err(error) = self.link.call(request, self.link.report_selected()).await {
                self.link.inbox.send(Inbound::Notice(
                    NoticeLevel::Warning,
                    format!("could not set {name}: {error}"),
                ));
            }
        }
    }
}
impl Session {
    /// Opens a session; wrap in `tokio::time::timeout` to bound startup, as
    /// dropping the future kills the harness. Failed restores or option
    /// selections are reported as `Notice` events.
    ///
    /// # Errors
    ///
    /// Fails if the harness cannot start or rejects the new session.
    pub async fn open(
        harness: &HarnessConfig,
        setup: SessionSetup,
    ) -> Result<(Self, Events), Error> {
        let (process, stdin, stdout) = Process::spawn(harness, &setup.cwd, &setup.env)?;
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let gate = Gate::new();
        let (inbox, events) = Adapter::spawn(gate.clone(), stop.clone());
        let options = OptionsWatch::new();
        let (connected, connection) = oneshot::channel();
        let driver = Driver {
            process,
            stdin,
            stdout,
            inbox: inbox.clone(),
            stop,
            options: options.clone(),
        };
        let driver = tokio::spawn(driver.run(connected));
        let opened = async {
            let connection = connection.await.map_err(|_closed| {
                agent_client_protocol::Error::internal_error().data("the connection closed")
            })?;
            let link = Link {
                connection,
                inbox,
                options,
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
        let desired = [
            setup
                .model
                .or_else(|| harness.model.clone())
                .map(|model| Desired {
                    target: OptionTarget::Category(SessionConfigOptionCategory::Model),
                    value: OptionValue::Select(model),
                }),
            harness.effort.clone().map(|effort| Desired {
                target: OptionTarget::Category(SessionConfigOptionCategory::ThoughtLevel),
                value: OptionValue::Select(effort),
            }),
        ];
        let desired = desired
            .into_iter()
            .flatten()
            .chain(setup.options.into_iter().map(|(id, value)| Desired {
                target: OptionTarget::Id(id),
                value,
            }));
        opening.select(&id, desired).await;
        let accepts = opening.agent.prompt_capabilities;
        let preamble = match origin {
            Origin::Created => Self::preamble(unsent_system_prompt, setup.seed),
            Origin::Restored => None,
        };
        link.inbox.send(Inbound::Stage(Stage::Ready(origin)));
        Ok(Self {
            id,
            link,
            accepts,
            preamble,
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

    fn value(value: &OptionValue) -> agent_client_protocol::v1::schema::SessionConfigOptionValue {
        use agent_client_protocol::v1::schema::SessionConfigOptionValue;
        match value {
            OptionValue::Select(value) => SessionConfigOptionValue::value_id(value.clone()),
            OptionValue::Boolean(value) => SessionConfigOptionValue::boolean(*value),
        }
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id.0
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
        self.link.inbox.send(Inbound::TurnStarted);
        let text = match self.preamble.take() {
            Some(mut preamble) => {
                preamble.push_str(&input.text);
                preamble
            }
            None => input.text,
        };
        let blocks = std::iter::once(ContentBlock::Text(TextContent::new(text)))
            .chain(
                input
                    .attachments
                    .iter()
                    .map(|attachment| attachment.block(&self.accepts)),
            )
            .collect();
        let inbox = self.link.inbox.clone();
        let sent = self
            .link
            .connection
            .prepare_request(PromptRequest::new(self.id.clone(), blocks))
            .on_receiving_result(async move |result| {
                inbox.send(Inbound::TurnDone(result));
                Ok(())
            });
        if let Err(error) = sent {
            self.link.inbox.send(Inbound::TurnDone(Err(error)));
        }
        Ok(())
    }

    /// Stops the running turn and cancels its questions.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection is closed.
    pub fn cancel(&self) -> Result<(), Error> {
        self.link.inbox.send(Inbound::Cancel);
        self.link
            .connection
            .send_notification(CancelNotification::new(self.id.clone()))?;
        Ok(())
    }

    /// Selects `value` for option `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the harness rejects the value.
    pub async fn set_option(&self, id: &str, value: &OptionValue) -> Result<(), Error> {
        let request =
            SetSessionConfigOptionRequest::new(self.id.clone(), id.to_owned(), Self::value(value));
        self.link.call(request, self.link.report_selected()).await?;
        Ok(())
    }
}
