//! Newline-delimited JSON-RPC connections.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, ReadHalf, WriteHalf},
    net::UnixStream,
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use viz_protocol::{
    HELLO, Hello, HelloError, HelloRequest, ListEnvironments, Method, Notification,
    PROTOCOL_VERSION, PeerHello,
    rpc::{Id, Response, RpcError},
};

use crate::{
    Endpoint, Error, Result,
    line::Lines,
    ssh::{SshProcess, SshStream},
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFICATION_CAPACITY: usize = 1024;
const WRITE_QUEUE: usize = 8;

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

impl PeerIdentity<'_> {
    /// Builds the peer handshake, optionally naming the expected environment.
    #[must_use]
    pub fn hello(self, environment: Option<&str>) -> HelloRequest {
        HelloRequest {
            protocol: PROTOCOL_VERSION,
            environment: environment.map(str::to_owned),
            peer: Some(PeerHello {
                source: self.source.to_owned(),
                delegation: self.delegation,
            }),
        }
    }
}

/// A connected client. Cheap to clone; calls may run concurrently.
#[derive(Debug, Clone)]
pub struct Client {
    transport: Transport,
    /// Unproxied gateway used for `environments.list` on a remote selection.
    ///
    /// The catalog must come from the gateway because a peer only knows its
    /// own environment and cannot describe the rest of the network.
    catalog: Option<Arc<Self>>,
}

/// A fresh connection: the client, its notifications, and the handshake.
#[derive(Debug)]
pub struct Connection {
    /// Handle for calls.
    pub client: Client,
    /// Notifications pushed by the server. Ends when the connection closes.
    pub notifications: Notifications,
    /// The serving environment, from the handshake.
    pub hello: Hello,
    /// Whether the server shares this machine, so workspace paths in its
    /// replies name local files. False when either side lacks a machine
    /// identifier, since locality cannot then be established.
    pub same_host: bool,
}

/// Queued subscription updates for one connection.
#[derive(Debug)]
pub struct Notifications {
    receiver: mpsc::Receiver<Notification>,
}

impl Notifications {
    /// Reads the next notification.
    ///
    /// Returns `None` when the connection closes. A full queue closes the
    /// connection rather than dropping updates: subscriptions then restart
    /// from a fresh baseline on the next connection.
    pub async fn recv(&mut self) -> Option<Notification> {
        self.receiver.recv().await
    }
}

/// One call waiting for admission to the writer queue.
#[derive(Debug)]
struct Call {
    /// Correlates the reply with `pending`.
    id: u64,
    /// Attributes encode and decode failures to the method called.
    method: &'static str,
    /// Encoded JSON-RPC request, written unchanged.
    line: String,
    /// Receives the raw result once the reply id matches.
    reply: oneshot::Sender<Result<Box<RawValue>>>,
}

/// Cancels a call if its caller drops before the reply arrives.
///
/// The id stays unset until the call is admitted to the writer queue, so a
/// caller that is dropped while waiting for admission cannot cancel a call
/// that was never made. It is cleared again once the reply arrives, so a
/// completed call leaves nothing behind.
#[derive(Debug)]
struct Cancel {
    control: mpsc::UnboundedSender<Control>,
    id: Option<u64>,
}

impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let _sent = self.control.send(Control::Cancel(id));
        }
    }
}

/// Out-of-band instructions for the connection actor.
#[derive(Debug)]
enum Control {
    /// Stop serving and publish this close reason.
    Close(Arc<str>),
    /// Drop the pending call with this id; a call that has not reached the
    /// actor yet is skipped when it is dequeued.
    Cancel(u64),
}

/// The sending half of one connection, shared by every cloned [`Client`].
#[derive(Debug, Clone)]
struct Transport {
    /// Bounded admission queue for calls.
    calls: mpsc::Sender<Call>,
    /// Close and cancellation never block behind calls.
    control: mpsc::UnboundedSender<Control>,
    /// The close reason, once the actor exits.
    status: watch::Sender<Option<Arc<str>>>,
    /// Call ids are unique for the connection and never reused.
    next_id: Arc<AtomicU64>,
}

impl Transport {
    fn close_error(&self) -> Error {
        Error::Closed(
            self.status
                .borrow()
                .clone()
                .unwrap_or_else(|| "the connection task exited".into()),
        )
    }

    fn close(&self, reason: impl Into<Arc<str>>) {
        let _sent = self.control.send(Control::Close(reason.into()));
    }

    async fn closed(&self) {
        let mut status = self.status.subscribe();
        let _waited = status.wait_for(Option::is_some).await;
    }

    async fn call(&self, method: &'static str, line: String, id: u64) -> Result<Box<RawValue>> {
        let (reply, result) = oneshot::channel();
        let mut cancel = Cancel {
            control: self.control.clone(),
            id: None,
        };
        self.calls
            .send(Call {
                id,
                method,
                line,
                reply,
            })
            .await
            .map_err(|_error| self.close_error())?;
        cancel.id = Some(id);
        let result = result.await;
        cancel.id = None;
        result.map_err(|_error| self.close_error())?
    }
}

/// Why the handshake did not complete.
enum Failed {
    Io(std::io::Error),
    Eof,
    Timeout,
    Encode(serde_json::Error),
    Malformed(serde_json::Error),
    Error(Error),
}

/// The SSH process used to diagnose a failed handshake.
struct SshDial {
    destination: String,
    process: SshProcess,
}

/// A byte stream opened to an endpoint, before or during the handshake.
struct Opened {
    /// Buffered lines; bytes after the handshake stay buffered here.
    lines: Lines<Box<dyn Io>>,
    /// Present for SSH endpoints, to explain handshake failures.
    ssh: Option<SshDial>,
}

impl Opened {
    async fn failure(self, failed: Failed) -> Error {
        match failed {
            Failed::Error(error) => error,
            Failed::Io(error) => {
                self.io_failure(&format!("reading the handshake: {error}"))
                    .await
            }
            Failed::Eof => {
                self.io_failure("the server closed the connection during the handshake")
                    .await
            }
            Failed::Timeout => {
                self.io_failure("the server did not answer the handshake")
                    .await
            }
            Failed::Encode(source) => Error::Decode {
                method: HELLO,
                source,
            },
            Failed::Malformed(source) => match self.ssh {
                Some(SshDial {
                    destination,
                    process,
                }) => {
                    let error = process
                        .failure(&destination, &format!("invalid handshake: {source}"))
                        .await;
                    match error {
                        // A complete line that is not a handshake reply is a
                        // remote configuration or command error: retrying the
                        // same SSH destination cannot repair it.
                        Error::Ssh { message, .. } => Error::Ssh {
                            message,
                            permanent: true,
                        },
                        error @ (Error::Connect { .. }
                        | Error::Rpc { .. }
                        | Error::Encode { .. }
                        | Error::Decode { .. }
                        | Error::WriteContent(_)
                        | Error::Closed(_)
                        | Error::Environment { .. }
                        | Error::Protocol { .. }) => error,
                    }
                }
                None => Error::Decode {
                    method: HELLO,
                    source,
                },
            },
        }
    }

    async fn io_failure(self, detail: &str) -> Error {
        match self.ssh {
            Some(SshDial {
                destination,
                process,
            }) => process.failure(&destination, detail).await,
            None => Error::Closed(detail.to_owned().into()),
        }
    }
}

/// Dials `endpoint`, sends `hello`, validates the reply, and returns the
/// buffered stream so bytes read past the handshake are not lost.
///
/// # Errors
///
/// Returns a typed transport, protocol, environment, or SSH handshake error.
pub async fn dial_peer(
    endpoint: &Endpoint,
    hello: &HelloRequest,
) -> Result<(BufReader<Box<dyn Io>>, Hello)> {
    let (opened, hello) = handshake_open(endpoint, hello).await?;
    Ok((opened.lines.into_inner(), hello))
}

/// Opens `endpoint` and completes the handshake within one deadline.
///
/// The returned [`Opened`] is the same buffered stream the handshake used, so
/// a server that sent the reply and the first notification together does not
/// lose the notification.
async fn handshake_open(endpoint: &Endpoint, hello: &HelloRequest) -> Result<(Opened, Hello)> {
    let mut opened = open(endpoint).await?;
    let hello = match timeout(HELLO_TIMEOUT, handshake(&mut opened.lines, hello)).await {
        Ok(Ok(hello)) => hello,
        Ok(Err(failed)) => return Err(opened.failure(failed).await),
        Err(_) => return Err(opened.failure(Failed::Timeout).await),
    };
    Ok((opened, hello))
}

async fn open(endpoint: &Endpoint) -> Result<Opened> {
    let name = endpoint.to_string();
    let (io, ssh): (Box<dyn Io>, _) = match endpoint {
        Endpoint::Unix { path } => {
            let stream = UnixStream::connect(path)
                .await
                .map_err(|source| Error::Connect {
                    endpoint: name,
                    source: Box::new(source),
                })?;
            (Box::new(stream), None)
        }
        Endpoint::Ssh {
            destination,
            command,
        } => {
            let (stream, process) = SshStream::spawn(destination, command.as_deref())?;
            (
                Box::new(stream),
                Some(SshDial {
                    destination: destination.clone(),
                    process,
                }),
            )
        }
    };
    Ok(Opened {
        lines: Lines::new(io),
        ssh,
    })
}

impl Client {
    /// Connects and reports the serving environment.
    ///
    /// A named environment goes through its gateway; a remote selection also
    /// opens an unproxied gateway connection for [`ListEnvironments`].
    ///
    /// # Errors
    ///
    /// Returns a transport, handshake, or protocol error.
    pub async fn connect(endpoint: &Endpoint, environment: Option<&str>) -> Result<Connection> {
        let hello = HelloRequest {
            protocol: PROTOCOL_VERSION,
            environment: environment.map(str::to_owned),
            peer: None,
        };
        let mut connection = Self::connect_once(endpoint, &hello, true).await?;
        if environment.is_some() {
            let gateway = Self::connect_once(
                endpoint,
                &HelloRequest {
                    protocol: PROTOCOL_VERSION,
                    environment: None,
                    peer: None,
                },
                false,
            )
            .await?;
            connection.client.catalog = Some(Arc::new(gateway.client));
        }
        Ok(connection)
    }

    /// Opens the peer scope, naming the environment the endpoint must serve.
    ///
    /// # Errors
    ///
    /// As [`Self::connect`].
    pub async fn connect_peer(
        endpoint: &Endpoint,
        destination: &str,
        peer: PeerIdentity<'_>,
    ) -> Result<Self> {
        let hello = peer.hello(Some(destination));
        Self::connect_once(endpoint, &hello, false)
            .await
            .map(|connection| connection.client)
    }

    /// Opens one connection and starts its reader and writer tasks.
    ///
    /// `deliver` is false for peer and catalog connections, which must not
    /// consume subscription notifications.
    async fn connect_once(
        endpoint: &Endpoint,
        hello: &HelloRequest,
        deliver: bool,
    ) -> Result<Connection> {
        let (opened, hello) = handshake_open(endpoint, hello).await?;
        // The first lookup reads the machine id; later calls use the cache.
        let local = tokio::task::spawn_blocking(viz_config::local_host_fingerprint)
            .await
            .ok()
            .flatten();
        let same_host = local.as_deref() == Some(hello.host.as_str());

        let (calls, call_rx) = mpsc::channel(WRITE_QUEUE);
        let (control, control_rx) = mpsc::unbounded_channel();
        let (status, _) = watch::channel(None);
        let (notes, notifications) = mpsc::channel(NOTIFICATION_CAPACITY);
        let transport = Transport {
            calls,
            control: control.clone(),
            status,
            next_id: Arc::new(AtomicU64::new(1)),
        };
        // Split the buffered reader so already-read frames stay on the read
        // half while the writer drains its own queue independently.
        let (read, write) = tokio::io::split(opened.lines.into_inner());
        let (outgoing, lines) = mpsc::channel(WRITE_QUEUE);
        let writer = tokio::spawn(write_lines(write, lines, control));
        let actor = Actor {
            reader: Lines::new(read),
            calls: call_rx,
            control: control_rx,
            writer: outgoing,
            permit: None,
            status: transport.status.clone(),
            notifications: notes,
            deliver,
            pending: HashMap::new(),
        };
        tokio::spawn(actor.run(writer));
        tracing::debug!(%endpoint, environment = %hello.environment, "connected to viz server");
        Ok(Connection {
            client: Self {
                transport,
                catalog: None,
            },
            notifications: Notifications {
                receiver: notifications,
            },
            hello,
            same_host,
        })
    }

    /// Whether this connection has disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.status.borrow().is_some()
    }

    /// The reason published when this connection closed.
    #[must_use]
    pub fn close_reason(&self) -> Option<Arc<str>> {
        self.transport.status.borrow().clone()
    }

    /// Completes once this connection closes.
    pub async fn closed(&self) {
        self.transport.closed().await;
    }

    /// Closes the connection and any catalog connection it owns, failing
    /// calls still pending on either.
    pub fn close(&self) {
        if let Some(catalog) = &self.catalog {
            catalog.close();
        }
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

    /// Calls a mutation and returns its value and revision.
    ///
    /// # Errors
    ///
    /// As [`Self::request`].
    pub async fn request_revisioned<M, T>(&self, params: &M) -> Result<viz_protocol::Revisioned<T>>
    where
        M: Method<WireResponse = viz_protocol::Revisioned<T>>,
    {
        self.request_wire(params).await
    }

    async fn request_wire<M: Method>(&self, params: &M) -> Result<M::WireResponse> {
        // A remote selection answers the environment catalog from the
        // unproxied gateway, never from the selected peer.
        let transport = match &self.catalog {
            Some(catalog) if M::NAME == ListEnvironments::NAME => &catalog.transport,
            _ => &self.transport,
        };
        let method = M::NAME;
        let id = transport.next_id.fetch_add(1, Ordering::Relaxed);
        let line = serde_json::to_string(&viz_protocol::rpc::Request::new(
            Id::Number(id),
            method,
            params,
        ))
        .map_err(|source| Error::Encode { method, source })?;
        let value = transport.call(method, line, id).await?;
        serde_json::from_str(value.get()).map_err(|source| Error::Decode { method, source })
    }
}

/// Sends hello as request id 0 and validates the reply before returning it.
///
/// The environment check compares the reply with the environment named in the
/// request, so a proxy cannot silently serve another peer's state.
async fn handshake(
    lines: &mut Lines<Box<dyn Io>>,
    request: &HelloRequest,
) -> std::result::Result<Hello, Failed> {
    let line = serde_json::to_string(&viz_protocol::rpc::Request::new(
        Id::Number(0),
        HELLO,
        request,
    ))
    .map_err(Failed::Encode)?;
    lines.write(&line).await.map_err(Failed::Io)?;
    let line = lines.next().await.map_err(Failed::Io)?.ok_or(Failed::Eof)?;
    let ReplyHeader { id } =
        serde_json::from_str::<ReplyHeader>(&line).map_err(Failed::Malformed)?;
    if id.and_then(|id| id.as_u64()) != Some(0) {
        return Err(Failed::Error(Error::Closed(
            "the server answered another handshake id".into(),
        )));
    }
    let response: Response<'_, Hello> = serde_json::from_str(&line).map_err(Failed::Malformed)?;
    let hello = response
        .payload
        .into_result()
        .map_err(|error| Failed::Error(rpc_error(HELLO, error)))?;
    if hello.protocol != PROTOCOL_VERSION {
        return Err(Failed::Error(Error::Protocol {
            server: hello.protocol,
        }));
    }
    if let Some(expected) = request.environment.as_deref()
        && expected != hello.environment
    {
        return Err(Failed::Error(Error::Environment {
            expected: expected.to_owned(),
            actual: hello.environment,
        }));
    }
    Ok(hello)
}

/// Turns a JSON-RPC error into a typed transport error.
///
/// Hello carries structured rejection details; mapping them here keeps a
/// permanent SSH or protocol failure retryable-aware at the caller.
fn rpc_error(method: &'static str, error: RpcError) -> Error {
    if method == HELLO
        && let Some(data) = &error.data
        && let Ok(reason) = serde_json::from_value::<HelloError>(data.clone())
    {
        return match reason {
            HelloError::Protocol { server } => Error::Protocol { server },
            HelloError::UnknownEnvironment { expected, actual } => {
                Error::Environment { expected, actual }
            }
            HelloError::Ssh { message } => Error::Ssh {
                message,
                permanent: true,
            },
        };
    }
    Error::Rpc {
        method,
        code: error.code,
        message: error.message,
        git_failure: error
            .data
            .and_then(|data| serde_json::from_value(data).ok()),
    }
}

/// The id of a reply, read before its body so a mismatched reply never reaches
/// a caller's decoder.
#[derive(Deserialize)]
struct ReplyHeader {
    id: Option<serde_json::Value>,
}

type Reader = Lines<ReadHalf<BufReader<Box<dyn Io>>>>;

/// Owns the read side, pending calls, and notification queue for a connection.
struct Actor {
    reader: Reader,
    /// Calls admitted by cloned clients.
    calls: mpsc::Receiver<Call>,
    /// Close and cancellation instructions.
    control: mpsc::UnboundedReceiver<Control>,
    /// Sends encoded lines to the independent writer task.
    writer: mpsc::Sender<String>,
    /// Capacity reserved for the next call, held while no call is ready.
    permit: Option<mpsc::OwnedPermit<String>>,
    /// Publishes the close reason to all clones.
    status: watch::Sender<Option<Arc<str>>>,
    /// Bounded notification queue; overflow closes the connection.
    notifications: mpsc::Sender<Notification>,
    /// False for peer and catalog connections.
    deliver: bool,
    /// Calls written and awaiting a reply, keyed by id.
    pending: HashMap<u64, Pending>,
}

/// A call already written, kept until its reply can be decoded.
struct Pending {
    method: &'static str,
    reply: oneshot::Sender<Result<Box<RawValue>>>,
}

impl Actor {
    /// Serves until the connection closes, then fails pending callers, closes
    /// the notification queue, and stops the writer task.
    async fn run(mut self, writer: tokio::task::JoinHandle<()>) {
        let reason = self.serve().await;
        self.status.send_replace(Some(Arc::clone(&reason)));
        for (_, pending) in self.pending.drain() {
            let _sent = pending.reply.send(Err(Error::Closed(Arc::clone(&reason))));
        }
        drop((self.calls, self.control, self.notifications));
        writer.abort();
    }

    /// Runs the read loop while admitting calls only when the writer has room.
    ///
    /// Reserving capacity before dequeuing another call means a burst of
    /// ordinary calls waits in the admission queue instead of overflowing the
    /// writer and closing a healthy connection. Reserving does not stop this
    /// loop from polling replies and control, so a stalled write is observed
    /// rather than parked.
    async fn serve(&mut self) -> Arc<str> {
        loop {
            tokio::select! {
                control = self.control.recv() => match control {
                    Some(Control::Close(reason)) => return reason,
                    Some(Control::Cancel(id)) => {
                        // A call already written keeps its pending entry until
                        // its reply; cancelling it now only suppresses that
                        // reply. A call still queued is skipped when dequeued.
                        drop(self.pending.remove(&id));
                    }
                    None => return "the client was dropped".into(),
                },
                permit = self.writer.clone().reserve_owned(), if self.permit.is_none() => {
                    match permit {
                        Ok(permit) => self.permit = Some(permit),
                        Err(_) => return "the connection writer stopped".into(),
                    }
                },
                call = self.calls.recv(), if self.permit.is_some() => {
                    let Some(call) = call else {
                        return "the client was dropped".into();
                    };
                    if call.reply.is_closed() {
                        continue;
                    }
                    self.pending.insert(call.id, Pending { method: call.method, reply: call.reply });
                    let permit = self.permit.take().expect("a writer permit is reserved");
                    permit.send(call.line);
                },
                line = self.reader.next() => match line {
                    Ok(Some(line)) => {
                        if let Some(reason) = self.receive(&line) {
                            return reason;
                        }
                    }
                    Ok(None) => return "the server closed the connection".into(),
                    Err(error) => return format!("reading from the server: {error}").into(),
                }
            }
        }
    }

    /// Routes one line from the server by its id, before decoding its body.
    ///
    /// Decoding only after the id matches the pending method keeps a malformed
    /// reply from hanging its caller. A line that cannot even be read as a
    /// reply header closes the connection, so every pending caller fails.
    /// Unknown ids are ignored: they belong to calls cancelled after they were
    /// written.
    fn receive(&mut self, line: &str) -> Option<Arc<str>> {
        let ReplyHeader { id } = match serde_json::from_str::<ReplyHeader>(line) {
            Ok(header) => header,
            Err(error) => {
                return Some(format!("the server sent an unreadable reply: {error}").into());
            }
        };
        let Some(id) = id else {
            return self.notification(line);
        };
        let Some(id) = id.as_u64() else {
            return Some("the server sent a response with a non-numeric id".into());
        };
        let pending = self.pending.remove(&id)?;
        let reply = match serde_json::from_str::<Response<'_, Box<RawValue>>>(line) {
            Ok(response) => response
                .payload
                .into_result()
                .map_err(|error| rpc_error(pending.method, error)),
            Err(source) => Err(Error::Decode {
                method: pending.method,
                source,
            }),
        };
        let _sent = pending.reply.send(reply);
        None
    }

    /// Delivers one notification, or returns a close reason on overflow.
    fn notification(&self, line: &str) -> Option<Arc<str>> {
        if !self.deliver {
            return None;
        }
        match serde_json::from_str::<Notification>(line) {
            Ok(note) => match self.notifications.try_send(note) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => None,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    Some("the notification queue overflowed".into())
                }
            },
            Err(error) => Some(format!("the server sent an invalid notification: {error}").into()),
        }
    }
}

/// Writes admitted lines until the queue closes or a write fails.
///
/// There is deliberately no write timeout: a blocked peer write must not
/// close a healthy connection, while the reader stays free to notice EOF.
async fn write_lines(
    mut write: WriteHalf<BufReader<Box<dyn Io>>>,
    mut lines: mpsc::Receiver<String>,
    control: mpsc::UnboundedSender<Control>,
) {
    while let Some(line) = lines.recv().await {
        if let Err(error) = write_line(&mut write, &line).await {
            let _sent = control.send(Control::Close(
                format!("writing to the server: {error}").into(),
            ));
            return;
        }
    }
}

async fn write_line(
    write: &mut WriteHalf<BufReader<Box<dyn Io>>>,
    line: &str,
) -> std::io::Result<()> {
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await
}
