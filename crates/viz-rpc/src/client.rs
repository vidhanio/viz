//! JSON-RPC and binary transfers on one WebSocket.

use std::sync::{Arc, atomic::AtomicU64};

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message;
use viz_protocol::{ContentResponse, decode_content_frame_offset, rpc::Response};

use crate::{
    Endpoint, Error, PeerIdentity, Result,
    protocol::{Hello, Method, Notification},
    transport::{self, Pending, RpcReply, Transport},
};

/// Bounded incoming notification queue capacity before triggering a reconnect
/// resync.
const NOTIFICATION_CAPACITY: usize = 1024;

/// A connected client. Cheap to clone; calls may run concurrently.
#[derive(Debug, Clone)]
pub struct Client {
    pub(super) transport: Transport<Reply>,
    pub(super) transfers: Arc<Transfers>,
}

#[derive(Debug)]
pub struct Transfers {
    pub(super) next_upload: AtomicU64,
    pub(super) reads: Semaphore,
}

#[derive(Debug)]
pub enum Reply {
    Rpc(RpcReply),
    Content(ContentResponse, Bytes),
}

/// A fresh connection: the client, its notifications, and the serving
/// environment from the upgrade.
#[derive(Debug)]
pub struct Connection {
    /// Handle for calls.
    pub client: Client,
    /// Notifications pushed by the server. Ends when the connection closes.
    pub notifications: mpsc::Receiver<Notification>,
    /// The serving environment, from the upgrade response.
    pub hello: Hello,
    /// Whether the server shares this process's machine, so workspace paths in
    /// its replies name files on the local filesystem. False when either side
    /// lacks a machine identifier, since locality cannot then be established.
    pub same_host: bool,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<Connection>();
};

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
        let (notify_tx, notifications) = mpsc::channel(NOTIFICATION_CAPACITY);
        let notify_tx = peer.is_none().then_some(notify_tx);
        let (transport, hello) =
            Transport::connect(endpoint, environment, peer, move |message, pending| {
                dispatch(message, pending, notify_tx.as_ref())
            })
            .await?;
        let client = Self {
            transport,
            transfers: Arc::new(Transfers {
                next_upload: AtomicU64::new(1),
                reads: Semaphore::new(6),
            }),
        };
        tracing::debug!(%endpoint, environment = %hello.environment, "connected to viz server");
        // The first lookup reads the machine id (or spawns a helper on macOS
        // and Windows); later calls hit the process-wide cache.
        let local = tokio::task::spawn_blocking(viz_config::local_host_fingerprint)
            .await
            .ok()
            .flatten();
        let same_host = local.as_deref() == Some(hello.host.as_str());
        Ok(Connection {
            client,
            notifications,
            hello,
            same_host,
        })
    }

    /// Whether this connection has disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    /// Completes once this connection closes.
    pub async fn closed(&self) {
        self.transport.closed().await;
    }

    /// Closes this WebSocket and fails calls that are still pending.
    pub fn close(&self) {
        self.transport.close();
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
        let id = self.transport.next_id();
        let reply = self
            .transport
            .call(id, transport::request(id, params)?)
            .await?;
        let Reply::Rpc(reply) = reply else {
            self.close();
            return Err(Error::Closed);
        };
        let reply = reply
            .map_err(|source| Error::Decode { method, source })?
            .map_err(|error| transport::rpc_error(method, error))?;
        serde_json::from_value(reply).map_err(|source| Error::Decode { method, source })
    }
}

/// Routes each parsed frame to its call or the bounded notification queue.
fn dispatch(
    message: Message,
    pending: &Pending<u64, Reply>,
    notifications: Option<&mpsc::Sender<Notification>>,
) -> bool {
    let text = match message {
        Message::Text(text) => text,
        Message::Binary(bytes) => {
            return match decode_content_frame_offset::<ContentResponse>(&bytes) {
                Ok((response, start)) => {
                    pending.resolve(
                        &response.id(),
                        Reply::Content(response, bytes.slice(start..)),
                    );
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "invalid binary content frame from server"
                    );
                    false
                }
            };
        }
        _ => return true,
    };
    let value: Value = match serde_json::from_str(text.as_str()) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "server sent invalid JSON"
            );
            return true;
        }
    };
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let reply = serde_json::from_value::<Response<'_, Value>>(value)
            .map(|reply| reply.payload.into_result());
        pending.resolve(&id, Reply::Rpc(reply));
    } else if let Some(notifications) = notifications
        && value.get("method").is_some()
    {
        match serde_json::from_value(value) {
            Ok(notification) => {
                if let Err(mpsc::error::TrySendError::Full(_)) =
                    notifications.try_send(notification)
                {
                    tracing::warn!("client notification queue overflowed; closing to resync");
                    return false;
                }
            }
            Err(error) => tracing::debug!(
                error = &error as &dyn std::error::Error,
                "ignoring unknown notification"
            ),
        }
    }
    true
}
