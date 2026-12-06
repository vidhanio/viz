//! Shared WebSocket dialing, the upgrade handshake, and request correlation.

use std::{collections::HashMap, future::poll_fn, sync::Arc, task::ready, time::Duration};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, value::RawValue};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    sync::{Semaphore, SemaphorePermit, mpsc, oneshot, watch},
    time::{Instant, MissedTickBehavior, interval_at, sleep_until},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error as WsError, Message,
        client::IntoClientRequest,
        handshake::client::Response as UpgradeResponse,
        http::{HeaderMap, HeaderValue},
        protocol::WebSocketConfig,
    },
};
use viz_protocol::{
    ContentRequest, Hello, HostId, Method, PROTOCOL_VERSION, RPC_PATH, encode_content_frame,
    rpc::{ErrorCode, Id, Request, RpcError},
    upgrade,
};

use crate::{
    Endpoint, Error, Result,
    client::{NotificationQueue, Notifications, Reply, dispatch},
    ssh::SshStream,
};

/// Time between WebSocket keepalive pings.
pub const SOCKET_PING_INTERVAL: Duration = Duration::from_secs(20);
/// Maximum time without an inbound WebSocket frame.
pub const SOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(40);
/// Maximum duration of a WebSocket send or flush.
pub const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Async byte stream underlying an upgraded viz WebSocket.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Raw WebSocket used by the server gateway.
pub type Socket = WebSocketStream<Box<dyn Io>>;

/// Identity and mode for a server-to-server WebSocket.
#[derive(Debug, Clone, Copy)]
pub struct PeerIdentity<'a> {
    /// Environment initiating the connection.
    pub source: &'a str,
    /// Selects the peer RPC scope instead of the operator gateway.
    pub delegation: bool,
}

/// Upgrades a viz connection to `environment` (the server's own when
/// `None`), optionally as a peer, and returns the serving environment's
/// [`Hello`] from the upgrade response. The upgrade is the whole handshake.
///
/// # Errors
///
/// Returns an error if the remote does not accept the WebSocket upgrade,
/// speaks another protocol, or is another environment.
pub async fn dial(
    endpoint: &Endpoint,
    environment: Option<&str>,
    peer: Option<PeerIdentity<'_>>,
) -> Result<(Socket, Hello)> {
    let connect_error = |source: Box<dyn std::error::Error + Send + Sync>| Error::Connect {
        endpoint: endpoint.to_string(),
        source,
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(viz_protocol::limits::MAX_WS_FRAME))
        .max_frame_size(Some(viz_protocol::limits::MAX_WS_FRAME));
    let mut ssh = None;
    let mut request = format!("ws://localhost{RPC_PATH}")
        .into_client_request()
        .map_err(|error| connect_error(error.into()))?;
    let headers = request.headers_mut();
    headers.insert(upgrade::PROTOCOL, HeaderValue::from(PROTOCOL_VERSION));
    if let Some(environment) = environment {
        headers.insert(
            upgrade::ENVIRONMENT,
            HeaderValue::from_str(environment).map_err(|error| connect_error(error.into()))?,
        );
    }
    if let Some(PeerIdentity { source, delegation }) = peer {
        if delegation {
            headers.insert(upgrade::PEER_RPC, HeaderValue::from_static("1"));
        }
        headers.insert(
            upgrade::PEER,
            HeaderValue::from_str(source).map_err(|error| connect_error(error.into()))?,
        );
    }
    let stream: Box<dyn Io> = match endpoint {
        Endpoint::Unix { path } => {
            let stream = UnixStream::connect(path)
                .await
                .map_err(|error| connect_error(error.into()))?;
            Box::new(stream)
        }
        Endpoint::Ssh {
            destination,
            command,
        } => {
            let (stream, process) = SshStream::spawn(destination, command.as_deref())?;
            ssh = Some((destination, process));
            Box::new(stream)
        }
    };
    let upgrading = tokio_tungstenite::client_async_with_config(request, stream, Some(config));
    let result = tokio::time::timeout(Duration::from_secs(15), upgrading).await;
    match (result, ssh) {
        (Ok(Ok((socket, response))), _) => {
            let hello = hello(response.headers(), environment)?;
            Ok((socket, hello))
        }
        // The server answered: its reason holds whatever the transport.
        (Ok(Err(WsError::Http(response))), _) => Err(rejected(&response, environment)),
        (Ok(Err(error)), Some((destination, process))) => {
            Err(process.upgrade_error(destination, error).await)
        }
        (Ok(Err(error)), None) => Err(connect_error(error.into())),
        (Err(_), Some((destination, _))) => Err(Error::Ssh {
            message: format!("{destination}: WebSocket upgrade timed out"),
            permanent: false,
        }),
        (Err(error), None) => Err(connect_error(error.into())),
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The serving environment from a `101` response, checked against what was
/// asked for.
fn hello(headers: &HeaderMap, expected: Option<&str>) -> Result<Hello> {
    let protocol = header(headers, upgrade::PROTOCOL)
        .and_then(|value| value.parse().ok())
        .ok_or(Error::Upgrade(upgrade::PROTOCOL))?;
    if protocol != PROTOCOL_VERSION {
        return Err(Error::Protocol { server: protocol });
    }
    let environment = header(headers, upgrade::ENVIRONMENT)
        .ok_or(Error::Upgrade(upgrade::ENVIRONMENT))?
        .to_owned();
    if let Some(expected) = expected
        && expected != environment
    {
        return Err(Error::Environment {
            expected: expected.to_owned(),
            actual: environment,
        });
    }
    Ok(Hello {
        protocol,
        version: header(headers, upgrade::VERSION)
            .ok_or(Error::Upgrade(upgrade::VERSION))?
            .to_owned(),
        environment,
        host: header(headers, upgrade::HOST)
            .and_then(|value| HostId::try_from(value.to_owned()).ok())
            .ok_or(Error::Upgrade(upgrade::HOST))?,
    })
}

/// Why the server refused the upgrade.
fn rejected(response: &UpgradeResponse, expected: Option<&str>) -> Error {
    let headers = response.headers();
    if let Some(server) = header(headers, upgrade::PROTOCOL).and_then(|value| value.parse().ok())
        && server != PROTOCOL_VERSION
    {
        return Error::Protocol { server };
    }
    if let (Some(expected), Some(actual)) = (expected, header(headers, upgrade::ENVIRONMENT))
        && expected != actual
    {
        return Error::Environment {
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        };
    }
    let status = response.status();
    let message = response
        .body()
        .as_deref()
        .map(String::from_utf8_lossy)
        .map(|body| body.trim().to_owned())
        .filter(|body| !body.is_empty())
        .unwrap_or_else(|| status.to_string());
    Error::Rejected {
        status: status.as_u16(),
        message,
    }
}

pub fn rpc_error(method: &'static str, error: RpcError) -> Error {
    Error::Rpc {
        method,
        code: error.code,
        message: error.message,
        git_failure: error
            .data
            .and_then(|data| serde_json::from_value(data).ok()),
    }
}

pub type RpcReply = serde_json::Result<Result<Value, RpcError>>;

type ReplySender = oneshot::Sender<Result<Reply>>;

struct Call {
    assigned: oneshot::Sender<u64>,
    reply: ReplySender,
}

struct PendingCall<'a> {
    assigned: oneshot::Receiver<u64>,
    control: &'a mpsc::UnboundedSender<Control>,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        // Closing first rules out assignment racing with cancellation.
        self.assigned.close();
        if let Ok(id) = self.assigned.try_recv() {
            let _ = self.control.send(Control::Abandon(id));
        }
    }
}

enum RequestFrame {
    Rpc {
        method: &'static str,
        params: Box<RawValue>,
    },
    Content {
        method: &'static str,
        header: Box<dyn FnOnce(u64) -> ContentRequest + Send>,
        payload: Bytes,
    },
}

impl RequestFrame {
    fn encode(self, id: u64) -> Result<Message> {
        match self {
            Self::Rpc { method, params } => {
                serde_json::to_string(&Request::new(Id::Number(id), method, &params))
                    .map(Message::text)
                    .map_err(|source| Error::Encode { method, source })
            }
            Self::Content {
                method,
                header,
                payload,
            } => encode_content_frame(&header(id), &payload)
                .map(|frame| Message::Binary(Bytes::from(frame)))
                .map_err(|error| Error::Rpc {
                    method,
                    code: ErrorCode::INVALID_PARAMS,
                    message: crate::report(&error),
                    git_failure: None,
                }),
        }
    }
}

enum Control {
    Close(Arc<str>),
    Abandon(u64),
    StartUpload(oneshot::Sender<u64>),
}

enum Bulk {
    Call(RequestFrame, Call),
    AbortUpload(u64),
}

/// Sends commands to the one task owning this WebSocket.
#[derive(Debug, Clone)]
pub struct Transport(Arc<Handle>);

#[derive(Debug)]
struct Handle {
    rpc: mpsc::Sender<(RequestFrame, Call)>,
    bulk: mpsc::UnboundedSender<Bulk>,
    bulk_slots: Arc<Semaphore>,
    control: mpsc::UnboundedSender<Control>,
    status: watch::Receiver<Option<Arc<str>>>,
    reads: Semaphore,
}

impl Transport {
    pub async fn connect(
        endpoint: &Endpoint,
        environment: Option<&str>,
        peer: Option<PeerIdentity<'_>>,
    ) -> Result<(Self, Notifications, Hello)> {
        let (socket, hello) = dial(endpoint, environment, peer).await?;
        let (rpc, requests) = mpsc::channel(256);
        let (bulk, chunks) = mpsc::unbounded_channel();
        let (control, commands) = mpsc::unbounded_channel();
        let (status, closed) = watch::channel(None);
        let bulk_slots = Arc::new(Semaphore::new(16));
        let (notifications, notes) = NotificationQueue::new(peer.is_none());
        tokio::spawn(
            Actor {
                requests,
                chunks,
                commands,
                status,
                bulk_slots: Arc::clone(&bulk_slots),
                notes,
                pending: HashMap::new(),
                next_id: 1,
                next_upload: 1,
            }
            .run(socket),
        );
        Ok((
            Self(Arc::new(Handle {
                rpc,
                bulk,
                bulk_slots,
                control,
                status: closed,
                reads: Semaphore::new(6),
            })),
            notifications,
            hello,
        ))
    }

    pub fn is_closed(&self) -> bool {
        self.0.status.borrow().is_some() || self.0.status.has_changed().is_err()
    }

    pub async fn closed(&self) -> Error {
        let mut status = self.0.status.clone();
        let _ = status.wait_for(Option::is_some).await;
        self.close_error()
    }

    pub fn close_reason(&self) -> Option<Arc<str>> {
        self.0.status.borrow().clone()
    }

    fn close_error(&self) -> Error {
        Error::Closed(
            self.close_reason()
                .unwrap_or_else(|| "the connection task exited".into()),
        )
    }

    pub fn close(&self, reason: impl Into<Arc<str>>) {
        let _ = self.0.control.send(Control::Close(reason.into()));
    }

    pub async fn start_upload(&self) -> Result<u64> {
        let (reply, result) = oneshot::channel();
        self.0
            .control
            .send(Control::StartUpload(reply))
            .map_err(|_| self.close_error())?;
        result.await.map_err(|_| self.close_error())
    }

    pub async fn read_permit(&self) -> SemaphorePermit<'_> {
        self.0
            .reads
            .acquire()
            .await
            .expect("read semaphore stays open")
    }

    /// Uses the bulk FIFO so an abort follows all previously admitted chunks.
    /// Calls take permits to bound the queued bytes.
    pub fn abort_upload(&self, upload: u64) {
        let _ = self.0.bulk.send(Bulk::AbortUpload(upload));
    }

    pub async fn request<M: Method>(&self, params: &M) -> Result<Reply> {
        let params = serde_json::value::to_raw_value(params).map_err(|source| Error::Encode {
            method: M::NAME,
            source,
        })?;
        self.call(RequestFrame::Rpc {
            method: M::NAME,
            params,
        })
        .await
    }

    pub async fn content(
        &self,
        method: &'static str,
        header: impl FnOnce(u64) -> ContentRequest + Send + 'static,
        payload: Bytes,
    ) -> Result<Reply> {
        self.call(RequestFrame::Content {
            method,
            header: Box::new(header),
            payload,
        })
        .await
    }

    async fn call(&self, frame: RequestFrame) -> Result<Reply> {
        let (assigned, id) = oneshot::channel();
        let (reply, result) = oneshot::channel();
        let call = Call { assigned, reply };
        let mut pending = PendingCall {
            assigned: id,
            control: &self.0.control,
        };
        match frame {
            RequestFrame::Rpc { .. } => {
                self.0
                    .rpc
                    .send((frame, call))
                    .await
                    .map_err(|_| self.close_error())?;
            }
            RequestFrame::Content { .. } => {
                let slot = tokio::select! {
                    slot = self.0.bulk_slots.acquire() => slot.expect("bulk semaphore stays open"),
                    () = self.0.bulk.closed() => return Err(self.close_error()),
                };
                self.0
                    .bulk
                    .send(Bulk::Call(frame, call))
                    .map_err(|_| self.close_error())?;
                // The actor returns the slot once it takes the queued call.
                slot.forget();
            }
        }
        let result = result.await;
        // Consume the assignment so a completed call sends no abandonment.
        let _ = pending.assigned.try_recv();
        result.map_err(|_| self.close_error())?
    }
}

struct Actor {
    requests: mpsc::Receiver<(RequestFrame, Call)>,
    chunks: mpsc::UnboundedReceiver<Bulk>,
    commands: mpsc::UnboundedReceiver<Control>,
    status: watch::Sender<Option<Arc<str>>>,
    bulk_slots: Arc<Semaphore>,
    notes: NotificationQueue,
    pending: HashMap<u64, ReplySender>,
    next_id: u64,
    next_upload: u64,
}

impl Actor {
    async fn run(mut self, socket: Socket) {
        let reason = self.serve(socket).await;
        self.status.send_replace(Some(Arc::clone(&reason)));
        for (_, reply) in self.pending.drain() {
            let _ = reply.send(Err(Error::Closed(Arc::clone(&reason))));
        }
        drop((self.commands, self.requests, self.chunks));
        self.notes.drain().await;
    }

    async fn serve(&mut self, socket: Socket) -> Arc<str> {
        let (mut sink, mut stream) = socket.split();
        let mut keepalive =
            interval_at(Instant::now() + SOCKET_PING_INTERVAL, SOCKET_PING_INTERVAL);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let idle = sleep_until(Instant::now() + SOCKET_IDLE_TIMEOUT);
        let write_limit = sleep_until(Instant::now());
        tokio::pin!(idle, write_limit);
        let mut outgoing = None;
        let mut flushing = false;
        let mut pong = false;
        loop {
            self.notes.respond();
            if !flushing && pong {
                pong = false;
                flushing = true;
                write_limit
                    .as_mut()
                    .reset(Instant::now() + SOCKET_WRITE_TIMEOUT);
            }
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(Control::Close(reason)) => return reason,
                    Some(Control::Abandon(id)) => { self.pending.remove(&id); }
                    Some(Control::StartUpload(reply)) => {
                        let id = self.next_upload;
                        self.next_upload += 1;
                        let _ = reply.send(id);
                    }
                    None => return "the client dropped the connection".into(),
                },
                () = &mut idle => return "the WebSocket read deadline elapsed".into(),
                () = &mut write_limit, if flushing => {
                    return "the WebSocket write deadline elapsed".into();
                }
                result = poll_fn(|cx| {
                    // Keep the frame and flush state across polls so reads
                    // and close commands can proceed during backpressure.
                    if outgoing.is_some() {
                        ready!(sink.poll_ready_unpin(cx))?;
                        sink.start_send_unpin(outgoing.take().expect("ready frame"))?;
                    }
                    sink.poll_flush_unpin(cx)
                }), if flushing => {
                    if let Err(error) = result {
                        return format!("writing to the WebSocket: {error}").into();
                    }
                    flushing = false;
                }
                () = self.notes.request() => {}
                _ = keepalive.tick(), if !flushing => {
                    outgoing = Some(Message::Ping(Bytes::new()));
                }
                frame = stream.next() => {
                    idle.as_mut().reset(Instant::now() + SOCKET_IDLE_TIMEOUT);
                    match self.receive(frame) {
                        Ok(flush_pong) => pong |= flush_pong,
                        Err(reason) => return reason,
                    }
                }
                request = self.requests.recv(), if !flushing => {
                    let Some((frame, call)) = request else {
                        return "the client dropped the connection".into();
                    };
                    outgoing = self.prepare(frame, call);
                }
                chunk = self.chunks.recv(), if !flushing => {
                    match chunk {
                        Some(Bulk::Call(frame, call)) => {
                            self.bulk_slots.add_permits(1);
                            outgoing = self.prepare(frame, call);
                        }
                        Some(Bulk::AbortUpload(upload)) => {
                            let id = self.allocate_id();
                            let frame = encode_content_frame(&ContentRequest::UploadAbort { id, upload }, &[])
                                .expect("an upload abort has a fixed-size header");
                            outgoing = Some(Message::Binary(Bytes::from(frame)));
                        }
                        None => return "the client dropped the connection".into(),
                    }
                }
            }
            if outgoing.is_some() && !flushing {
                flushing = true;
                write_limit
                    .as_mut()
                    .reset(Instant::now() + SOCKET_WRITE_TIMEOUT);
            }
        }
    }

    /// Tungstenite queues a pong when reading a ping. The writer still
    /// needs to flush it when there are no outgoing calls.
    fn receive(&mut self, frame: Option<Result<Message, WsError>>) -> Result<bool, Arc<str>> {
        let message = match frame {
            Some(Ok(message)) => message,
            Some(Err(error)) => return Err(format!("reading from the WebSocket: {error}").into()),
            None => return Err("the server closed the WebSocket".into()),
        };
        match message {
            Message::Close(frame) => {
                Err(frame.filter(|frame| !frame.reason.is_empty()).map_or_else(
                    || "the server closed the WebSocket".into(),
                    |frame| frame.reason.as_str().into(),
                ))
            }
            Message::Ping(_) => Ok(true),
            Message::Pong(_) => Ok(false),
            message => {
                if let Some((id, value)) = dispatch(message, &mut self.notes)
                    .map_err(|error| format!("invalid binary content frame: {error}"))?
                    && let Some(reply) = self.pending.remove(&id)
                {
                    let _ = reply.send(Ok(value));
                }
                Ok(false)
            }
        }
    }

    const fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn prepare(&mut self, frame: RequestFrame, call: Call) -> Option<Message> {
        let id = self.allocate_id();
        match frame.encode(id) {
            Ok(message) => {
                // An admitted call still goes out if its receiver was
                // dropped. It no longer needs a reply entry in that case.
                if call.assigned.send(id).is_ok() {
                    self.pending.insert(id, call.reply);
                }
                Some(message)
            }
            Err(error) => {
                let _ = call.reply.send(Err(error));
                None
            }
        }
    }
}
