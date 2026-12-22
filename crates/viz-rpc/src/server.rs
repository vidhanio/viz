//! Server-side RPC connection wrapper splitting reads, replies, and push
//! events.

use std::{future::Future, time::Duration};

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{Instant, timeout_at},
};
use tokio_util::codec::{FramedRead, FramedWrite};
use viz_protocol::{Event, Request, Response, RpcError, WireMessage};

use crate::{
    Error, Result,
    frame::{JsonCodec, encode_message},
};

const REQUEST_QUEUE_CAPACITY: usize = 64;
const OUTGOING_QUEUE_CAPACITY: usize = 256;
const EOF_DRAIN_GRACE: Duration = Duration::from_millis(500);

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
    /// Splits `stream` into request/response handles and the driver future
    /// that owns its framed reader and writer.
    ///
    /// The caller owns and drives the returned future (for example through a
    /// `TaskTracker`); dropping it closes the socket and the request stream.
    pub fn split<S>(stream: S) -> (Self, impl Future<Output = ()> + Send + 'static)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE_CAPACITY);
        let (outgoing_tx, outgoing_rx) = mpsc::channel::<Bytes>(OUTGOING_QUEUE_CAPACITY);
        let driver = async move {
            let (read, write) = tokio::io::split(stream);
            let reader = FramedRead::new(read, JsonCodec::<WireMessage>::new());
            let mut writer = FramedWrite::new(write, JsonCodec::<()>::new());
            let mut outgoing_rx = outgoing_rx;
            let read_loop = read_loop(reader, requests_tx);
            tokio::pin!(read_loop);
            let reason = tokio::select! {
                reason = &mut read_loop => {
                    if reason == "client disconnected" {
                        drain_queued(&mut writer, &mut outgoing_rx).await;
                    }
                    reason
                }
                reason = write_loop(&mut writer, &mut outgoing_rx) => reason,
            };
            tracing::debug!(reason, "rpc server connection ended");
        };
        let connection = Self {
            requests,
            responder: Responder {
                outgoing: outgoing_tx.clone(),
            },
            events: EventSender {
                outgoing: outgoing_tx,
            },
        };
        (connection, driver)
    }

    /// Consumes the connection and returns `(requests, responder, events)`.
    #[must_use]
    pub fn into_parts(self) -> (mpsc::Receiver<IncomingRequest>, Responder, EventSender) {
        (self.requests, self.responder, self.events)
    }
}

async fn drain_queued<W>(
    writer: &mut FramedWrite<W, JsonCodec<()>>,
    outgoing_rx: &mut mpsc::Receiver<Bytes>,
) where
    W: AsyncWrite + Unpin,
{
    let deadline = Instant::now() + EOF_DRAIN_GRACE;
    loop {
        let Ok(Some(frame)) = timeout_at(deadline, outgoing_rx.recv()).await else {
            break;
        };
        if writer.send(frame).await.is_err() {
            break;
        }
    }
}

async fn read_loop<R>(
    mut reader: FramedRead<R, JsonCodec<WireMessage>>,
    requests_tx: mpsc::Sender<IncomingRequest>,
) -> &'static str
where
    R: AsyncRead + Unpin,
{
    loop {
        let Some(frame) = reader.next().await else {
            return "client disconnected";
        };
        let message = match frame {
            Ok(message) => message,
            Err(error) => {
                tracing::debug!(%error, "rpc server read failed");
                return "read failed";
            }
        };
        let request = match request_from_message(message) {
            Ok(request) => request,
            Err(error) => {
                tracing::debug!(%error, "rpc server read failed");
                return "unexpected client frame";
            }
        };
        if requests_tx.send(request).await.is_err() {
            return "request consumer dropped";
        }
    }
}

async fn write_loop<W>(
    writer: &mut FramedWrite<W, JsonCodec<()>>,
    outgoing_rx: &mut mpsc::Receiver<Bytes>,
) -> &'static str
where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = outgoing_rx.recv().await {
        if let Err(error) = writer.send(frame).await {
            tracing::debug!(%error, "rpc server write failed");
            return "write failed";
        }
    }
    "outgoing closed"
}

fn request_from_message(
    message: WireMessage,
) -> std::result::Result<IncomingRequest, &'static str> {
    match message {
        WireMessage::Request { id, request } => Ok(IncomingRequest { id, request }),
        WireMessage::Response { .. } | WireMessage::Event { .. } => Err("unexpected client frame"),
    }
}

/// Cloneable handle for sending RPC responses on a [`Connection`].
#[derive(Debug, Clone)]
pub struct Responder {
    outgoing: mpsc::Sender<Bytes>,
}

impl Responder {
    /// Sends a response frame (`Ok(Response)` or `Err(RpcError)`) for request
    /// `id`.
    ///
    /// An unencodable or oversized response is replaced with a small structured
    /// [`RpcError`] so one oversized reply never tears down the connection.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn reply(
        &self,
        id: u64,
        result: std::result::Result<Response, RpcError>,
    ) -> Result<()> {
        let _sent = self.reply_checked(id, result).await?;
        Ok(())
    }

    /// Sends a response like [`Self::reply`], reporting whether the original
    /// response was sent rather than replaced by an oversized-frame error.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] if the connection writer has already stopped.
    pub async fn reply_checked(
        &self,
        id: u64,
        result: std::result::Result<Response, RpcError>,
    ) -> Result<bool> {
        let (frame, sent) = response_frame(id, result)?;
        self.outgoing
            .send(frame)
            .await
            .map_err(|_closed| Error::Closed("client connection closed".into()))?;
        Ok(sent)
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

fn response_frame(
    id: u64,
    result: std::result::Result<Response, RpcError>,
) -> Result<(Bytes, bool)> {
    match encode_message(&WireMessage::Response { id, result }) {
        Ok(frame) => Ok((frame, true)),
        Err(error) => {
            let error = RpcError::internal(format!("response could not be sent: {error}"));
            let frame = encode_message(&WireMessage::Response {
                id,
                result: Err(error),
            })?;
            Ok((frame, false))
        }
    }
}

/// Cloneable handle for pushing asynchronous [`Event`]s over a [`Connection`].
#[derive(Debug, Clone)]
pub struct EventSender {
    outgoing: mpsc::Sender<Bytes>,
}

impl EventSender {
    /// Queues an event to be written to the client, awaiting backpressure if
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Protocol`] if the event cannot be encoded, or
    /// [`Error::Closed`] if the connection writer has already stopped.
    pub async fn send(&self, event: Event) -> Result<()> {
        let frame = encode_message(&WireMessage::Event { event })?;
        self.outgoing
            .send(frame)
            .await
            .map_err(|_closed| Error::Closed("client connection closed".into()))
    }

    /// Attempts to queue an event without awaiting.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Protocol`] if the event cannot be encoded,
    /// [`Error::Full`] if the writer queue is full, or [`Error::Closed`] if
    /// the writer is closed.
    pub fn try_send(&self, event: Event) -> Result<()> {
        let frame = encode_message(&WireMessage::Event { event })?;
        self.outgoing.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => Error::Full("client event queue is full"),
            mpsc::error::TrySendError::Closed(_) => {
                Error::Closed("client connection closed".into())
            }
        })
    }
}
