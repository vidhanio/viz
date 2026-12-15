//! Server-side RPC connection wrapper splitting reads, replies, and push
//! events.

use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::mpsc,
};
use viz_protocol::{Event, Request, Response, RpcError, WireMessage};

use crate::{
    Error, Result,
    frame::{read_message, write_message},
};

const REQUEST_QUEUE_CAPACITY: usize = 64;
const OUTGOING_QUEUE_CAPACITY: usize = 256;

/// One RPC request received from a connected client.
#[derive(Debug)]
pub struct IncomingRequest {
    /// Monotonic client-assigned request identifier.
    pub id: u64,
    /// Decoded request payload.
    pub request: Request,
}

/// Active server-side RPC connection split into request stream, responder, and
/// event sink.
#[derive(Debug)]
pub struct Connection {
    /// Incoming requests read from the client. Yields `None` when the client
    /// disconnects.
    pub requests: mpsc::Receiver<IncomingRequest>,
    /// Handle for writing correlated responses back to the client.
    pub responder: Responder,
    /// Handle for pushing asynchronous events over the same socket.
    pub events: EventSender,
}

impl Connection {
    /// Spawns reader and writer tasks for `stream` and returns its split
    /// handles.
    #[must_use]
    pub fn spawn<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read, mut write) = tokio::io::split(stream);
        let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE_CAPACITY);
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<WireMessage>(OUTGOING_QUEUE_CAPACITY);

        tokio::spawn(async move {
            while let Some(message) = outgoing_rx.recv().await {
                if let Err(error) = write_message(&mut write, &message).await {
                    tracing::debug!(%error, "rpc server write failed");
                    return;
                }
            }
        });

        tokio::spawn(read_loop(BufReader::new(read), requests_tx));

        Self {
            requests,
            responder: Responder {
                outgoing: outgoing_tx.clone(),
            },
            events: EventSender {
                outgoing: outgoing_tx,
            },
        }
    }

    /// Consumes the connection and returns `(requests, responder, events)`.
    #[must_use]
    pub fn into_parts(self) -> (mpsc::Receiver<IncomingRequest>, Responder, EventSender) {
        (self.requests, self.responder, self.events)
    }
}

async fn read_loop<R>(mut reader: BufReader<R>, requests_tx: mpsc::Sender<IncomingRequest>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    loop {
        let frame = tokio::select! {
            () = requests_tx.closed() => break,
            frame = read_message::<_, WireMessage>(&mut reader) => frame,
        };
        let message = match frame {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(error) => {
                tracing::debug!(%error, "rpc server read failed");
                break;
            }
        };
        match message {
            WireMessage::Request { id, request } => {
                let sent = requests_tx.send(IncomingRequest { id, request }).await;
                if sent.is_err() {
                    break;
                }
            }
            WireMessage::Response { .. } | WireMessage::Event { .. } => {
                tracing::warn!("closing rpc connection after unexpected client frame");
                break;
            }
        }
    }
}

/// Cloneable handle for sending RPC responses on a [`Connection`].
#[derive(Debug, Clone)]
pub struct Responder {
    outgoing: mpsc::Sender<WireMessage>,
}

impl Responder {
    /// Sends a response frame (`Ok(Response)` or `Err(RpcError)`) for request
    /// `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn reply(
        &self,
        id: u64,
        result: std::result::Result<Response, RpcError>,
    ) -> Result<()> {
        self.outgoing
            .send(WireMessage::Response { id, result })
            .await
            .map_err(|_closed| Error::Closed("client connection closed".into()))
    }

    /// Sends a successful [`Response`] for request `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn ok(&self, id: u64, response: Response) -> Result<()> {
        self.reply(id, Ok(response)).await
    }

    /// Sends a structured [`RpcError`] for request `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn err(&self, id: u64, error: RpcError) -> Result<()> {
        self.reply(id, Err(error)).await
    }
}

/// Cloneable handle for pushing asynchronous [`Event`]s over a [`Connection`].
#[derive(Debug, Clone)]
pub struct EventSender {
    outgoing: mpsc::Sender<WireMessage>,
}

impl EventSender {
    /// Queues an event to be written to the client, awaiting backpressure if
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn send(&self, event: Event) -> Result<()> {
        self.outgoing
            .send(WireMessage::Event { event })
            .await
            .map_err(|_closed| Error::Closed("client connection closed".into()))
    }

    /// Attempts to queue an event without awaiting.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the writer is closed or its queue is full.
    pub fn try_send(&self, event: Event) -> Result<()> {
        self.outgoing
            .try_send(WireMessage::Event { event })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Error::Full("client event queue is full"),
                mpsc::error::TrySendError::Closed(_) => {
                    Error::Closed("client connection closed".into())
                }
            })
    }
}
