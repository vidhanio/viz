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
        atomic::{AtomicI64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::{
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, RawJsonRpcId,
    RawJsonRpcMessage, RawJsonRpcParams, RawJsonRpcRequest, RawJsonRpcResponse,
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{Semaphore, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Error,
    error::Result,
    interaction::{Incoming, Job},
    schema::{AgentNotification, CancelRequestNotification, RequestId, SessionNotification},
};

/// Maximum single newline-delimited JSON-RPC frame accepted from an ACP
/// harness (`32 MiB`).
const MAX_ACP_LINE_BYTES: usize = viz_protocol::limits::MAX_WS_FRAME;
/// Maximum concurrent harness-initiated requests served per ACP connection.
pub const MAX_INCOMING_REQUESTS: usize = 32;

/// Receives each session update on the reader before the following frame.
pub type UpdateSink = Arc<dyn Fn(SessionNotification, i64, usize) -> bool + Send + Sync>;
pub type ResponseHook = Box<dyn FnOnce() + Send>;

struct Waiter {
    method: String,
    response: oneshot::Sender<Result<Value>>,
    on_response: Option<ResponseHook>,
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

    fn send(&self, message: &RawJsonRpcMessage) -> Result<()> {
        if self.closed.is_cancelled() || self.failed.is_cancelled() {
            return Err(self.closed_error());
        }
        let line = serde_json::to_string(message)?;
        if line.len() > MAX_ACP_LINE_BYTES {
            self.fail("outgoing ACP frame exceeded maximum line length");
            return Err(self.closed_error());
        }
        self.outgoing.try_send(line).map_err(|error| {
            if matches!(error, mpsc::error::TrySendError::Full(_)) {
                self.fail("outgoing ACP queue overflow");
            }
            self.closed_error()
        })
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

    pub fn notify(&self, notification: &impl JsonRpcNotification) -> Result<()> {
        let message = notification
            .to_untyped_message()
            .map_err(|error| Error::protocol(notification.method(), error))?;
        self.send(
            &RawJsonRpcMessage::notification(message.method, message.params)
                .map_err(|error| Error::protocol(notification.method(), error))?,
        )
    }

    pub async fn request<R: JsonRpcRequest>(
        &self,
        request: R,
        on_response: Option<ResponseHook>,
    ) -> Result<R::Response> {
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
        self.send(&message)?;
        guard.sent = true;
        let result = response.await.map_err(|_| self.closed_error())??;
        R::Response::from_json(request.method(), result)
            .map_err(|error| Error::protocol(request.method(), error))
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
                let _ = self
                    .connection
                    .notify(&CancelRequestNotification::new(RequestId::Number(self.id)));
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
                    dispatch(&connection, &updates, &jobs, &line);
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

fn dispatch(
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
                            if !updates(update, observed_at, line.len()) {
                                connection.fail("ACP session update buffer overflow");
                            }
                        }
                    }
                    Err(error) => tracing::warn!(%error, "invalid ACP notification"),
                }
            }
        }
        Ok(RawJsonRpcMessage::Request(request)) => dispatch_request(connection, jobs, request),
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
        Err(error) => tracing::warn!(%error, "invalid ACP JSON-RPC frame"),
    }
}

fn dispatch_request(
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
        let _ = connection.send(&reply);
        return;
    };
    let job = connection.incoming.prepare(request);
    if jobs.try_send((job, permit)).is_err() {
        connection.fail("ACP incoming job queue unavailable");
    }
}

impl Connection {
    pub async fn answer(&self, (job, _permit): (Job, tokio::sync::OwnedSemaphorePermit)) {
        let reply = job.answer(&self.closed).await;
        let _ = self.send(&reply);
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
        if let Err(error) = write_line(&mut stdin, &line).await {
            return format!("writing to the harness: {error}");
        }
    }
    "the harness input queue closed".to_owned()
}

async fn write_line(stdin: &mut ChildStdin, line: &str) -> std::io::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}
