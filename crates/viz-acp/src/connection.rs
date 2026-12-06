//! Supervised ACP v1 over newline-delimited JSON-RPC. The session task owns
//! stdout framing, request correlation and update routing, so a prompt reply
//! closes its update queue before the following frame is dispatched.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicI64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::{
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, RawJsonRpcId,
    RawJsonRpcMessage, RawJsonRpcNotification, RawJsonRpcParams, RawJsonRpcResponse,
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, watch},
};

use crate::{
    Error, ObservedUpdate,
    error::Result,
    interaction::Incoming,
    local_io::Host,
    schema::{
        AgentNotification, CancelNotification, CancelRequestNotification, RequestId,
        SessionConfigOption, SessionNotification, SessionUpdate,
    },
    session::{SessionCommand, SessionSink},
};

const MAX_ACP_LINE_BYTES: usize = 32 * 1024 * 1024;
pub const OUTGOING_CAPACITY: usize = 128;
const OUTGOING_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;

pub enum UpdateSink {
    Ignore,
    Options(watch::Sender<Option<Vec<SessionConfigOption>>>),
    Replay {
        session: String,
        bytes: usize,
        updates: Vec<ObservedUpdate>,
        completed: oneshot::Sender<Vec<ObservedUpdate>>,
    },
}

impl UpdateSink {
    fn deliver(
        &mut self,
        notification: SessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        match self {
            Self::Ignore => true,
            Self::Options(send) => {
                if let SessionUpdate::ConfigOptionUpdate(update) = notification.update {
                    send.send_replace(Some(update.config_options));
                }
                true
            }
            Self::Replay {
                session,
                bytes,
                updates,
                ..
            } => {
                if notification.session_id.0.as_ref() == session.as_str() {
                    *bytes += frame_bytes;
                    if *bytes > MAX_REPLAY_BYTES {
                        return false;
                    }
                    updates.push(ObservedUpdate {
                        update: notification.update,
                        observed_at,
                    });
                }
                true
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
    Session(SessionCommand),
}

enum RequestKind {
    Control,
    Load {
        session: String,
        activity: watch::Sender<Option<tokio::time::Instant>>,
    },
    Prompt,
}

struct Waiter {
    method: String,
    response: oneshot::Sender<Result<Value>>,
    kind: RequestKind,
    queued: Option<oneshot::Sender<()>>,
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
                host,
                updates,
                session,
                pending: HashMap::new(),
            },
        )
    }

    pub const fn closed(&self) -> &Closed {
        &self.closed
    }

    pub async fn session<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> SessionCommand,
    ) -> T {
        let (reply, result) = oneshot::channel();
        if self
            .commands
            .send(Command::Session(command(reply)))
            .is_err()
        {
            tracing::trace!("connection actor stopped before a session command");
        }
        result
            .await
            .expect("session task replies while its handle lives")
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
        if self
            .commands
            .send(Command::CancelTurn {
                session: session.to_owned(),
                reply: None,
            })
            .is_err()
        {
            tracing::trace!("connection actor stopped before a cancel");
        }
    }

    pub async fn request<R: JsonRpcRequest>(&self, request: R) -> Result<R::Response> {
        self.request_inner(request, RequestKind::Control, None, None)
            .await
    }

    pub async fn prompt(
        &self,
        request: crate::schema::PromptRequest,
        queued: oneshot::Sender<()>,
    ) -> Result<crate::schema::PromptResponse> {
        self.request_inner(request, RequestKind::Prompt, None, Some(queued))
            .await
    }

    pub async fn load(
        &self,
        request: crate::schema::LoadSessionRequest,
        session: &str,
    ) -> Result<crate::schema::LoadSessionResponse> {
        let (activity, observed) = watch::channel(None);
        self.request_inner(
            request,
            RequestKind::Load {
                session: session.to_owned(),
                activity,
            },
            Some(observed),
            None,
        )
        .await
    }

    async fn request_inner<R: JsonRpcRequest>(
        &self,
        request: R,
        kind: RequestKind,
        activity: Option<watch::Receiver<Option<tokio::time::Instant>>>,
        queued: Option<oneshot::Sender<()>>,
    ) -> Result<R::Response> {
        let method = request.method();
        let msg = request
            .to_untyped_message()
            .map_err(|error| Error::protocol(method, error))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = RawJsonRpcMessage::request(msg.method, msg.params, id)
            .map_err(|error| Error::protocol(method, error))?;
        let line = encode(&message)?;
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
        let value = tokio::select! {
            biased;
            value = result => {
                pending.request = None;
                value.map_err(|_error| self.closed.error())??
            }
            () = replay_idle(activity) => {
                pending.request = None;
                if self
                    .commands
                    .send(Command::Abandon { id, cancel: false })
                    .is_err()
                {
                    tracing::trace!("connection actor stopped before abandoning a request");
                }
                Value::Object(serde_json::Map::new())
            }
        };
        R::Response::from_json(method, value).map_err(|error| Error::protocol(method, error))
    }
}

struct Pending<'a> {
    connection: &'a Connection,
    request: Option<i64>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.request
            && self
                .connection
                .commands
                .send(Command::Abandon { id, cancel: true })
                .is_err()
        {
            tracing::trace!("connection actor stopped before abandoning a request");
        }
    }
}

async fn replay_idle(activity: Option<watch::Receiver<Option<tokio::time::Instant>>>) {
    let Some(mut activity) = activity else {
        return std::future::pending().await;
    };
    loop {
        let last = *activity.borrow_and_update();
        if let Some(last) = last {
            tokio::select! {
                biased;
                change = activity.changed() => {
                    if change.is_err() {
                        return std::future::pending().await;
                    }
                }
                () = tokio::time::sleep_until(last + Duration::from_secs(2)) => return,
            }
        } else if activity.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

pub struct Actor {
    mailbox: mpsc::UnboundedReceiver<Command>,
    status: watch::Sender<Option<String>>,
    outgoing: mpsc::Sender<String>,
    incoming: Incoming,
    host: Host,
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
                () = self.host.update() => Ok(()),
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
        if matches!(self.updates, UpdateSink::Replay { .. })
            && let UpdateSink::Replay {
                updates, completed, ..
            } = std::mem::replace(&mut self.updates, UpdateSink::Ignore)
        {
            reply_to(completed, updates);
        }
    }

    pub async fn stop_terminals(&mut self) {
        self.host.shutdown().await;
    }

    pub fn abandon_terminal_events(&mut self) {
        self.host.close_events();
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
                Command::Abandon { .. } | Command::CancelTurn { reply: None, .. } => {}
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
                self.incoming.cancel_session(&session);
                self.host.cancel_session(&session);
                let notification = CancelNotification::new(session);
                if let Some(reply) = reply {
                    let line = match notification_line(&notification) {
                        Ok(line) => line,
                        Err(error) => {
                            reply_to(reply, Err(error));
                            return Ok(());
                        }
                    };
                    if let Err(reason) =
                        Self::send(&self.outgoing, line, CANCEL_WRITE_TIMEOUT).await
                    {
                        reply_to(reply, Err(Error::Closed(reason.to_owned())));
                        return Err(Error::Closed(reason.to_owned()));
                    }
                    reply_to(reply, Ok(()));
                } else {
                    self.prompt_boundary();
                    self.try_notify(&notification);
                }
            }
            Command::Session(command) => self.session(command),
        }
        Ok(())
    }

    fn session(&mut self, command: SessionCommand) {
        let session = self
            .session
            .as_mut()
            .expect("a session command implies a bound session");
        if matches!(command, SessionCommand::Prepare(..)) {
            self.host.flush();
        }
        session.command(command, &self.host);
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

    fn deliver(
        &mut self,
        notification: SessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        if let Some(session) = &mut self.session {
            return session.deliver(notification, observed_at, frame_bytes);
        }
        self.updates.deliver(notification, observed_at, frame_bytes)
    }

    async fn dispatch(&mut self, line: &str) -> Result<()> {
        match serde_json::from_str::<RawJsonRpcMessage>(line) {
            Ok(RawJsonRpcMessage::Notification(notification)) => {
                self.notification(notification, line.len())?;
            }
            Ok(RawJsonRpcMessage::Request(request)) => {
                if let Some(reply) = self.incoming.dispatch(&mut self.host, request).await {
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
        } else if AgentNotification::matches_method(method) {
            match AgentNotification::parse_message(method, &params) {
                Ok(AgentNotification::SessionNotification(update)) => {
                    self.observe_load_replay(&update);
                    if !self.deliver(update, observed_at(), frame_bytes) {
                        return Err(Error::Closed(
                            "ACP session update buffer overflow".to_owned(),
                        ));
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "invalid ACP notification"
                ),
            }
        }
        Ok(())
    }

    fn response(&mut self, response: RawJsonRpcResponse) {
        let (id, result) = match response {
            RawJsonRpcResponse::Result { id, result } => (id, Ok(result)),
            RawJsonRpcResponse::Error { id, error } => (id, Err(error.into_acp_error())),
        };
        if let RawJsonRpcId::Number(id) = id
            && let Some(waiter) = self.pending.remove(&id)
        {
            if matches!(waiter.kind, RequestKind::Prompt)
                && let Some(session) = &mut self.session
            {
                session.prompt_boundary();
            }
            reply_to(
                waiter.response,
                result.map_err(|source| Error::protocol(&waiter.method, source)),
            );
        }
    }

    fn observe_load_replay(&self, notification: &SessionNotification) {
        if !matches!(notification.update, SessionUpdate::UserMessageChunk(_))
            && !crate::session::is_replay_agent_update(&notification.update)
        {
            return;
        }
        for waiter in self.pending.values() {
            if let RequestKind::Load { session, activity } = &waiter.kind
                && notification.session_id.0.as_ref() == session
            {
                activity.send_replace(Some(tokio::time::Instant::now()));
            }
        }
    }

    fn try_notify(&self, notification: &impl JsonRpcNotification) {
        let Ok(line) = notification_line(notification) else {
            return;
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.outgoing.try_send(line) {
            tracing::debug!(
                method = notification.method(),
                "skipped best-effort ACP notification while outgoing queue was full"
            );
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
