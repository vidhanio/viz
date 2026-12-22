//! Concurrent RPC client over a single Unix, tailnet, or in-memory JSON stream.
//!
//! [`Client`] is the negotiated connection every caller uses: it completes the
//! `hello` handshake, checks [`PROTOCOL_VERSION`], and decodes typed
//! [`Method`] results. [`RawClient`] is the unnegotiated transport underneath,
//! for low-level framing tests.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf},
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Duration, timeout},
};
use tokio_util::codec::{FramedRead, FramedWrite};
use viz_config::{Endpoint, TailnetAddr};
use viz_protocol::{
    Event, Hello, Method, PROTOCOL_VERSION, Request, Response, WireMessage, methods,
};

use crate::{
    Error, Result,
    frame::{JsonCodec, encode_message},
    tailnet,
};

const CALL_QUEUE_CAPACITY: usize = 64;
const EVENT_CHANNEL_CAPACITY: usize = 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Negotiated client for one viz server connection.
///
/// Cheap to clone; dropping the final clone shuts down the background tasks.
#[derive(Debug, Clone)]
pub struct Client {
    raw: RawClient,
    hello: Arc<Hello>,
}

impl Client {
    /// Connects to a configured [`Endpoint`] (local socket, Unix path, or
    /// tailnet peer) and negotiates the protocol.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] or [`Error::Refused`] if the connection
    /// cannot be established, or a negotiation error from
    /// [`RawClient::negotiate`].
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        RawClient::connect(endpoint).await?.negotiate().await
    }

    /// The server's handshake reply.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Sends one typed RPC and decodes its output.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] if the server replies with an RPC error,
    /// [`Error::Unexpected`] if it answers with another method's response, or
    /// a transport error from [`RawClient::call_raw`].
    pub async fn call<M: Method>(&self, params: M) -> Result<M::Output> {
        let response = self.raw.call_raw(params).await?;
        Ok(M::decode(response)?)
    }

    /// Sends an untyped request and returns the raw response; for wire-level
    /// tests only.
    ///
    /// # Errors
    ///
    /// See [`RawClient::call_raw`].
    pub async fn call_raw(&self, request: impl Into<Request>) -> Result<Response> {
        self.raw.call_raw(request).await
    }

    /// Subscribes to asynchronous [`Event`] messages pushed by the server.
    ///
    /// Returns `None` once the connection has closed.
    #[must_use]
    pub fn subscribe_events(&self) -> Option<broadcast::Receiver<Event>> {
        self.raw.subscribe_events()
    }

    /// Returns whether the underlying connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.raw.is_closed()
    }

    /// Returns the close reason once the connection has terminated.
    #[must_use]
    pub fn close_reason(&self) -> Option<Arc<str>> {
        self.raw.close_reason()
    }

    /// Waits until the underlying connection closes.
    pub async fn closed(&self) {
        self.raw.closed().await;
    }

    /// Explicitly closes the connection and fails all in-flight calls.
    pub fn close(&self) {
        self.raw.close();
    }
}

/// Unnegotiated client for one viz server connection.
///
/// Cheap to clone; dropping the final clone shuts down the background tasks.
#[derive(Debug, Clone)]
pub struct RawClient {
    inner: Arc<ClientInner>,
}

#[derive(Debug)]
struct ClientInner {
    calls: mpsc::Sender<OutgoingCall>,
    control: mpsc::UnboundedSender<Control>,
    events: broadcast::WeakSender<Event>,
    closed: watch::Receiver<Option<Arc<str>>>,
    next_id: AtomicU64,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        let _sent = self
            .control
            .send(Control::Close("the client was dropped".into()));
    }
}

struct OutgoingCall {
    id: u64,
    frame: Bytes,
    reply: oneshot::Sender<Result<Response>>,
}

enum Control {
    Close(Arc<str>),
    Cancel(u64),
}

/// Cancels an in-flight pending entry if the caller future is dropped early.
struct CancelGuard<'client> {
    control: &'client mpsc::UnboundedSender<Control>,
    id: Option<u64>,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let _sent = self.control.send(Control::Cancel(id));
        }
    }
}

impl RawClient {
    /// Connects to a configured [`Endpoint`] (local socket, Unix path, or
    /// tailnet peer) without negotiating.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] or [`Error::Refused`] if the connection
    /// cannot be established.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        match endpoint {
            Endpoint::Local => {
                let path = viz_config::default_socket().map_err(|source| Error::Connect {
                    endpoint: endpoint.to_string(),
                    source: Box::new(source),
                })?;
                Self::connect_unix(path.as_path()).await
            }
            Endpoint::Unix(path) => Self::connect_unix(path.as_path()).await,
            Endpoint::Tailnet(addr) => Self::connect_tailnet(addr).await,
        }
    }

    /// Connects directly to a Unix domain socket at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the socket cannot be opened.
    pub async fn connect_unix(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| Error::Connect {
                endpoint: format!("unix:{}", path.display()),
                source: Box::new(source),
            })?;
        Ok(Self::from_stream(stream))
    }

    /// Connects to a tailnet peer and completes mutual `whois` admission.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`], [`Error::Refused`], or [`Error::Closed`] if
    /// dialing or admission fails.
    pub async fn connect_tailnet(addr: &TailnetAddr) -> Result<Self> {
        let (reader, write) = tailnet::dial(addr).await?;
        Ok(Self::from_framed(reader, write))
    }

    /// Wraps an already-connected async byte stream in a client.
    #[must_use]
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read, write) = tokio::io::split(stream);
        Self::from_framed(FramedRead::new(read, JsonCodec::new()), write)
    }

    fn from_framed<S>(
        reader: FramedRead<ReadHalf<S>, JsonCodec<WireMessage>>,
        write: WriteHalf<S>,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (calls, calls_rx) = mpsc::channel(CALL_QUEUE_CAPACITY);
        let (control, control_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let weak_events = events.downgrade();
        let (closed_tx, closed) = watch::channel(None);
        let (writer_tx, mut writer_rx) = mpsc::channel::<Bytes>(CALL_QUEUE_CAPACITY);

        let writer_control = control.clone();
        let writer = tokio::spawn(async move {
            let mut framed = FramedWrite::new(write, JsonCodec::<()>::new());
            while let Some(frame) = writer_rx.recv().await {
                if let Err(error) = framed.send(frame).await {
                    let _sent = writer_control
                        .send(Control::Close(format!("writing to server: {error}").into()));
                    return;
                }
            }
        });

        let actor = ClientActor {
            reader,
            calls: calls_rx,
            control: control_rx,
            writer: writer_tx,
            permit: None,
            events,
            closed: closed_tx,
            pending: HashMap::new(),
        };
        tokio::spawn(actor.run(writer));

        Self {
            inner: Arc::new(ClientInner {
                calls,
                control,
                events: weak_events,
                closed,
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// Completes the `hello` handshake and checks that the server speaks
    /// [`PROTOCOL_VERSION`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::VersionMismatch`] when the server speaks another
    /// protocol version, or any error from [`Self::call_raw`].
    pub async fn negotiate(self) -> Result<Client> {
        let response = timeout(
            HANDSHAKE_TIMEOUT,
            self.call_raw(methods::Hello {
                protocol_version: PROTOCOL_VERSION,
            }),
        )
        .await
        .map_err(|_elapsed| Error::Closed("rpc handshake timed out".into()))??;
        let hello = methods::Hello::decode(response)?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(Error::VersionMismatch {
                server: hello.protocol_version,
            });
        }
        Ok(Client {
            raw: self,
            hello: Arc::new(hello),
        })
    }

    /// Sends an RPC request and awaits its correlated response.
    ///
    /// Message encoding and size checks happen before the request reaches the
    /// shared connection, so a locally invalid request only fails this caller.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] if the server replies with an RPC error,
    /// [`Error::Protocol`] if the request cannot be encoded within the frame
    /// limit, or [`Error::Closed`] if the connection terminates before a reply
    /// arrives.
    pub async fn call_raw(&self, request: impl Into<Request>) -> Result<Response> {
        let request = request.into();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = encode_message(&WireMessage::Request { id, request })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut cancel = CancelGuard {
            control: &self.inner.control,
            id: None,
        };
        self.inner
            .calls
            .send(OutgoingCall {
                id,
                frame,
                reply: reply_tx,
            })
            .await
            .map_err(|_closed| self.close_error())?;
        cancel.id = Some(id);
        let response = reply_rx.await;
        cancel.id = None;
        response.map_err(|_closed| self.close_error())?
    }

    /// Subscribes to asynchronous [`Event`] messages pushed by the server.
    ///
    /// Returns `None` once the connection has closed.
    #[must_use]
    pub fn subscribe_events(&self) -> Option<broadcast::Receiver<Event>> {
        self.inner.events.upgrade().map(|events| events.subscribe())
    }

    /// Returns whether the underlying connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.borrow().is_some()
    }

    /// Returns the close reason once the connection has terminated.
    #[must_use]
    pub fn close_reason(&self) -> Option<Arc<str>> {
        self.inner.closed.borrow().clone()
    }

    /// Waits until the underlying connection closes.
    pub async fn closed(&self) {
        let mut watch = self.inner.closed.clone();
        let _changed = watch.wait_for(Option::is_some).await;
    }

    /// Explicitly closes the connection and fails all in-flight calls.
    pub fn close(&self) {
        let _sent = self
            .inner
            .control
            .send(Control::Close("closed by client".into()));
    }

    fn close_error(&self) -> Error {
        Error::Closed(
            self.close_reason()
                .unwrap_or_else(|| "connection task exited".into()),
        )
    }
}

struct ClientActor<S> {
    reader: FramedRead<ReadHalf<S>, JsonCodec<WireMessage>>,
    calls: mpsc::Receiver<OutgoingCall>,
    control: mpsc::UnboundedReceiver<Control>,
    writer: mpsc::Sender<Bytes>,
    permit: Option<mpsc::OwnedPermit<Bytes>>,
    events: broadcast::Sender<Event>,
    closed: watch::Sender<Option<Arc<str>>>,
    pending: HashMap<u64, oneshot::Sender<Result<Response>>>,
}

impl<S: AsyncRead + Unpin> ClientActor<S> {
    async fn run(mut self, writer: JoinHandle<()>) {
        let reason = self.serve().await;
        tracing::debug!(reason = %reason, "rpc client disconnected");
        self.closed.send_replace(Some(Arc::clone(&reason)));
        for (_, reply) in self.pending.drain() {
            let _sent = reply.send(Err(Error::Closed(Arc::clone(&reason))));
        }
        writer.abort();
    }

    async fn serve(&mut self) -> Arc<str> {
        loop {
            tokio::select! {
                control = self.control.recv() => match control {
                    Some(Control::Close(reason)) => return reason,
                    Some(Control::Cancel(id)) => {
                        let _removed = self.pending.remove(&id);
                    }
                    None => return "the client was dropped".into(),
                },
                permit = self.writer.clone().reserve_owned(), if self.permit.is_none() => {
                    match permit {
                        Ok(permit) => self.permit = Some(permit),
                        Err(_) => return "connection writer stopped".into(),
                    }
                }
                call = self.calls.recv(), if self.permit.is_some() => {
                    let Some(call) = call else {
                        return "the client was dropped".into();
                    };
                    if call.reply.is_closed() {
                        continue;
                    }
                    self.pending.insert(call.id, call.reply);
                    let Some(permit) = self.permit.take() else {
                        return "missing writer permit".into();
                    };
                    permit.send(call.frame);
                }
                frame = self.reader.next() => match frame {
                    Some(Ok(message)) => {
                        if let Some(reason) = self.dispatch(message) {
                            return reason;
                        }
                    }
                    Some(Err(error)) => return format!("reading from server: {error}").into(),
                    None => return "server closed the connection".into(),
                },
            }
        }
    }

    fn dispatch(&mut self, message: WireMessage) -> Option<Arc<str>> {
        match message {
            WireMessage::Response { id, result } => {
                if let Some(reply) = self.pending.remove(&id) {
                    let _sent = reply.send(result.map_err(Error::Rpc));
                }
                None
            }
            WireMessage::Event { event } => {
                let _receivers = self.events.send(event);
                None
            }
            WireMessage::Request { .. } => Some("server sent an unexpected request frame".into()),
        }
    }
}
