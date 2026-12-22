//! A live harness session: its process, ACP connection, and commands.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo,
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
            SessionId, SessionNotification, StopReason, SystemPrompt, TextContent,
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
use viz_protocol::{NoticeLevel, ThreadSettings};

use crate::{
    Error, Events, HarnessConfig, ProcessTracker,
    adapter::{Adapter, Inbound, Origin, Stage},
    harness::Process,
    link::{Link, Reported},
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
    /// The catalog-resolved thread settings, applied to the session before
    /// the prompt is sent.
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
/// A running harness session. Dropping it kills the harness.
#[derive(Debug)]
pub struct Session {
    id: SessionId,
    link: Link,
    accepts: PromptCapabilities,
    /// Text the first prompt of a fresh session leads with.
    preamble: Option<String>,
    preamble_consumed: Arc<AtomicBool>,
    /// Cancelled by [`Session::cancel`], so a prompt still waiting on its
    /// settings is never sent.
    turn: CancellationToken,
    dispatch: Arc<AtomicU8>,
    gate: Gate,
    stop: CancellationToken,
    _stop: DropGuard,
}

const DISPATCH_PENDING: u8 = 0;
const DISPATCH_DISPATCHED: u8 = 1;
const DISPATCH_CANCELLED: u8 = 2;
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
            process,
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
        let session_stop = stop.clone();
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
            Self::start(link, setup, gate, session_stop, guard).await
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
        setup: SessionSetup,
        gate: Gate,
        stop_token: CancellationToken,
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
            turn: CancellationToken::new(),
            dispatch: Arc::new(AtomicU8::new(DISPATCH_PENDING)),
            gate,
            stop: stop_token,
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
    #[expect(
        clippy::too_many_lines,
        reason = "one prompt task handles reconcile cancellation, atomic dispatch, and preamble consumption"
    )]
    pub fn prompt(&mut self, input: PromptInput) -> Result<(), Error> {
        self.gate.start()?;
        let PromptInput {
            text: prompt_text,
            attachments,
            settings,
        } = input;
        self.link.inbox.send(Inbound::TurnStarted);
        self.turn = CancellationToken::new();
        let dispatch = Arc::new(AtomicU8::new(DISPATCH_PENDING));
        self.dispatch = Arc::clone(&dispatch);
        let preamble = if self.preamble_consumed.load(Ordering::Acquire) {
            None
        } else {
            self.preamble.clone()
        };
        let consumed = Arc::clone(&self.preamble_consumed);
        let accepts = self.accepts.clone();
        let session_id = self.id.clone();
        let (link, turn, stop) = (self.link.clone(), self.turn.clone(), self.stop.clone());
        tokio::spawn(async move {
            let reconciled = {
                let reconcile = link.reconcile(&session_id, &settings);
                tokio::pin!(reconcile);
                tokio::select! {
                    biased;
                    () = turn.cancelled() => None,
                    result = &mut reconcile => Some(result),
                }
            };
            match reconciled {
                None => {
                    link.reported.mark_unconfirmed();
                    let cancelled = PromptResponse::new(StopReason::Cancelled);
                    link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
                    return;
                }
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    if turn.is_cancelled() {
                        link.reported.mark_unconfirmed();
                        let cancelled = PromptResponse::new(StopReason::Cancelled);
                        link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
                    } else if matches!(error, crate::ReconcileError::TransportClosed) {
                        return;
                    } else if matches!(error, crate::ReconcileError::TimedOut) {
                        stop.cancel();
                        return;
                    } else {
                        link.inbox.send(Inbound::ReconcileFailed(error.to_string()));
                    }
                    return;
                }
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
            let dispatched_session_id = session_id.0.to_string();
            let request = PromptRequest::new(session_id, blocks);
            if dispatch
                .compare_exchange(
                    DISPATCH_PENDING,
                    DISPATCH_DISPATCHED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                let cancelled = PromptResponse::new(StopReason::Cancelled);
                link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
            } else if turn.is_cancelled() {
                dispatch.store(DISPATCH_CANCELLED, Ordering::Release);
                let cancelled = PromptResponse::new(StopReason::Cancelled);
                link.inbox.send(Inbound::TurnDone(Ok(cancelled)));
            } else if link.send_prompt(request) {
                consumed.store(true, Ordering::Release);
                link.inbox
                    .send(Inbound::PromptDispatched(dispatched_session_id));
            } else {
                dispatch.store(DISPATCH_CANCELLED, Ordering::Release);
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
        if self.is_closed() || self.link.connection.termination().is_some() {
            return Err(Error::Exited);
        }
        let _previous = self.dispatch.compare_exchange(
            DISPATCH_PENDING,
            DISPATCH_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.turn.cancel();
        self.link.inbox.send(Inbound::Cancel(mode));
        Ok(())
    }
}
