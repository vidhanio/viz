//! Supervised ACP over newline-delimited JSON-RPC. The session task owns
//! stdout framing, request correlation and update routing, so the end of a
//! turn closes its update queue before the following frame is dispatched.
//!
//! The connection starts before the protocol version is known: until
//! `initialize` settles it, frames are only correlated. [`Dialect`] then
//! decides how harness frames read, and every v1 frame goes through the v1
//! adapter.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicI64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::{
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, RawJsonRpcId,
    RawJsonRpcMessage, RawJsonRpcNotification, RawJsonRpcParams, RawJsonRpcRequest,
    RawJsonRpcResponse,
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, watch},
};

use crate::{
    Error,
    error::Result,
    interaction::Incoming,
    local_io::Host,
    schema::{
        AgentNotification, CancelRequestNotification, CancelSessionNotification, PromptRequest,
        PromptResponse, RequestId, SessionConfigOption, SessionUpdate, UpdateSessionNotification,
    },
    session::{SessionCommand, SessionSink},
    v1,
};

const MAX_ACP_LINE_BYTES: usize = 32 * 1024 * 1024;
pub const OUTGOING_CAPACITY: usize = 128;
const OUTGOING_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The ACP version a connection negotiated at `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    V1,
    V2,
}

pub enum UpdateSink {
    Ignore,
    Options(watch::Sender<Option<Vec<SessionConfigOption>>>),
}

impl UpdateSink {
    fn deliver(&mut self, notification: UpdateSessionNotification) {
        match self {
            Self::Ignore => {}
            Self::Options(send) => {
                if let SessionUpdate::ConfigOptionUpdate(update) = notification.update {
                    send.send_replace(Some(update.config_options));
                }
            }
        }
    }
}

enum Command {
    Request {
        id: i64,
        line: String,
        waiter: Waiter,
    },
    Abandon {
        id: i64,
        cancel: bool,
    },
    CancelTurn {
        session: String,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
    /// `initialize` settled the version; sent before any session request.
    Negotiated(Protocol),
    V1(V1Command),
    Session(SessionCommand),
}

/// Requests to the actor-side v1 adapter.
enum V1Command {
    /// The option list after the latest options response.
    Options(oneshot::Sender<Vec<SessionConfigOption>>),
    /// Records a mode set through `session/set_mode`, replying with the
    /// option list it leaves.
    ModeSet(String, oneshot::Sender<Vec<SessionConfigOption>>),
}

enum RequestKind {
    Control,
    /// A prompt, which v2 answers once the harness inserts it.
    Prompt,
    /// A v1 prompt, whose answer ends the turn.
    V1Prompt {
        session: String,
    },
    /// A v1 `session/load`, whose history replay is watched.
    V1Load(v1::ReplayWatch),
}

struct Waiter {
    method: String,
    response: oneshot::Sender<Result<Value>>,
    kind: RequestKind,
    queued: Option<oneshot::Sender<()>>,
}

/// What a harness notification means to the core.
pub enum Event {
    Update(Box<UpdateSessionNotification>),
    ElicitationComplete(String),
}

/// How harness frames read on this connection.
enum Dialect {
    /// Before `initialize` settles the version, keeping the host that a v1
    /// connection would run terminals on.
    Pending(Box<Host>),
    V1(Box<v1::Inbound>),
    V2,
}

/// Why the transport closed, published once by the session task. A dropped
/// task without a reason reads as the harness closing its input.
#[derive(Clone)]
pub struct Closed(watch::Receiver<Option<String>>);

impl Closed {
    const DROPPED: &str = "the harness closed its input";

    pub fn is_closed(&self) -> bool {
        self.0.borrow().is_some() || self.0.has_changed().is_err()
    }

    pub async fn reason(mut self) -> String {
        self.0.wait_for(Option::is_some).await.map_or_else(
            |_| Self::DROPPED.to_owned(),
            |reason| reason.clone().unwrap_or_default(),
        )
    }

    fn error(&self) -> Error {
        Error::Closed(
            self.0
                .borrow()
                .clone()
                .unwrap_or_else(|| Self::DROPPED.to_owned()),
        )
    }
}

pub struct Connection {
    commands: mpsc::UnboundedSender<Command>,
    next_id: AtomicI64,
    closed: Closed,
}

impl Connection {
    pub fn new(
        outgoing: mpsc::Sender<String>,
        incoming: Incoming,
        host: Host,
        updates: UpdateSink,
        session: Option<Box<SessionSink>>,
    ) -> (Self, Actor) {
        let (commands, mailbox) = mpsc::unbounded_channel();
        let (status, closed) = watch::channel(None);
        (
            Self {
                commands,
                next_id: AtomicI64::new(1),
                closed: Closed(closed),
            },
            Actor {
                mailbox,
                status,
                outgoing,
                incoming,
                dialect: Dialect::Pending(Box::new(host)),
                updates,
                session,
                pending: HashMap::new(),
            },
        )
    }

    pub const fn closed(&self) -> &Closed {
        &self.closed
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::trace!("connection actor stopped before a command");
        }
    }

    /// Asks the actor about the session. The actor answers until every
    /// handle is gone, so a missing reply means it stopped.
    pub async fn session<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> SessionCommand,
    ) -> Result<T> {
        self.ask(|reply| Command::Session(command(reply))).await
    }

    async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(command(reply))
            .map_err(|_error| self.closed.error())?;
        result.await.map_err(|_error| self.closed.error())
    }

    /// Switches the actor to the negotiated version's framing.
    pub fn negotiated(&self, protocol: Protocol) {
        self.send(Command::Negotiated(protocol));
    }

    pub async fn cancel(&self, session: &str) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::CancelTurn {
                session: session.to_owned(),
                reply: Some(reply),
            })
            .map_err(|_error| self.closed.error())?;
        result.await.map_err(|_error| self.closed.error())?
    }

    pub fn try_cancel(&self, session: &str) {
        self.send(Command::CancelTurn {
            session: session.to_owned(),
            reply: None,
        });
    }

    pub async fn request<R: JsonRpcRequest>(&self, request: R) -> Result<R::Response> {
        let method = request.method().to_owned();
        let value = self
            .request_value(request, RequestKind::Control, None)
            .await?;
        R::Response::from_json(&method, value).map_err(|error| Error::protocol(&method, error))
    }

    /// Sends `initialize` with untyped params and returns the raw response,
    /// whose version decides how to read it.
    pub async fn initialize(&self, params: Value) -> Result<Value> {
        let frame = self.frame("initialize", params)?;
        self.wait(frame, "initialize", RequestKind::Control, None)
            .await
    }

    /// Sends a v2 prompt, which resolves once the harness inserts it.
    pub async fn prompt(
        &self,
        request: PromptRequest,
        queued: oneshot::Sender<()>,
    ) -> Result<PromptResponse> {
        let method = request.method().to_owned();
        let value = self
            .request_value(request, RequestKind::Prompt, Some(queued))
            .await?;
        PromptResponse::from_json(&method, value).map_err(|error| Error::protocol(&method, error))
    }

    /// Writes a v1 prompt, resolving once it is written: its answer reaches
    /// the session as the turn's state update.
    pub async fn v1_prompt(&self, request: v1::wire::PromptRequest) -> Result<()> {
        let session = request.session_id.0.to_string();
        let method = request.method();
        let message = request
            .to_untyped_message()
            .map_err(|error| Error::protocol(method, error))?;
        let Frame { id, line } = self.frame(&message.method, message.params)?;
        let (queued, written) = oneshot::channel();
        // Held until the prompt is written, so the actor writes it.
        let (response, _answer) = oneshot::channel();
        self.commands
            .send(Command::Request {
                id,
                line,
                waiter: Waiter {
                    method: method.to_owned(),
                    response,
                    kind: RequestKind::V1Prompt { session },
                    queued: Some(queued),
                },
            })
            .map_err(|_error| self.closed.error())?;
        written.await.map_err(|_error| self.closed.error())
    }

    /// Sends a v1 `session/load`, abandoning it once its replay goes quiet
    /// without an answer, which some harnesses never send.
    pub async fn v1_load(
        &self,
        request: v1::wire::LoadSessionRequest,
    ) -> Result<Option<v1::wire::LoadSessionResponse>> {
        let method = request.method().to_owned();
        let (watch, activity) = v1::ReplayWatch::new(&request.session_id.0);
        let value = self.request_value(request, RequestKind::V1Load(watch), None);
        tokio::select! {
            biased;
            value = value => {
                let value = value?;
                v1::wire::LoadSessionResponse::from_json(&method, value)
                    .map(Some)
                    .map_err(|error| Error::protocol(&method, error))
            }
            () = v1::replay_quiet(activity) => Ok(None),
        }
    }

    /// The v1 option list, with legacy modes folded in, after the latest
    /// options response.
    pub async fn v1_options(&self) -> Result<Vec<SessionConfigOption>> {
        self.ask(|reply| Command::V1(V1Command::Options(reply)))
            .await
    }

    /// Records a mode set through v1's `session/set_mode` and returns the
    /// option list it leaves.
    pub async fn v1_mode_set(&self, mode: String) -> Result<Vec<SessionConfigOption>> {
        self.ask(|reply| Command::V1(V1Command::ModeSet(mode, reply)))
            .await
    }

    fn frame(&self, method: &str, params: Value) -> Result<Frame> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = RawJsonRpcMessage::request(method.to_owned(), params, id)
            .map_err(|error| Error::protocol(method, error))?;
        Ok(Frame {
            id,
            line: encode(&message)?,
        })
    }

    async fn request_value<R: JsonRpcRequest>(
        &self,
        request: R,
        kind: RequestKind,
        queued: Option<oneshot::Sender<()>>,
    ) -> Result<Value> {
        let message = request
            .to_untyped_message()
            .map_err(|error| Error::protocol(request.method(), error))?;
        let frame = self.frame(&message.method, message.params)?;
        self.wait(frame, &message.method, kind, queued).await
    }

    async fn wait(
        &self,
        Frame { id, line }: Frame,
        method: &str,
        kind: RequestKind,
        queued: Option<oneshot::Sender<()>>,
    ) -> Result<Value> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Request {
                id,
                line,
                waiter: Waiter {
                    method: method.to_owned(),
                    response,
                    kind,
                    queued,
                },
            })
            .map_err(|_error| self.closed.error())?;
        let mut pending = Pending {
            connection: self,
            request: Some(id),
        };
        let value = result.await;
        pending.request = None;
        value.map_err(|_error| self.closed.error())?
    }
}

/// One encoded request and its id.
struct Frame {
    id: i64,
    line: String,
}

/// Abandons a request whose caller stopped waiting, asking the harness to
/// cancel it.
struct Pending<'a> {
    connection: &'a Connection,
    request: Option<i64>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.request {
            self.connection.send(Command::Abandon { id, cancel: true });
        }
    }
}

pub struct Actor {
    mailbox: mpsc::UnboundedReceiver<Command>,
    status: watch::Sender<Option<String>>,
    outgoing: mpsc::Sender<String>,
    incoming: Incoming,
    dialect: Dialect,
    updates: UpdateSink,
    session: Option<Box<SessionSink>>,
    pending: HashMap<i64, Waiter>,
}

impl Actor {
    pub async fn serve(&mut self, stdout: ChildStdout) -> String {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        let result = loop {
            let result = tokio::select! {
                command = self.mailbox.recv() => {
                    let Some(command) = command else { break Ok("the client closed the harness".to_owned()) };
                    self.command(command).await
                }
                () = terminal_activity(&mut self.dialect) => Ok(()),
                reply = self.incoming.answer() => Self::reply(&self.outgoing, reply).await,
                line = read_bounded_line(&mut reader, &mut buf, MAX_ACP_LINE_BYTES), if self.can_read() => {
                    match line {
                        Ok(Some(line)) => self.dispatch(&line).await,
                        Ok(None) => break Ok("the harness closed its output".to_owned()),
                        Err(error) => break Ok(format!("reading from the harness: {error}")),
                    }
                }
            };
            if let Err(error) = result {
                break Err(error);
            }
        };
        result.unwrap_or_else(|error| match error {
            Error::Closed(reason) => reason,
            error @ (Error::Spawn { .. }
            | Error::MissingPipe(_)
            | Error::Protocol { .. }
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
            | Error::Publish(_)) => error.to_string(),
        })
    }

    fn error(&self) -> Error {
        Error::Closed(self.status.borrow().clone().unwrap_or_default())
    }

    /// Publishes why the transport closed and fails every pending request.
    pub fn close(&mut self, reason: String) {
        for (_, waiter) in self.pending.drain() {
            reply_to(waiter.response, Err(Error::Closed(reason.clone())));
        }
        self.status.send_replace(Some(reason));
        self.incoming.close();
        if let Some(session) = &mut self.session {
            session.prompt_boundary();
        }
    }

    pub async fn stop_terminals(&mut self) {
        match &mut self.dialect {
            Dialect::Pending(host) => host.shutdown().await,
            Dialect::V1(inbound) => inbound.shutdown().await,
            Dialect::V2 => {}
        }
    }

    pub fn abandon_terminal_events(&mut self) {
        match &mut self.dialect {
            Dialect::Pending(host) => host.close_events(),
            Dialect::V1(inbound) => inbound.close_events(),
            Dialect::V2 => {}
        }
    }

    /// The caller may still settle buffered output after the process is gone.
    pub async fn settle(mut self) {
        while let Some(command) = self.mailbox.recv().await {
            match command {
                Command::Session(command) => self.session(command),
                Command::Request { waiter, .. } => {
                    reply_to(waiter.response, Err(self.error()));
                }
                Command::CancelTurn {
                    reply: Some(reply), ..
                } => {
                    reply_to(reply, Err(self.error()));
                }
                Command::V1(command) => self.v1_command(command),
                Command::Abandon { .. }
                | Command::CancelTurn { reply: None, .. }
                | Command::Negotiated(_) => {}
            }
        }
    }

    async fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Request {
                id,
                line,
                mut waiter,
            } => {
                if !waiter.response.is_closed() {
                    if let Err(reason) =
                        Self::send(&self.outgoing, line, OUTGOING_WRITE_TIMEOUT).await
                    {
                        reply_to(waiter.response, Err(Error::Closed(reason.to_owned())));
                        return Err(Error::Closed(reason.to_owned()));
                    }
                    self.written(&waiter.kind);
                    if let Some(queued) = waiter.queued.take() {
                        reply_to(queued, ());
                    }
                    self.pending.insert(id, waiter);
                }
            }
            Command::Abandon { id, cancel } => {
                if let Some(waiter) = self.pending.remove(&id) {
                    if matches!(waiter.kind, RequestKind::Prompt) {
                        self.prompt_boundary();
                    }
                    if cancel {
                        self.try_notify(&CancelRequestNotification::new(RequestId::Number(id)));
                    }
                }
            }
            Command::CancelTurn { session, reply } => {
                return self.cancel_turn(session, reply).await;
            }
            Command::Negotiated(protocol) => {
                let host = match std::mem::replace(&mut self.dialect, Dialect::V2) {
                    Dialect::Pending(host) => host,
                    dialect @ (Dialect::V1(_) | Dialect::V2) => {
                        self.dialect = dialect;
                        return Ok(());
                    }
                };
                self.dialect = match protocol {
                    Protocol::V1 => Dialect::V1(Box::new(v1::Inbound::new(*host))),
                    Protocol::V2 => Dialect::V2,
                };
            }
            Command::V1(command) => self.v1_command(command),
            Command::Session(command) => self.session(command),
        }
        Ok(())
    }

    /// Cancels `session`'s turn: its pending questions, its v1 terminals, and
    /// the harness's work.
    async fn cancel_turn(
        &mut self,
        session: String,
        reply: Option<oneshot::Sender<Result<()>>>,
    ) -> Result<()> {
        self.incoming.cancel_session(&session);
        let line = match &self.dialect {
            Dialect::V1(inbound) => {
                inbound.cancel_session(&session);
                notification_line(&v1::wire::CancelNotification::new(session))
            }
            Dialect::Pending(_) | Dialect::V2 => {
                notification_line(&CancelSessionNotification::new(session))
            }
        };
        let Some(reply) = reply else {
            self.prompt_boundary();
            if let Ok(line) = line {
                self.try_send(line);
            }
            return Ok(());
        };
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                reply_to(reply, Err(error));
                return Ok(());
            }
        };
        if let Err(reason) = Self::send(&self.outgoing, line, CANCEL_WRITE_TIMEOUT).await {
            reply_to(reply, Err(Error::Closed(reason.to_owned())));
            return Err(Error::Closed(reason.to_owned()));
        }
        reply_to(reply, Ok(()));
        Ok(())
    }

    /// What writing a request means to the session.
    fn written(&mut self, kind: &RequestKind) {
        if let RequestKind::V1Prompt { session } = kind {
            if let Some(sink) = &mut self.session {
                sink.prompt_written();
            }
            self.deliver(v1::Inbound::prompt_sent(session), observed_at(), 0);
        }
    }

    fn v1_command(&mut self, command: V1Command) {
        let Dialect::V1(inbound) = &mut self.dialect else {
            return;
        };
        match command {
            V1Command::Options(reply) => reply_to(reply, inbound.options()),
            V1Command::ModeSet(mode, reply) => reply_to(reply, inbound.mode_set(mode)),
        }
    }

    fn session(&mut self, command: SessionCommand) {
        let session = self
            .session
            .as_mut()
            .expect("a session command implies a bound session");
        if matches!(command, SessionCommand::Prepare(..))
            && let Dialect::V1(inbound) = &mut self.dialect
        {
            for snapshot in inbound.terminal_snapshots() {
                session.observe(snapshot);
            }
        }
        session.command(command);
    }

    fn can_read(&self) -> bool {
        self.session
            .as_ref()
            .is_none_or(|session| session.can_read())
    }

    fn prompt_boundary(&mut self) {
        if let Some(session) = &mut self.session {
            session.prompt_boundary();
        }
    }

    /// Routes one session update; `false` when the opening buffer overflowed.
    fn deliver(
        &mut self,
        notification: UpdateSessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        if let Some(session) = &mut self.session {
            return session.deliver(notification, observed_at, frame_bytes);
        }
        self.updates.deliver(notification);
        true
    }

    async fn dispatch(&mut self, line: &str) -> Result<()> {
        match serde_json::from_str::<RawJsonRpcMessage>(line) {
            Ok(RawJsonRpcMessage::Notification(notification)) => {
                self.notification(notification, line.len())?;
            }
            Ok(RawJsonRpcMessage::Request(request)) => {
                if let Some(reply) = self.request(request).await {
                    Self::reply(&self.outgoing, reply).await?;
                }
            }
            Ok(RawJsonRpcMessage::Response(response)) => self.response(response),
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "invalid ACP JSON-RPC frame"
            ),
        }
        Ok(())
    }

    async fn request(&mut self, request: RawJsonRpcRequest) -> Option<RawJsonRpcResponse> {
        match &mut self.dialect {
            Dialect::V1(inbound) => inbound.request(&mut self.incoming, request).await,
            Dialect::V2 => self.incoming.dispatch(request),
            Dialect::Pending(_) => Some(crate::interaction::response(
                request.id,
                Err(agent_client_protocol::Error::method_not_found()),
            )),
        }
    }

    fn notification(
        &mut self,
        notification: RawJsonRpcNotification,
        frame_bytes: usize,
    ) -> Result<()> {
        let params = notification
            .params
            .map_or(Value::Null, RawJsonRpcParams::into_value);
        let method = &notification.method;
        if CancelRequestNotification::matches_method(method) {
            if let Ok(cancel) = CancelRequestNotification::parse_message(method, &params) {
                self.incoming
                    .cancel_request(&RawJsonRpcId::from(cancel.request_id));
            }
            return Ok(());
        }
        let events = match &mut self.dialect {
            Dialect::Pending(_) => Vec::new(),
            Dialect::V1(inbound) => {
                let replays = self
                    .pending
                    .values()
                    .filter_map(|waiter| match &waiter.kind {
                        RequestKind::V1Load(watch) => Some(watch),
                        RequestKind::Control
                        | RequestKind::Prompt
                        | RequestKind::V1Prompt { .. } => None,
                    });
                inbound.notification(method, &params, replays)
            }
            Dialect::V2 => v2_events(method, &params),
        };
        for event in events {
            match event {
                Event::Update(update) => {
                    if !self.deliver(*update, observed_at(), frame_bytes) {
                        return Err(Error::Closed(
                            "ACP session update buffer overflow".to_owned(),
                        ));
                    }
                }
                Event::ElicitationComplete(id) => self.incoming.complete_elicitation(&id),
            }
        }
        Ok(())
    }

    fn response(&mut self, response: RawJsonRpcResponse) {
        let (id, result) = match response {
            RawJsonRpcResponse::Result { id, result } => (id, Ok(result)),
            RawJsonRpcResponse::Error { id, error } => (id, Err(error.into_acp_error())),
        };
        let RawJsonRpcId::Number(id) = id else {
            return;
        };
        let Some(waiter) = self.pending.remove(&id) else {
            return;
        };
        if let (Dialect::V1(inbound), Ok(value)) = (&mut self.dialect, &result) {
            inbound.response(&waiter.method, value);
        }
        match &waiter.kind {
            RequestKind::Prompt => {
                if let Some(session) = &mut self.session {
                    let accepted = result.as_ref().ok().and_then(|value| {
                        PromptResponse::from_json(&waiter.method, value.clone()).ok()
                    });
                    match accepted {
                        Some(response) => {
                            session.prompt_accepted(response.message_id.0.to_string());
                        }
                        // The caller sees the refusal, or the reply it cannot
                        // read, as the prompt's failure.
                        None => session.prompt_boundary(),
                    }
                }
            }
            RequestKind::V1Prompt { session } => {
                let idle = v1::Inbound::prompt_answered(session, result.clone());
                self.deliver(idle, observed_at(), 0);
            }
            RequestKind::Control | RequestKind::V1Load(_) => {}
        }
        reply_to(
            waiter.response,
            result.map_err(|source| Error::protocol(&waiter.method, source)),
        );
    }

    fn try_notify(&self, notification: &impl JsonRpcNotification) {
        if let Ok(line) = notification_line(notification) {
            self.try_send(line);
        }
    }

    fn try_send(&self, line: String) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.outgoing.try_send(line) {
            tracing::debug!("skipped best-effort ACP notification while outgoing queue was full");
        }
    }

    async fn reply(outgoing: &mpsc::Sender<String>, reply: RawJsonRpcResponse) -> Result<()> {
        let id = reply.id().clone();
        let line = match encode(&RawJsonRpcMessage::Response(reply)) {
            Ok(line) => line,
            Err(Error::FrameTooLarge) => {
                let error = agent_client_protocol::Error::internal_error()
                    .data("outgoing ACP frame exceeded maximum line length");
                encode(&RawJsonRpcMessage::response(id, Err(error)))?
            }
            Err(error) => return Err(error),
        };
        Self::send(outgoing, line, OUTGOING_WRITE_TIMEOUT)
            .await
            .map_err(|reason| Error::Closed(reason.to_owned()))
    }

    async fn send(
        outgoing: &mpsc::Sender<String>,
        line: String,
        limit: Duration,
    ) -> std::result::Result<(), &'static str> {
        match tokio::time::timeout(limit, outgoing.send(line)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("the harness closed its input"),
            Err(_) => Err("writing to the harness timed out"),
        }
    }
}

/// Waits for v1 terminal output, which only a v1 connection has.
async fn terminal_activity(dialect: &mut Dialect) {
    match dialect {
        Dialect::V1(inbound) => inbound.terminal_activity().await,
        Dialect::Pending(_) | Dialect::V2 => std::future::pending().await,
    }
}

/// The core events of one v2 notification.
fn v2_events(method: &str, params: &Value) -> Vec<Event> {
    if !AgentNotification::matches_method(method) {
        return Vec::new();
    }
    match AgentNotification::parse_message(method, params) {
        Ok(AgentNotification::UpdateSessionNotification(update)) => {
            vec![Event::Update(update)]
        }
        Ok(AgentNotification::CompleteElicitationNotification(complete)) => {
            vec![Event::ElicitationComplete(
                complete.elicitation_id.0.to_string(),
            )]
        }
        Ok(_) => Vec::new(),
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "invalid ACP notification"
            );
            Vec::new()
        }
    }
}

fn observed_at() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

fn reply_to<T>(reply: oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        tracing::trace!("connection caller dropped its reply");
    }
}

fn notification_line(notification: &impl JsonRpcNotification) -> Result<String> {
    let method = notification.method();
    let message = notification
        .to_untyped_message()
        .map_err(|error| Error::protocol(method, error))?;
    encode(
        &RawJsonRpcMessage::notification(message.method, message.params)
            .map_err(|error| Error::protocol(method, error))?,
    )
}

fn encode(message: &RawJsonRpcMessage) -> Result<String> {
    let line = serde_json::to_string(message)?;
    if line.len() > MAX_ACP_LINE_BYTES {
        return Err(Error::FrameTooLarge);
    }
    Ok(line)
}

async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    // Keep partial frames in this buffer across cancelled reads.
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<Option<String>> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&byte| byte == b'\n') {
            if buf.len().saturating_add(pos) > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "ACP JSON-RPC frame exceeded maximum line length",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len().saturating_add(available.len()) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ACP JSON-RPC frame exceeded maximum line length",
            ));
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(std::mem::take(buf))
        .map(Some)
        .map_err(|_error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "ACP frame is not UTF-8")
        })
}

pub async fn write(mut stdin: ChildStdin, mut lines: mpsc::Receiver<String>) -> String {
    while let Some(line) = lines.recv().await {
        match tokio::time::timeout(OUTGOING_WRITE_TIMEOUT, write_line(&mut stdin, &line)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return format!("writing to the harness: {error}"),
            Err(_) => return "writing to the harness timed out".to_owned(),
        }
    }
    "the harness input queue closed".to_owned()
}

async fn write_line(stdin: &mut ChildStdin, line: &str) -> std::io::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        interaction::ClientEvents, local_io::TerminalAccess, process::Harnesses,
        session::SessionCommand,
    };

    async fn host(harnesses: &Harnesses) -> Host {
        Host::new(
            TerminalAccess::Disabled,
            &std::env::temp_dir(),
            harnesses.exits(),
        )
        .await
        .expect("host without terminals")
    }

    /// An actor that stops while holding a session request fails it
    /// instead of leaving its caller to panic.
    #[tokio::test]
    async fn session_request_fails_when_the_actor_stops_holding_it() {
        let harnesses = Harnesses::default();
        let (outgoing, _lines) = mpsc::channel(1);
        let (connection, mut actor) = Connection::new(
            outgoing,
            Incoming::new(ClientEvents::default()),
            host(&harnesses).await,
            UpdateSink::Ignore,
            None,
        );
        let stop = async move {
            let held = actor.mailbox.recv().await;
            drop(actor);
            drop(held);
        };
        let (asked, ()) = tokio::join!(connection.session(SessionCommand::HasIdle), stop);
        assert!(matches!(asked, Err(Error::Closed(_))));
    }

    /// Abandoned terminal events leave the host idle: no event arrives, and
    /// its shutdown still finishes.
    #[tokio::test]
    async fn closed_terminal_events_stay_quiet() {
        let harnesses = Harnesses::default();
        let mut host = host(&harnesses).await;
        host.close_events();
        let waited = tokio::time::timeout(Duration::from_millis(50), host.update()).await;
        assert!(waited.is_err());
        host.shutdown().await;
    }
}
