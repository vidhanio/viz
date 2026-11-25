//! Shared WebSocket dialing, handshake, and request correlation.

use std::{
    collections::HashMap,
    fmt,
    hash::Hash,
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, UnixStream},
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderValue, Uri},
        protocol::WebSocketConfig,
    },
};
use viz_config::ExposeSecret as _;
use viz_protocol::{
    Hello, HelloParams, Method, PROTOCOL_VERSION,
    rpc::{Id, Request, Response, RpcError},
};

use crate::{Endpoint, Error, Result, ssh::SshStream};

const RPC_PATH: &str = "/v2/rpc";

/// Async byte stream underlying an upgraded viz WebSocket.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Raw WebSocket used by the server gateway.
pub type Socket = WebSocketStream<MaybeTlsStream<Box<dyn Io>>>;

/// Identity and mode for a server-to-server WebSocket.
#[derive(Debug, Clone, Copy)]
pub struct PeerIdentity<'a> {
    /// Environment initiating the connection.
    pub source: &'a str,
    /// Environment receiving the connection.
    pub destination: &'a str,
    /// Selects the peer RPC scope instead of the operator gateway.
    pub delegation: bool,
}

/// Upgrades a viz connection, optionally targeting a peer and asserting the
/// source environment on local and SSH transports.
///
/// # Errors
///
/// Returns an error if the remote does not accept the WebSocket upgrade.
pub async fn dial(
    endpoint: &Endpoint,
    peer: Option<PeerIdentity<'_>>,
    frame_limit: usize,
) -> Result<Socket> {
    static TLS: Once = Once::new();
    let connect_error = |source: Box<dyn std::error::Error + Send + Sync>| Error::Connect {
        endpoint: endpoint.to_string(),
        source,
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(frame_limit))
        .max_frame_size(Some(frame_limit));
    let mut ssh = None;
    let (mut request, stream): (_, Box<dyn Io>) = match endpoint {
        Endpoint::Unix { path } => {
            let request = format!("ws://localhost{RPC_PATH}")
                .into_client_request()
                .map_err(|error| connect_error(error.into()))?;
            let stream = UnixStream::connect(path)
                .await
                .map_err(|error| connect_error(error.into()))?;
            (request, Box::new(stream))
        }
        Endpoint::Ssh {
            destination,
            command,
        } => {
            let request = format!("ws://localhost{RPC_PATH}")
                .into_client_request()
                .map_err(|error| connect_error(error.into()))?;
            let (stream, process) = SshStream::spawn(destination, command.as_deref())?;
            ssh = Some((destination, process));
            (request, Box::new(stream))
        }
        Endpoint::Http { url, token } => {
            let uri: Uri = url
                .parse()
                .map_err(|error| connect_error(Box::new(error)))?;
            let (scheme, default_port) = match uri.scheme_str() {
                Some("http") => ("ws", 80),
                Some("https") => ("wss", 443),
                _ => return Err(connect_error("expected an HTTP(S) origin".into())),
            };
            let authority = uri
                .authority()
                .ok_or_else(|| connect_error("expected an HTTP(S) authority".into()))?;
            let mut request = format!(
                "{scheme}://{authority}{}{RPC_PATH}",
                uri.path().trim_end_matches('/')
            )
            .into_client_request()
            .map_err(|error| connect_error(error.into()))?;
            let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
                .map_err(|error| connect_error(error.into()))?;
            auth.set_sensitive(true);
            request.headers_mut().insert("authorization", auth);
            TLS.call_once(|| {
                let _ = rustls::crypto::ring::default_provider().install_default();
            });
            let host = authority.host().trim_matches(['[', ']']);
            let stream = TcpStream::connect((host, authority.port_u16().unwrap_or(default_port)))
                .await
                .map_err(|error| connect_error(error.into()))?;
            (request, Box::new(stream))
        }
    };
    if let Some(PeerIdentity {
        source,
        destination,
        delegation,
    }) = peer
    {
        let headers = request.headers_mut();
        headers.insert(
            "x-viz-environment",
            HeaderValue::from_str(destination).map_err(|error| connect_error(error.into()))?,
        );
        if delegation {
            headers.insert("x-viz-peer-rpc", HeaderValue::from_static("1"));
        }
        if !matches!(endpoint, Endpoint::Http { .. }) {
            headers.insert(
                "x-viz-peer",
                HeaderValue::from_str(source).map_err(|error| connect_error(error.into()))?,
            );
        }
    }
    let upgrading =
        tokio_tungstenite::client_async_tls_with_config(request, stream, Some(config), None);
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), upgrading).await;
    match (result, ssh) {
        (Ok(Ok((socket, _))), _) => Ok(socket),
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
    pending: Arc<Pending<u64, V>>,
    next: Arc<AtomicU64>,
}

impl<V> Clone for Transport<V> {
    fn clone(&self) -> Self {
        Self {
            outgoing: self.outgoing.clone(),
            pending: Arc::clone(&self.pending),
            next: Arc::clone(&self.next),
        }
    }
}

impl<V: Send + 'static> Transport<V> {
    pub async fn connect(
        endpoint: &Endpoint,
        params: HelloParams,
        peer: Option<PeerIdentity<'_>>,
        frame_limit: usize,
        capacity: usize,
        mut dispatch: impl FnMut(Message, &Pending<u64, V>) -> bool + Send + 'static,
    ) -> Result<(Self, Hello)> {
        let mut ws = dial(endpoint, peer, frame_limit).await?;
        ws.send(request(0, &params)?)
            .await
            .map_err(|_| Error::Closed)?;
        let hello = loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let reply: Response<'_, Hello> =
                        serde_json::from_str(text.as_str()).map_err(|source| Error::Decode {
                            method: HelloParams::NAME,
                            source,
                        })?;
                    if reply.id != Id::Number(0) {
                        return Err(Error::Decode {
                            method: HelloParams::NAME,
                            source: serde_json::Error::io(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "hello response ID mismatch",
                            )),
                        });
                    }
                    break reply
                        .payload
                        .into_result()
                        .map_err(|error| rpc_error(HelloParams::NAME, error))?;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return Err(Error::Closed),
            }
        };
        if let Some(peer) = peer
            && hello.environment != peer.destination
        {
            return Err(Error::Environment {
                expected: peer.destination.to_owned(),
                actual: hello.environment,
            });
        }
        if hello.protocol != PROTOCOL_VERSION {
            return Err(Error::Protocol {
                server: hello.protocol,
            });
        }
        let pending = Arc::new(Pending(Mutex::new(Some(HashMap::new()))));
        let calls = Arc::clone(&pending);
        let (outgoing, mut rx) = mpsc::channel::<Message>(capacity);
        let (mut sink, mut stream) = ws.split();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    outgoing = rx.recv() => {
                        let Some(message) = outgoing else { break };
                        let closing = message.is_close();
                        if sink.send(message).await.is_err() || closing {
                            break;
                        }
                    }
                    incoming = stream.next() => {
                        let Some(Ok(message)) = incoming else { break };
                        if message.is_close() || !dispatch(message, &calls) {
                            break;
                        }
                    }
                }
            }
            drop(rx);
            calls.0.lock().expect("pending calls lock poisoned").take();
        });
        Ok((
            Self {
                outgoing,
                pending,
                next: Arc::new(AtomicU64::new(1)),
            },
            hello,
        ))
    }

    pub fn is_closed(&self) -> bool {
        self.outgoing.is_closed()
    }

    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn call(&self, id: u64, message: Message) -> Result<V> {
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
        self.outgoing
            .send(message)
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)
    }

    pub fn close(&self) {
        if self.outgoing.try_send(Message::Close(None)).is_err() {
            let outgoing = self.outgoing.clone();
            tokio::spawn(async move {
                let _ = outgoing.send(Message::Close(None)).await;
            });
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
