//! The connection: JSON-RPC requests out, responses and notifications in, over
//! one WebSocket driven by a background task.

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use viz_protocol::rpc::Response;

use crate::{
    Endpoint, Error, PeerIdentity, Result,
    protocol::{ClientInfo, Hello, HelloParams, Method, Notification, PROTOCOL_RANGE, limits},
    transport::{self, Pending, RpcReply, Transport},
};

/// Bounded outgoing WebSocket request queue capacity.
const OUTGOING_CAPACITY: usize = 256;
/// Bounded incoming notification queue capacity before triggering a reconnect
/// resync.
const NOTIFICATION_CAPACITY: usize = 1024;

/// A connected client. Cheap to clone; calls may run concurrently.
#[derive(Debug, Clone)]
pub struct Client {
    transport: Transport<RpcReply>,
}

/// A fresh connection: the client, its notifications, and the server's `hello`
/// answer.
#[derive(Debug)]
pub struct Connection {
    /// Handle for calls.
    pub client: Client,
    /// Notifications pushed by the server. Ends when the connection closes.
    pub notifications: mpsc::Receiver<Notification>,
    /// The `hello` result.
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
    /// Connects and says `hello`. The connection's I/O runs on a task spawned
    /// onto the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the server is unreachable, rejects the client, or
    /// speaks another protocol version.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime.
    pub async fn connect(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<Connection> {
        Self::connect_with_peer(endpoint, info, environment, None).await
    }

    /// Connects a persistent control channel scoped to peer requests.
    ///
    /// # Errors
    ///
    /// As [`Self::connect`].
    pub async fn connect_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        peer: PeerIdentity<'_>,
    ) -> Result<Self> {
        Self::connect_with_peer(
            endpoint,
            info,
            Some(peer.destination.to_owned()),
            Some(peer),
        )
        .await
        .map(|connection| connection.client)
    }

    async fn connect_with_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
        peer: Option<PeerIdentity<'_>>,
    ) -> Result<Connection> {
        let (notify_tx, notifications) = mpsc::channel(NOTIFICATION_CAPACITY);
        let notify_tx = peer.is_none().then_some(notify_tx);
        let (transport, hello) = Transport::connect(
            endpoint,
            HelloParams {
                supported: PROTOCOL_RANGE,
                client: info,
                environment,
                channel: viz_protocol::ConnectionChannel::Control,
            },
            peer,
            limits::MAX_WS_FRAME,
            OUTGOING_CAPACITY,
            move |message, pending| dispatch(message, pending, notify_tx.as_ref()),
        )
        .await?;
        let client = Self { transport };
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
            .await?
            .map_err(|source| Error::Decode { method, source })?
            .map_err(|error| transport::rpc_error(method, error))?;
        serde_json::from_value(reply).map_err(|source| Error::Decode { method, source })
    }
}

/// Routes each parsed frame to its call or the bounded notification queue.
fn dispatch(
    message: Message,
    pending: &Pending<u64, RpcReply>,
    notifications: Option<&mpsc::Sender<Notification>>,
) -> bool {
    let Message::Text(text) = message else {
        return true;
    };
    let value: Value = match serde_json::from_str(text.as_str()) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "server sent invalid JSON");
            return true;
        }
    };
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let reply = serde_json::from_value::<Response<'_, Value>>(value)
            .map(|reply| reply.payload.into_result());
        pending.resolve(&id, reply);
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
            Err(error) => tracing::debug!(%error, "ignoring unknown notification"),
        }
    }
    true
}
