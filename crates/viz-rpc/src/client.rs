//! Concurrent RPC client over a single Unix or tailnet JSON stream.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use viz_config::{Endpoint, TailnetAddr};
use viz_protocol::{Event, Request, Response, WireMessage};

use crate::{
    Error, Result,
    frame::{read_message, write_message},
    tailnet,
};

const CALL_QUEUE_CAPACITY: usize = 64;
const INCOMING_QUEUE_CAPACITY: usize = 64;
const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Client for one viz server connection.
///
/// Cheap to clone; dropping the final clone shuts down the background tasks.
#[derive(Debug, Clone)]
pub struct Client {
    inner: Arc<ClientInner>,
}

#[derive(Debug)]
struct ClientInner {
    calls: mpsc::Sender<OutgoingCall>,
    control: mpsc::UnboundedSender<Control>,
    events: broadcast::Sender<Event>,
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
    request: Request,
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

impl Client {
    /// Connects to a configured [`Endpoint`] (local socket, Unix path, or
    /// tailnet peer).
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
        let stream = tailnet::dial(addr).await?;
        Ok(Self::from_stream(stream))
    }

    /// Wraps an already-connected async byte stream in a client.
    #[must_use]
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read, mut write) = tokio::io::split(stream);
        let (calls, calls_rx) = mpsc::channel(CALL_QUEUE_CAPACITY);
        let (control, control_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (closed_tx, closed) = watch::channel(None);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WireMessage>(CALL_QUEUE_CAPACITY);
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_QUEUE_CAPACITY);

        let writer_control = control.clone();
        let writer = tokio::spawn(async move {
            while let Some(message) = writer_rx.recv().await {
                if let Err(error) = write_message(&mut write, &message).await {
                    let _sent = writer_control
                        .send(Control::Close(format!("writing to server: {error}").into()));
                    return;
                }
            }
        });

        // A dedicated reader task keeps partial frames alive across RPC
        // calls; `select!` below must only await cancellation-safe channels.
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::new(read);
            loop {
                let incoming = match read_message::<_, WireMessage>(&mut reader).await {
                    Ok(Some(message)) => Incoming::Message(Box::new(message)),
                    Ok(None) => Incoming::Closed("server closed the connection".into()),
                    Err(error) => Incoming::Closed(format!("reading from server: {error}").into()),
                };
                let closed = matches!(incoming, Incoming::Closed(_));
                if incoming_tx.send(incoming).await.is_err() || closed {
                    return;
                }
            }
        });

        let actor = ClientActor {
            incoming: incoming_rx,
            calls: calls_rx,
            control: control_rx,
            writer: writer_tx,
            permit: None,
            events: events.clone(),
            closed: closed_tx,
            pending: HashMap::new(),
        };
        tokio::spawn(actor.run(reader, writer));

        Self {
            inner: Arc::new(ClientInner {
                calls,
                control,
                events,
                closed,
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// Sends an RPC request and awaits its correlated response.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] if the server replies with an RPC error, or
    /// [`Error::Closed`] if the connection terminates before a reply arrives.
    pub async fn call(&self, request: Request) -> Result<Response> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut cancel = CancelGuard {
            control: &self.inner.control,
            id: None,
        };
        self.inner
            .calls
            .send(OutgoingCall {
                id,
                request,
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
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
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

enum Incoming {
    Message(Box<WireMessage>),
    Closed(Arc<str>),
}

struct ClientActor {
    incoming: mpsc::Receiver<Incoming>,
    calls: mpsc::Receiver<OutgoingCall>,
    control: mpsc::UnboundedReceiver<Control>,
    writer: mpsc::Sender<WireMessage>,
    permit: Option<mpsc::OwnedPermit<WireMessage>>,
    events: broadcast::Sender<Event>,
    closed: watch::Sender<Option<Arc<str>>>,
    pending: HashMap<u64, oneshot::Sender<Result<Response>>>,
}

impl ClientActor {
    async fn run(mut self, reader: JoinHandle<()>, writer: JoinHandle<()>) {
        let reason = self.serve().await;
        tracing::debug!(reason = %reason, "rpc client disconnected");
        self.closed.send_replace(Some(Arc::clone(&reason)));
        for (_, reply) in self.pending.drain() {
            let _sent = reply.send(Err(Error::Closed(Arc::clone(&reason))));
        }
        reader.abort();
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
                    permit.send(WireMessage::Request {
                        id: call.id,
                        request: call.request,
                    });
                }
                incoming = self.incoming.recv() => match incoming {
                    Some(Incoming::Message(message)) => {
                        if let Some(reason) = self.dispatch(*message) {
                            return reason;
                        }
                    }
                    Some(Incoming::Closed(reason)) => return reason,
                    None => return "connection reader stopped".into(),
                }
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
