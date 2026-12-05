//! Supervised ACP v1 over newline-delimited JSON-RPC.
//!
//! The SDK's incoming actor awaits dispatch before routing the next frame; its
//! typed schema and raw envelopes are used here. The 5.5 process launcher
//! inherits the environment and has no working-directory setting. This
//! transport starts the child with a scrubbed environment and explicit cwd,
//! signals the process group before reaping its leader.
//! A synchronous response hook installs the prompt boundary before the next
//! update can reach a session. Dropping a pending request sends the typed
//! `$/cancel_request` notification; cancelling a turn sends `session/cancel`.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::{
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, RawJsonRpcId,
    RawJsonRpcMessage, RawJsonRpcParams, RawJsonRpcRequest, RawJsonRpcResponse,
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{Semaphore, mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, ObservedUpdate,
    error::Result,
    interaction::{Incoming, Job},
    schema::{
        AgentNotification, CancelRequestNotification, RequestId, SessionConfigOption,
        SessionNotification, SessionUpdate,
    },
    session::SessionSink,
};

/// Maximum single newline-delimited JSON-RPC frame accepted from an ACP
/// harness (`32 MiB`).
const MAX_ACP_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum concurrent harness-initiated requests served per ACP connection.
pub const MAX_INCOMING_REQUESTS: usize = 32;
/// Bounded outgoing queue capacity for requests, replies, and busy rejections.
pub const OUTGOING_CAPACITY: usize = 128;
/// Maximum time an async caller waits for capacity on the outgoing stdin queue.
const OUTGOING_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard byte cap for disposable `session/load` history replays (`32 MiB`).
const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;

/// Receives each session update on the reader before the following frame.
pub enum UpdateSink {
    Ignore,
    Options(watch::Sender<Option<Vec<SessionConfigOption>>>),
    Replay {
        session: String,
        buffer: Arc<Mutex<(usize, Vec<ObservedUpdate>)>>,
    },
    Session(SessionSink),
}

impl UpdateSink {
    async fn deliver(
        &self,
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
            Self::Replay { session, buffer } => {
                if notification.session_id.0.as_ref() == session.as_str() {
                    let mut replay = buffer.lock().expect("ACP replay buffer poisoned");
                    replay.0 += frame_bytes;
                    if replay.0 > MAX_REPLAY_BYTES {
                        return false;
                    }
                    replay.1.push(ObservedUpdate {
                        update: notification.update,
                        observed_at,
                    });
                }
                true
            }
            Self::Session(sink) => sink.deliver(notification, observed_at, frame_bytes).await,
        }
    }
}

pub type ResponseHook = Box<dyn FnOnce() + Send>;

struct Waiter {
    method: String,
    response: oneshot::Sender<Result<Value>>,
    on_response: Option<ResponseHook>,
    load: Option<(String, watch::Sender<Option<tokio::time::Instant>>)>,
}

pub struct Connection {
    outgoing: mpsc::Sender<String>,
    pending: Mutex<HashMap<i64, Waiter>>,
    next_id: AtomicI64,
    pub closed: CancellationToken,
    reason: OnceLock<String>,
    pub failed: CancellationToken,
    pub incoming: Arc<Incoming>,
    incoming_permits: Arc<Semaphore>,
}

impl Connection {
    pub fn new(outgoing: mpsc::Sender<String>, incoming: Incoming) -> Self {
        Self {
            outgoing,
            pending: Mutex::default(),
            next_id: AtomicI64::new(1),
            closed: CancellationToken::new(),
            reason: OnceLock::new(),
            failed: CancellationToken::new(),
            incoming: Arc::new(incoming),
            incoming_permits: Arc::new(Semaphore::new(MAX_INCOMING_REQUESTS)),
        }
    }

    fn encode(&self, message: &RawJsonRpcMessage) -> Result<String> {
        if self.closed.is_cancelled() || self.failed.is_cancelled() {
            return Err(self.closed_error());
        }
        let line = serde_json::to_string(message)?;
        if line.len() > MAX_ACP_LINE_BYTES {
            return Err(Error::FrameTooLarge);
        }
        Ok(line)
    }

    async fn send_with_timeout(&self, message: &RawJsonRpcMessage, limit: Duration) -> Result<()> {
        let line = self.encode(message)?;
        tokio::select! {
            biased;
            () = self.closed.cancelled() => Err(self.closed_error()),
            () = self.failed.cancelled() => Err(self.closed_error()),
            result = tokio::time::timeout(limit, self.outgoing.send(line)) => match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(self.closed_error()),
                Err(_) => {
                    self.fail("writing to the harness timed out");
                    Err(self.closed_error())
                }
            },
        }
    }

    async fn send(&self, message: &RawJsonRpcMessage) -> Result<()> {
        self.send_with_timeout(message, OUTGOING_WRITE_TIMEOUT)
            .await
    }

    fn fail(&self, reason: &str) {
        let _ = self.reason.set(reason.to_owned());
        self.failed.cancel();
    }

    pub fn close(&self, reason: String) {
        let _ = self.reason.set(reason);
        self.closed.cancel();
        let waiters = std::mem::take(&mut *self.pending.lock().expect("ACP pending lock poisoned"));
        for (_, waiter) in waiters {
            let _ = waiter.response.send(Err(self.closed_error()));
        }
    }

    pub fn reason(&self) -> String {
        self.reason
            .get()
            .cloned()
            .unwrap_or_else(|| "the harness closed its input".to_owned())
    }

    fn closed_error(&self) -> Error {
        Error::Closed(self.reason())
    }

    pub async fn notify(
        &self,
        notification: &(impl JsonRpcNotification + Sync),
        limit: Duration,
    ) -> Result<()> {
        let message = notification
            .to_untyped_message()
            .map_err(|error| Error::protocol(notification.method(), error))?;
        self.send_with_timeout(
            &RawJsonRpcMessage::notification(message.method, message.params)
                .map_err(|error| Error::protocol(notification.method(), error))?,
            limit,
        )
        .await
    }

    /// Best-effort synchronous notification used from `Drop` guards without
    /// killing the connection on transient backpressure.
    pub fn try_notify(&self, notification: &impl JsonRpcNotification) {
        let Ok(message) = notification.to_untyped_message() else {
            return;
        };
        let Ok(message) = RawJsonRpcMessage::notification(message.method, message.params) else {
            return;
        };
        let Ok(line) = self.encode(&message) else {
            return;
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self.outgoing.try_send(line) {
            tracing::debug!(
                method = notification.method(),
                "skipped best-effort ACP notification while outgoing queue was full"
            );
        }
    }

    pub async fn request<R: JsonRpcRequest>(
        &self,
        request: R,
        on_response: Option<ResponseHook>,
    ) -> Result<R::Response> {
        self.request_inner(request, on_response, None, None).await
    }

    /// Like [`Self::request`], but flags `queued` once the request frame has
    /// been accepted by the outgoing queue. A failure before that point proves
    /// the harness never saw the request; acceptance does not prove the writer
    /// wrote it to the harness.
    pub async fn request_tracked<R: JsonRpcRequest>(
        &self,
        request: R,
        on_response: Option<ResponseHook>,
        queued: Arc<AtomicBool>,
    ) -> Result<R::Response> {
        self.request_inner(request, on_response, None, Some(queued))
            .await
    }

    pub async fn load(
        &self,
        request: crate::schema::LoadSessionRequest,
        session: &str,
    ) -> Result<crate::schema::LoadSessionResponse> {
        self.request_inner(request, None, Some(session), None).await
    }

    async fn request_inner<R: JsonRpcRequest>(
        &self,
        request: R,
        on_response: Option<ResponseHook>,
        load_session: Option<&str>,
        queued: Option<Arc<AtomicBool>>,
    ) -> Result<R::Response> {
        let (load, activity) = load_session.map_or_else(
            || (None, None),
            |session| {
                let (tx, rx) = watch::channel(None);
                (Some((session.to_owned(), tx)), Some(rx))
            },
        );
        let msg = request
            .to_untyped_message()
            .map_err(|error| Error::protocol(request.method(), error))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = RawJsonRpcMessage::request(msg.method, msg.params, id)
            .map_err(|error| Error::protocol(request.method(), error))?;
        let (waiter, response) = oneshot::channel();
        self.pending
            .lock()
            .expect("ACP pending lock poisoned")
            .insert(
                id,
                Waiter {
                    method: request.method().to_owned(),
                    response: waiter,
                    on_response,
                    load,
                },
            );
        let mut guard = Pending {
            connection: self,
            id,
            sent: false,
        };
        if self.closed.is_cancelled() {
            return Err(self.closed_error());
        }
        self.send(&message).await?;
        guard.sent = true;
        if let Some(queued) = queued {
            queued.store(true, Ordering::Release);
        }
        let result = if let Some(activity) = activity {
            tokio::select! {
                biased;
                result = response => result.map_err(|_| self.closed_error())??,
                () = replay_idle(activity) => {
                    guard.sent = false;
                    Value::Object(serde_json::Map::new())
                }
            }
        } else {
            response.await.map_err(|_| self.closed_error())??
        };
        R::Response::from_json(request.method(), result)
            .map_err(|error| Error::protocol(request.method(), error))
    }

    fn observe_load_replay(&self, notification: &SessionNotification) {
        if !matches!(notification.update, SessionUpdate::UserMessageChunk(_))
            && !crate::session::is_replay_agent_update(&notification.update)
        {
            return;
        }
        let pending = self.pending.lock().expect("ACP pending lock poisoned");
        for (session, updates) in pending.values().filter_map(|waiter| waiter.load.as_ref()) {
            if notification.session_id.0.as_ref() == session {
                updates.send_replace(Some(tokio::time::Instant::now()));
            }
        }
    }
}

/// Some harnesses stream history without a session/load reply. A quiet window
/// after replay traffic allows restore to complete without cancelling the load.
async fn replay_idle(mut activity: watch::Receiver<Option<tokio::time::Instant>>) {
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

struct Pending<'a> {
    connection: &'a Connection,
    id: i64,
    sent: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let pending = self
            .connection
            .pending
            .lock()
            .expect("ACP pending lock poisoned")
            .remove(&self.id);
        if let Some(waiter) = pending {
            if let Some(hook) = waiter.on_response {
                hook();
            }
            if self.sent {
                self.connection
                    .try_notify(&CancelRequestNotification::new(RequestId::Number(self.id)));
            }
        }
    }
}

pub async fn read(
    stdout: ChildStdout,
    connection: Arc<Connection>,
    updates: UpdateSink,
    jobs: mpsc::Sender<(Job, tokio::sync::OwnedSemaphorePermit)>,
) -> String {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        match read_bounded_line(&mut reader, &mut buf, MAX_ACP_LINE_BYTES).await {
            Ok(Some(line)) => {
                if !line.trim().is_empty() {
                    dispatch(&connection, &updates, &jobs, &line).await;
                    if connection.failed.is_cancelled() {
                        return connection.reason();
                    }
                }
            }
            Ok(None) => return "the harness closed its output".to_owned(),
            Err(error) => return format!("reading from the harness: {error}"),
        }
    }
}

async fn dispatch(
    connection: &Connection,
    updates: &UpdateSink,
    jobs: &mpsc::Sender<(Job, tokio::sync::OwnedSemaphorePermit)>,
    line: &str,
) {
    match serde_json::from_str::<RawJsonRpcMessage>(line) {
        Ok(RawJsonRpcMessage::Notification(notification)) => {
            let params = notification
                .params
                .map_or(Value::Null, RawJsonRpcParams::into_value);
            let method = &notification.method;
            if CancelRequestNotification::matches_method(method) {
                if let Ok(cancel) = CancelRequestNotification::parse_message(method, &params) {
                    connection
                        .incoming
                        .cancel_request(&RawJsonRpcId::from(cancel.request_id));
                }
            } else if AgentNotification::matches_method(method) {
                match AgentNotification::parse_message(method, &params) {
                    Ok(notification) => {
                        if let AgentNotification::SessionNotification(update) = notification {
                            let elapsed = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default();
                            let observed_at =
                                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
                            connection.observe_load_replay(&update);
                            if !updates.deliver(update, observed_at, line.len()).await {
                                connection.fail("ACP session update buffer overflow");
                            }
                        }
                    }
                    Err(error) => tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "invalid ACP notification"
                    ),
                }
            }
        }
        Ok(RawJsonRpcMessage::Request(request)) => {
            dispatch_request(connection, jobs, request).await;
        }
        Ok(RawJsonRpcMessage::Response(response)) => {
            let (id, result) = match response {
                RawJsonRpcResponse::Result { id, result } => (id, Ok(result)),
                RawJsonRpcResponse::Error { id, error } => (id, Err(error.into_acp_error())),
            };
            let RawJsonRpcId::Number(id) = id else { return };
            let waiter = connection
                .pending
                .lock()
                .expect("ACP pending lock poisoned")
                .remove(&id);
            if let Some(waiter) = waiter {
                if let Some(hook) = waiter.on_response {
                    hook();
                }
                let _ = waiter
                    .response
                    .send(result.map_err(|source| Error::protocol(&waiter.method, source)));
            }
        }
        Err(error) => tracing::warn!(
            error = &error as &dyn std::error::Error,
            "invalid ACP JSON-RPC frame"
        ),
    }
}

async fn dispatch_request(
    connection: &Connection,
    jobs: &mpsc::Sender<(Job, tokio::sync::OwnedSemaphorePermit)>,
    request: RawJsonRpcRequest,
) {
    let Ok(permit) = Arc::clone(&connection.incoming_permits).try_acquire_owned() else {
        tracing::warn!(
            method = %request.method,
            "ACP incoming request concurrency limit reached"
        );
        let reply = RawJsonRpcMessage::response(
            request.id,
            Err(agent_client_protocol::Error::internal_error()
                .data("too many concurrent ACP requests")),
        );
        let _ = connection.send(&reply).await;
        return;
    };
    let job = connection.incoming.prepare(request);
    if jobs.send((job, permit)).await.is_err() {
        connection.fail("ACP incoming job queue unavailable");
    }
}

impl Connection {
    pub async fn answer(&self, (job, _permit): (Job, tokio::sync::OwnedSemaphorePermit)) {
        let reply = job.answer(&self.closed).await;
        if matches!(self.send(&reply).await, Err(Error::FrameTooLarge))
            && let RawJsonRpcMessage::Response(
                RawJsonRpcResponse::Result { id, .. } | RawJsonRpcResponse::Error { id, .. },
            ) = reply
        {
            let error = agent_client_protocol::Error::internal_error()
                .data("outgoing ACP frame exceeded maximum line length");
            let _ = self
                .send(&RawJsonRpcMessage::response(id, Err(error)))
                .await;
        }
    }
}

async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<Option<String>> {
    buf.clear();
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
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "ACP frame is not UTF-8"))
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
