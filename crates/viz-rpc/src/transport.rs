//! Shared WebSocket dialing, the upgrade handshake, and request correlation.

use std::{
    collections::HashMap,
    fmt,
    hash::Hash,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    sync::{Notify, mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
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
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    Hello, HostId, Method, PROTOCOL_VERSION, RPC_PATH,
    rpc::{Id, Request, RpcError},
    upgrade,
};

use crate::{Endpoint, Error, Result, ssh::SshStream};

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

pub fn request<M: Method>(id: u64, params: &M) -> Result<Message> {
    serde_json::to_string(&Request::new(Id::Number(id), M::NAME, params))
        .map(Message::text)
        .map_err(|source| Error::Encode {
            method: M::NAME,
            source,
        })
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

/// Correlates frames with callers and wakes them on disconnect.
#[derive(Debug)]
pub struct Transport<V> {
    outgoing: mpsc::Sender<Message>,
    bulk: mpsc::Sender<Message>,
    pending: Arc<Pending<u64, V>>,
    next: Arc<AtomicU64>,
    cancel: CancellationToken,
}

impl<V> Clone for Transport<V> {
    fn clone(&self) -> Self {
        Self {
            outgoing: self.outgoing.clone(),
            bulk: self.bulk.clone(),
            pending: Arc::clone(&self.pending),
            next: Arc::clone(&self.next),
            cancel: self.cancel.clone(),
        }
    }
}

impl<V: Send + 'static> Transport<V> {
    pub async fn connect(
        endpoint: &Endpoint,
        environment: Option<&str>,
        peer: Option<PeerIdentity<'_>>,
        mut dispatch: impl FnMut(Message, &Pending<u64, V>) -> bool + Send + 'static,
    ) -> Result<(Self, Hello)> {
        let (ws, hello) = dial(endpoint, environment, peer).await?;
        let pending = Arc::new(Pending(Mutex::new(Some(HashMap::new()))));
        let calls = Arc::clone(&pending);
        let (outgoing, mut rx) = mpsc::channel::<Message>(256);
        let (bulk, mut chunks) = mpsc::channel::<Message>(16);
        let (mut sink, mut stream) = ws.split();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            let flush = Notify::new();
            let reader = async {
                while let Ok(Some(Ok(message))) = timeout(SOCKET_IDLE_TIMEOUT, stream.next()).await
                {
                    match message {
                        Message::Close(_) => break,
                        Message::Ping(_) => flush.notify_one(),
                        Message::Pong(_) => {}
                        message => {
                            if !dispatch(message, &calls) {
                                break;
                            }
                        }
                    }
                }
            };
            let writer = async {
                let mut timer =
                    interval_at(Instant::now() + SOCKET_PING_INTERVAL, SOCKET_PING_INTERVAL);
                timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    let message = tokio::select! {
                        biased;
                        _ = timer.tick() => Some(Message::Ping(bytes::Bytes::new())),
                        () = flush.notified() => None,
                        outgoing = rx.recv() => {
                            let Some(message) = outgoing else { break };
                            Some(message)
                        }
                        frame = chunks.recv() => {
                            let Some(message) = frame else { break };
                            Some(message)
                        }
                    };
                    let closing = message.as_ref().is_some_and(Message::is_close);
                    let result = timeout(SOCKET_WRITE_TIMEOUT, async {
                        match message {
                            Some(message) => sink.send(message).await,
                            None => sink.flush().await,
                        }
                    })
                    .await;
                    if !matches!(result, Ok(Ok(()))) || closing {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                () = stop.cancelled() => {},
                () = reader => {},
                () = writer => {},
            }
            drop(rx);
            calls.clear();
            stop.cancel();
        });
        Ok((
            Self {
                outgoing,
                bulk,
                pending,
                next: Arc::new(AtomicU64::new(1)),
                cancel,
            },
            hello,
        ))
    }

    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled() || self.outgoing.is_closed()
    }

    pub async fn closed(&self) {
        self.cancel.cancelled().await;
    }

    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn call(&self, id: u64, message: Message) -> Result<V> {
        self.call_with_on_sent(id, message, || {}).await
    }

    pub async fn call_with_on_sent(
        &self,
        id: u64,
        message: Message,
        on_sent: impl FnOnce(),
    ) -> Result<V> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .0
            .lock()
            .expect("pending calls lock poisoned")
            .as_mut()
            .ok_or(Error::Closed)?
            .insert(id, tx);
        let _guard = PendingGuard {
            pending: &self.pending,
            key: id,
        };
        self.lane(&message)
            .send(message)
            .await
            .map_err(|_| Error::Closed)?;
        on_sent();
        rx.await.map_err(|_| Error::Closed)
    }

    pub fn close(&self) {
        if !self.is_closed() {
            let _ = self.outgoing.try_send(Message::Close(None));
        }
        self.cancel.cancel();
        self.pending.clear();
    }

    /// Best-effort fire-and-forget frame dispatch used by RAII cleanup guards
    /// such as an upload abort.
    pub fn send_fire_and_forget(&self, message: Message) {
        if self.is_closed() {
            return;
        }
        let lane = self.lane(&message);
        if let Err(mpsc::error::TrySendError::Full(message)) = lane.try_send(message)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let outgoing = lane.clone();
            handle.spawn(async move {
                let _ = outgoing.send(message).await;
            });
        }
    }

    fn lane(&self, message: &Message) -> &mpsc::Sender<Message> {
        if message.is_binary() {
            &self.bulk
        } else {
            &self.outgoing
        }
    }
}

pub type RpcReply = serde_json::Result<Result<Value, RpcError>>;

/// The map is absent after the connection closes, including for late callers.
pub struct Pending<K, V>(Mutex<Option<HashMap<K, oneshot::Sender<V>>>>);

impl<K, V> fmt::Debug for Pending<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending").finish_non_exhaustive()
    }
}

impl<K, V> Pending<K, V> {
    fn clear(&self) {
        self.0.lock().expect("pending calls lock poisoned").take();
    }
}

impl<K: Eq + Hash, V> Pending<K, V> {
    fn take(&self, key: &K) -> Option<oneshot::Sender<V>> {
        self.0
            .lock()
            .expect("pending calls lock poisoned")
            .as_mut()?
            .remove(key)
    }

    pub fn resolve(&self, key: &K, value: V) {
        if let Some(tx) = self.take(key) {
            let _ = tx.send(value);
        }
    }
}

struct PendingGuard<'a, K: Eq + Hash, V> {
    pending: &'a Pending<K, V>,
    key: K,
}

impl<K: Eq + Hash, V> Drop for PendingGuard<'_, K, V> {
    fn drop(&mut self) {
        self.pending.take(&self.key);
    }
}
