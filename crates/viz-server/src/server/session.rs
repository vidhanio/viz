//! Scoped WebSocket pumps for local sessions and both legs of a proxy.

use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    sync::{Notify, mpsc},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tokio_util::sync::CancellationToken;
use viz_client::{SOCKET_IDLE_TIMEOUT, SOCKET_PING_INTERVAL, SOCKET_WRITE_TIMEOUT};

const INCOMING_FRAME_CAPACITY: usize = 64;
const OUTGOING_FRAME_CAPACITY: usize = 32;
const OUTGOING_BULK_CAPACITY: usize = 8;
pub(super) const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn send_hello<S, M>(
    socket: &mut S,
    message: M,
    stop: &CancellationToken,
) -> Result<()>
where
    S: Sink<M> + Unpin,
    S::Error: Into<anyhow::Error>,
{
    tokio::select! {
        () = stop.cancelled() => anyhow::bail!("server stopped during hello"),
        result = timeout(SOCKET_WRITE_TIMEOUT, socket.send(message)) => {
            result?.map_err(Into::into)
        }
    }
}

pub(super) struct Incoming {
    pub(super) control: mpsc::Receiver<Utf8Bytes>,
    pub(super) content: mpsc::Receiver<Bytes>,
}

pub(super) async fn run(
    socket: WebSocket,
    stop: &CancellationToken,
    process: impl AsyncFnOnce(Incoming, mpsc::Sender<Message>, mpsc::Sender<Message>) -> Result<()>,
) -> Result<()> {
    let (write, read) = socket.split();
    run_split(
        write,
        read,
        || Message::Ping(bytes::Bytes::new()),
        stop,
        process,
    )
    .await
}

/// The first completed branch drops the other branches, including in-progress
/// writes and bounded queue admissions. Dropping the owner does the same.
pub(super) async fn run_split<S, M, R>(
    write: S,
    read: R,
    ping: impl Fn() -> M,
    stop: &CancellationToken,
    process: impl AsyncFnOnce(Incoming, mpsc::Sender<M>, mpsc::Sender<M>) -> Result<()>,
) -> Result<()>
where
    S: Sink<M> + Unpin,
    S::Error: Into<anyhow::Error>,
    R: Stream + Unpin,
    R::Item: IntoFrame,
{
    let (incoming, control) = mpsc::channel(INCOMING_FRAME_CAPACITY);
    let (binary, content_frames) = mpsc::channel(INCOMING_FRAME_CAPACITY);
    let (outgoing, messages) = mpsc::channel(OUTGOING_FRAME_CAPACITY);
    let (content, chunks) = mpsc::channel(OUTGOING_BULK_CAPACITY);
    let flush = Notify::new();
    tokio::select! {
        () = stop.cancelled() => Ok(()),
        result = read_frames(read, incoming, binary, &flush) => result,
        result = write_frames(write, messages, chunks, ping, &flush) => result,
        result = process(Incoming { control, content: content_frames }, outgoing, content) => result,
    }
}

pub(super) trait IntoFrame {
    fn into_frame(self) -> Result<Message>;
}

impl IntoFrame for Result<Message, axum::Error> {
    fn into_frame(self) -> Result<Message> {
        Ok(self?)
    }
}

impl IntoFrame
    for Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>
{
    fn into_frame(self) -> Result<Message> {
        use tokio_tungstenite::tungstenite::Message as PeerFrame;
        Ok(match self? {
            PeerFrame::Text(text) => Message::Text(text.as_str().into()),
            PeerFrame::Binary(bytes) => Message::Binary(bytes),
            PeerFrame::Close(_) => Message::Close(None),
            PeerFrame::Ping(bytes) => Message::Ping(bytes),
            PeerFrame::Pong(bytes) => Message::Pong(bytes),
            PeerFrame::Frame(_) => anyhow::bail!("unexpected raw peer frame"),
        })
    }
}

async fn read_frames<R>(
    mut read: R,
    incoming: mpsc::Sender<Utf8Bytes>,
    binary: mpsc::Sender<Bytes>,
    flush: &Notify,
) -> Result<()>
where
    R: Stream + Unpin,
    R::Item: IntoFrame,
{
    while let Some(frame) = timeout(SOCKET_IDLE_TIMEOUT, read.next())
        .await
        .context("WebSocket receive deadline elapsed")?
    {
        match frame.into_frame()? {
            Message::Close(_) => break,
            Message::Ping(_) => flush.notify_one(),
            Message::Pong(_) => {}
            Message::Text(text) => incoming
                .try_send(text)
                .context("RPC input queue full or closed")?,
            Message::Binary(bytes) => binary
                .try_send(bytes)
                .context("content input queue full or closed")?,
        }
    }
    Ok(())
}

async fn write_frames<S, M>(
    mut write: S,
    mut messages: mpsc::Receiver<M>,
    mut chunks: mpsc::Receiver<M>,
    ping: impl Fn() -> M,
    flush: &Notify,
) -> Result<()>
where
    S: Sink<M> + Unpin,
    S::Error: Into<anyhow::Error>,
{
    let mut timer = interval_at(Instant::now() + SOCKET_PING_INTERVAL, SOCKET_PING_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let frame = tokio::select! {
            biased;
            _ = timer.tick() => Some(ping()),
            () = flush.notified() => None,
            frame = messages.recv() => {
                let Some(frame) = frame else { return Ok(()); };
                Some(frame)
            }
            frame = chunks.recv() => {
                let Some(frame) = frame else { return Ok(()); };
                Some(frame)
            }
        };
        timeout(SOCKET_WRITE_TIMEOUT, async {
            match frame {
                Some(frame) => write.send(frame).await,
                None => write.flush().await,
            }
        })
        .await
        .context("WebSocket write deadline elapsed")?
        .map_err(Into::into)?;
    }
}
