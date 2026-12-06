//! Newline-delimited JSON-RPC connections and their notification queue.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use serde_json::value::RawValue;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
    net::UnixStream,
    sync::{mpsc, oneshot, watch},
};
use viz_protocol::{
    AttachmentContent, Base64Bytes, BlobInfo, ContentVariant, EntryContent, EntryId, FileBytes,
    FileRoot, HELLO, HarnessRequestId, Hello, HelloError, HelloRequest, Method, Notification,
    PROTOCOL_VERSION, PeerHello, ReadAttachment, ReadEntry, ReadFileBytes, ReadRequestBody,
    RequestBody, StageBlob, StreamId, ThreadId,
    rpc::{Id, Response, RpcError},
};

use crate::{
    Endpoint, Error, Result,
    content::{DownloadedContent, bounded, too_large},
    line::Lines,
    ssh::{SshProcess, SshStream},
};

/// The receive queue never waits for subscription consumers.
const NOTIFICATION_CAPACITY: usize = 1024;

/// Calls admitted to the connection writer before senders wait.
const CALL_CAPACITY: usize = 64;

/// Async byte stream underlying a viz connection.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Identity and mode for a server-to-server connection.
#[derive(Debug, Clone, Copy)]
pub struct PeerIdentity<'a> {
    /// Environment initiating the connection.
    pub source: &'a str,
    /// Selects the peer RPC scope instead of the operator gateway.
    pub delegation: bool,
}

/// A connected client. Cheap to clone; calls may run concurrently.
#[derive(Debug, Clone)]
pub struct Client {
    transport: Transport,
}

/// A fresh connection: the client, its notifications, and the serving
/// environment from the handshake.
#[derive(Debug)]
pub struct Connection {
    /// Handle for calls.
    pub client: Client,
    /// Notifications pushed by the server. Ends when the connection closes.
    pub notifications: Notifications,
    /// The serving environment, from the handshake.
    pub hello: Hello,
    /// Whether the server shares this process's machine, so workspace paths in
    /// its replies name files on the local filesystem. False when either side
    /// lacks a machine identifier, since locality cannot then be established.
    pub same_host: bool,
}

/// Dropped notification identities. Every active subscription must be rebuilt
/// from a fresh baseline.
#[derive(Debug, Default)]
pub struct NotificationGap {
    all: bool,
    harnesses: bool,
}

impl NotificationGap {
    const fn all(harnesses: bool) -> Self {
        Self {
            all: true,
            harnesses,
        }
    }

    /// Whether the harness list changed among the dropped updates.
    #[must_use]
    pub const fn harnesses(&self) -> bool {
        self.harnesses
    }

    /// Whether an update for this stream may have been dropped.
    #[must_use]
    pub const fn affects(&self, _stream: StreamId) -> bool {
        self.all
    }
}

/// One delivered subscription update.
#[derive(Debug)]
pub enum NotificationEvent {
    /// A notification the receiver can apply.
    Note(Notification),
    /// Updates were dropped. Rebuild every subscription this gap affects with
    /// a new stream ID.
    Lagged(NotificationGap),
}

/// Queued subscription updates for one connection.
#[derive(Debug)]
pub struct Notifications {
    receiver: mpsc::Receiver<NotificationEvent>,
    lagged: Arc<AtomicBool>,
    harnesses: Arc<AtomicBool>,
    retired: HashSet<StreamId>,
}

impl Notifications {
    /// Reads the next notification or invalidation.
    ///
    /// Returns `None` when the connection closes.
    pub async fn recv(&mut self) -> Option<NotificationEvent> {
        if self.lagged.swap(false, Ordering::AcqRel) {
            while let Ok(event) = self.receiver.try_recv() {
                if let NotificationEvent::Note(note) = event
                    && let Some(stream) = note_stream(&note)
                {
                    self.retired.insert(stream);
                }
            }
            return Some(NotificationEvent::Lagged(NotificationGap::all(
                self.harnesses.swap(false, Ordering::AcqRel),
            )));
        }
        loop {
            let event = self.receiver.recv().await?;
            if let NotificationEvent::Note(note) = &event
                && note_stream(note).is_some_and(|stream| self.retired.contains(&stream))
            {
                continue;
            }
            return Some(event);
        }
    }
}

const fn note_stream(note: &Notification) -> Option<StreamId> {
    match note {
        Notification::ThreadDelta(delta) => Some(delta.stream),
        Notification::GitDelta(delta) => Some(delta.stream),
        Notification::WorkspaceDelta(delta) => Some(delta.stream),
        Notification::HarnessesChanged(_) => None,
    }
}

/// Sends a notification unless the queue is full, where it replaces the
/// backlog with one full-lag marker. The channel has a spare slot for that
/// marker.
fn push_note(
    notifications: &mpsc::Sender<NotificationEvent>,
    lagged: &AtomicBool,
    harnesses: &AtomicBool,
    deliver: bool,
    note: Notification,
) {
    if !deliver {
        return;
    }
    if let Err(mpsc::error::TrySendError::Full(note)) =
        notifications.try_send(NotificationEvent::Note(note))
    {
        lagged.store(true, Ordering::Release);
        if matches!(
            note,
            NotificationEvent::Note(Notification::HarnessesChanged(_))
        ) {
            harnesses.store(true, Ordering::Release);
        }
    }
}

#[derive(Debug)]
struct Call {
    id: u64,
    line: String,
    reply: oneshot::Sender<Result<Box<RawValue>, RpcError>>,
}

#[derive(Debug, Clone)]
struct Transport {
    calls: mpsc::Sender<Call>,
    close: mpsc::UnboundedSender<Arc<str>>,
    status: watch::Sender<Option<Arc<str>>>,
    next_id: Arc<AtomicU64>,
}

impl Transport {
    fn close_error(&self) -> Error {
        Error::Closed(
            self.close_reason()
                .unwrap_or_else(|| "the connection task exited".into()),
        )
    }

    fn is_closed(&self) -> bool {
        self.status.borrow().is_some()
    }

    fn close_reason(&self) -> Option<Arc<str>> {
        self.status.borrow().clone()
    }

    async fn closed(&self) {
        let mut status = self.status.subscribe();
        // A dropped sender also means the connection is closed.
        let _waited = status.wait_for(Option::is_some).await;
    }

    fn close(&self, reason: impl Into<Arc<str>>) {
        // The actor may already be gone; its status still reports the close.
        let _sent = self.close.send(reason.into());
    }

    async fn call(&self, method: &'static str, line: String, id: u64) -> Result<Box<RawValue>> {
        let (reply, result) = oneshot::channel();
        self.calls
            .send(Call { id, line, reply })
            .await
            .map_err(|_error| self.close_error())?;
        match result.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(rpc_error(method, error)),
            Err(_) => Err(self.close_error()),
        }
    }
}

/// Why the handshake did not complete.
enum Failed {
    Io(std::io::Error),
    Eof,
    Json(serde_json::Error),
    Error(Error),
}

struct Opened {
    lines: Lines<Box<dyn Io>>,
    endpoint: String,
    ssh: Option<(String, SshProcess)>,
}

/// Connects the raw byte stream of `endpoint` without speaking the protocol.
///
/// Used by a server to proxy a client's hello line to a peer before copying
/// bytes in both directions.
///
/// # Errors
///
/// Returns an error if the socket or SSH process cannot be opened.
pub async fn dial(endpoint: &Endpoint) -> Result<Box<dyn Io>> {
    let opened = open(endpoint).await?;
    Ok(opened.lines.into_inner().into_inner())
}

async fn open(endpoint: &Endpoint) -> Result<Opened> {
    let endpoint_name = endpoint.to_string();
    let (io, ssh): (Box<dyn Io>, _) = match endpoint {
        Endpoint::Unix { path } => {
            let stream = UnixStream::connect(path)
                .await
                .map_err(|source| Error::Connect {
                    endpoint: endpoint_name.clone(),
                    source: Box::new(source),
                })?;
            (Box::new(stream), None)
        }
        Endpoint::Ssh {
            destination,
            command,
        } => {
            let (stream, process) = SshStream::spawn(destination, command.as_deref())?;
            (Box::new(stream), Some((destination.clone(), process)))
        }
    };
    Ok(Opened {
        lines: Lines::new(io),
        endpoint: endpoint_name,
        ssh,
    })
}

impl Opened {
    async fn failure(self, failed: Failed) -> Error {
        match failed {
            Failed::Error(error) => error,
            Failed::Io(error) => match self.ssh {
                Some((destination, process)) => {
                    process
                        .failure(&destination, &format!("reading the handshake: {error}"))
                        .await
                }
                None => Error::Connect {
                    endpoint: self.endpoint,
                    source: Box::new(error),
                },
            },
            Failed::Eof => match self.ssh {
                Some((destination, process)) => {
                    process
                        .failure(
                            &destination,
                            "the server closed the connection during the handshake",
                        )
                        .await
                }
                None => {
                    Error::Closed("the server closed the connection during the handshake".into())
                }
            },
            Failed::Json(source) => match self.ssh {
                Some((destination, process)) => {
                    process
                        .failure(&destination, &format!("invalid handshake: {source}"))
                        .await
                }
                None => Error::Decode {
                    method: HELLO,
                    source,
                },
            },
        }
    }
}

impl Client {
    /// Connects to `environment`, this server's own when `None` or a peer it
    /// proxies to otherwise. The connection's I/O runs on a task spawned onto
    /// the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the server is unreachable, rejects the client, or
    /// speaks another protocol version.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime.
    pub async fn connect(endpoint: &Endpoint, environment: Option<&str>) -> Result<Connection> {
        Self::connect_with_peer(endpoint, environment, None).await
    }

    /// Connects a persistent connection scoped to peer requests.
    ///
    /// # Errors
    ///
    /// As [`Self::connect`].
    pub async fn connect_peer(
        endpoint: &Endpoint,
        destination: &str,
        peer: PeerIdentity<'_>,
    ) -> Result<Self> {
        Self::connect_with_peer(endpoint, Some(destination), Some(peer))
            .await
            .map(|connection| connection.client)
    }

    async fn connect_with_peer(
        endpoint: &Endpoint,
        environment: Option<&str>,
        peer: Option<PeerIdentity<'_>>,
    ) -> Result<Connection> {
        let mut opened = open(endpoint).await?;
        let hello = match handshake(&mut opened.lines, environment, peer).await {
            Ok(hello) => hello,
            Err(failed) => return Err(opened.failure(failed).await),
        };
        if hello.protocol != PROTOCOL_VERSION {
            return Err(Error::Protocol {
                server: hello.protocol,
            });
        }
        if let Some(expected) = environment
            && expected != hello.environment
        {
            return Err(Error::Environment {
                expected: expected.to_owned(),
                actual: hello.environment.clone(),
            });
        }
        // The first lookup reads the machine id (or spawns a helper on macOS
        // and Windows); later calls hit the process-wide cache.
        let local = tokio::task::spawn_blocking(viz_config::local_host_fingerprint)
            .await
            .ok()
            .flatten();
        let same_host = local.as_deref() == Some(hello.host.as_str());

        let (calls, call_rx) = mpsc::channel(CALL_CAPACITY);
        let (close, close_rx) = mpsc::unbounded_channel();
        let (status, _) = watch::channel(None);
        let (notes, notifications) = mpsc::channel(NOTIFICATION_CAPACITY + 1);
        let lagged = Arc::new(AtomicBool::new(false));
        let harnesses = Arc::new(AtomicBool::new(false));
        let transport = Transport {
            calls,
            close,
            status,
            next_id: Arc::new(AtomicU64::new(1)),
        };
        let actor = Actor {
            calls: call_rx,
            close: close_rx,
            status: transport.status.clone(),
            notifications: notes,
            lagged: Arc::clone(&lagged),
            harnesses: Arc::clone(&harnesses),
            deliver: peer.is_none(),
            pending: HashMap::new(),
        };
        tokio::spawn(actor.run(opened.lines));
        tracing::debug!(%endpoint, environment = %hello.environment, "connected to viz server");
        Ok(Connection {
            client: Self { transport },
            notifications: Notifications {
                receiver: notifications,
                lagged,
                harnesses,
                retired: HashSet::new(),
            },
            hello,
            same_host,
        })
    }

    /// Whether this connection has disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    /// The reason published by the connection task when it closed.
    #[must_use]
    pub fn close_reason(&self) -> Option<Arc<str>> {
        self.transport.close_reason()
    }

    /// Completes once this connection closes.
    pub async fn closed(&self) {
        self.transport.closed().await;
    }

    /// Closes the connection and fails calls that are still pending.
    pub fn close(&self) {
        self.transport.close("the client closed the connection");
    }

    /// Calls the method `params` belong to and decodes its result.
    ///
    /// # Errors
    ///
    /// Returns a transport, encoding, decoding, or server error.
    pub async fn request<M: Method>(&self, params: &M) -> Result<M::Response> {
        self.request_wire(params).await.map(M::response_value)
    }

    /// Calls a workspace mutation and returns its value and revision.
    ///
    /// # Errors
    ///
    /// See [`Self::request`].
    pub async fn request_revisioned<M, T>(&self, params: &M) -> Result<viz_protocol::Revisioned<T>>
    where
        M: Method<WireResponse = viz_protocol::Revisioned<T>>,
    {
        self.request_wire(params).await
    }

    async fn request_wire<M: Method>(&self, params: &M) -> Result<M::WireResponse> {
        let method = M::NAME;
        let id = self.transport.next_id.fetch_add(1, Ordering::Relaxed);
        let line = serde_json::to_string(&viz_protocol::rpc::Request::new(
            Id::Number(id),
            method,
            params,
        ))
        .map_err(|source| Error::Encode { method, source })?;
        let value = self.transport.call(method, line, id).await?;
        serde_json::from_str(value.get()).map_err(|source| Error::Decode { method, source })
    }

    /// Reads a thread-owned attachment (or its server-rendered preview
    /// thumbnail) up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_attachment(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        const METHOD: &str = "attachment.read";
        let AttachmentContent { mime, data } = self
            .request(&ReadAttachment {
                thread,
                attachment: attachment.to_owned(),
                variant,
            })
            .await?;
        bounded(METHOD, max_bytes, mime, data)
    }

    /// Reads a regular file (or its server-rendered preview thumbnail) up to
    /// `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        const METHOD: &str = "file.read";
        let FileBytes { mime, data } = self
            .request(&ReadFileBytes {
                root,
                path: path.to_owned(),
                variant,
            })
            .await?;
        bounded(METHOD, max_bytes, mime, data)
    }

    /// Writes original file bytes to `destination`.
    ///
    /// # Errors
    ///
    /// Returns an error if the transfer fails or the writer fails.
    pub async fn download_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let FileBytes { data, .. } = self
            .request(&ReadFileBytes {
                root,
                path: path.to_owned(),
                variant: ContentVariant::Original,
            })
            .await?;
        destination
            .write_all(&data.0)
            .await
            .map_err(Error::WriteContent)?;
        destination.flush().await.map_err(Error::WriteContent)
    }

    /// Reads the full bytes of a stored transcript entry up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_entry(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.get_entry_revisioned(thread, entry, max_bytes)
            .await
            .map(|(_, bytes)| bytes)
    }

    /// Reads full entry bytes and the stored revision they were read at.
    ///
    /// # Errors
    ///
    /// As [`Self::get_entry`].
    pub async fn get_entry_revisioned(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<(u64, Vec<u8>)> {
        const METHOD: &str = "entry.read";
        let EntryContent { revision, data } = self.request(&ReadEntry { thread, entry }).await?;
        if data.0.len() > max_bytes {
            return Err(too_large(METHOD, max_bytes));
        }
        Ok((revision, data.0))
    }

    /// Reads the whole body of a pending harness question.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
    pub async fn get_request_body(
        &self,
        thread: ThreadId,
        request: HarnessRequestId,
    ) -> Result<RequestBody> {
        self.request(&ReadRequestBody { thread, request }).await
    }

    /// Uploads one whole blob and returns its content-addressed metadata.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] when the server rejects or the blob exceeds
    /// [`viz_protocol::limits::ATTACHMENT_TOTAL_BYTES`], or [`Error::Closed`]
    /// if the connection closes.
    pub async fn stage_blob(&self, name: &str, mime: &str, bytes: &[u8]) -> Result<BlobInfo> {
        self.request(&StageBlob {
            name: name.to_owned(),
            mime: mime.to_owned(),
            data: Base64Bytes(bytes.to_vec()),
        })
        .await
    }
}

async fn handshake(
    lines: &mut Lines<Box<dyn Io>>,
    environment: Option<&str>,
    peer: Option<PeerIdentity<'_>>,
) -> std::result::Result<Hello, Failed> {
    let request = HelloRequest {
        protocol: PROTOCOL_VERSION,
        environment: environment.map(str::to_owned),
        peer: peer.map(|identity| PeerHello {
            source: identity.source.to_owned(),
            delegation: identity.delegation,
        }),
    };
    let line = serde_json::to_string(&viz_protocol::rpc::Request::new(
        Id::Number(0),
        HELLO,
        &request,
    ))
    .map_err(Failed::Json)?;
    lines.write(&line).await.map_err(Failed::Io)?;
    let line = lines.next().await.map_err(Failed::Io)?.ok_or(Failed::Eof)?;
    let response: Response<'_, Hello> = serde_json::from_str(&line).map_err(Failed::Json)?;
    response
        .payload
        .into_result()
        .map_err(|error| Failed::Error(hello_error(error)))
}

fn hello_error(error: RpcError) -> Error {
    if let Some(data) = &error.data
        && let Ok(reason) = serde_json::from_value::<HelloError>(data.clone())
    {
        return match reason {
            HelloError::Protocol { server } => Error::Protocol { server },
            HelloError::UnknownEnvironment { expected, actual } => {
                Error::Environment { expected, actual }
            }
        };
    }
    rpc_error(HELLO, error)
}

fn rpc_error(method: &'static str, error: RpcError) -> Error {
    Error::Rpc {
        method,
        code: error.code,
        message: error.message,
        git_failure: error
            .data
            .and_then(|data| serde_json::from_value(data).ok()),
    }
}

type PendingReply = oneshot::Sender<Result<Box<RawValue>, RpcError>>;

struct Actor {
    calls: mpsc::Receiver<Call>,
    close: mpsc::UnboundedReceiver<Arc<str>>,
    status: watch::Sender<Option<Arc<str>>>,
    notifications: mpsc::Sender<NotificationEvent>,
    lagged: Arc<AtomicBool>,
    harnesses: Arc<AtomicBool>,
    deliver: bool,
    pending: HashMap<u64, PendingReply>,
}

impl Actor {
    async fn run(mut self, mut lines: Lines<Box<dyn Io>>) {
        let reason = self.serve(&mut lines).await;
        self.status.send_replace(Some(Arc::clone(&reason)));
        self.pending.clear();
        drop((self.calls, self.close, self.notifications));
    }

    async fn serve(&mut self, lines: &mut Lines<Box<dyn Io>>) -> Arc<str> {
        loop {
            tokio::select! {
                biased;
                reason = self.close.recv() => {
                    return reason.unwrap_or_else(|| "the client closed the connection".into());
                }
                call = self.calls.recv() => {
                    let Some(call) = call else {
                        return "the client was dropped".into();
                    };
                    self.pending.insert(call.id, call.reply);
                    if let Err(error) = lines.write(&call.line).await {
                        return format!("writing to the server: {error}").into();
                    }
                }
                line = lines.next() => match line {
                    Ok(Some(line)) => self.receive(&line),
                    Ok(None) => return "the server closed the connection".into(),
                    Err(error) => return format!("reading from the server: {error}").into(),
                }
            }
        }
    }

    fn receive(&mut self, line: &str) {
        if let Ok(response) = serde_json::from_str::<Response<'_, Box<RawValue>>>(line) {
            let Id::Number(id) = response.id else {
                return;
            };
            if let Some(reply) = self.pending.remove(&id) {
                // The caller may have stopped waiting; the response is then
                // unused.
                let _delivered = reply.send(response.payload.into_result());
            }
            return;
        }
        match serde_json::from_str::<Notification>(line) {
            Ok(note) => push_note(
                &self.notifications,
                &self.lagged,
                &self.harnesses,
                self.deliver,
                note,
            ),
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "server sent an unreadable line"
            ),
        }
    }
}
