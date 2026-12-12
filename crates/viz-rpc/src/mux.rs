//! Many logical sessions over one byte stream: a peer link.
//!
//! The side that dialed opens sessions and the other side accepts them. A
//! session is a byte stream of its own, handed out as one end of an
//! in-memory duplex, so whatever speaks over a socket speaks over a session
//! unchanged, handshake first. Frames on the link name their session.
//!
//! Every bound is per session or per link, never shared across sessions'
//! progress: a link holds at most [`MAX_SESSIONS`], and a session whose
//! reader falls [`SESSION_QUEUE`] chunks behind is closed rather than left
//! to stall the link for the others. Closing is whole: either side ending a
//! session ends it for both. When the link ends, so does every session.

use std::{collections::HashMap, io};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream},
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};

use crate::frame::{Frames, write_frame};

/// The most sessions one link carries at once.
pub const MAX_SESSIONS: usize = 64;
/// Chunks of a session's incoming bytes held for its reader.
pub const SESSION_QUEUE: usize = 64;
/// The most bytes one data frame carries.
const CHUNK: usize = 64 * 1024;
/// Bytes buffered inside each session's duplex.
const DUPLEX: usize = 256 * 1024;
/// Frames queued for the link's writer.
const OUTGOING: usize = 64;
/// Accepted sessions not yet taken by the acceptor.
const INCOMING: usize = 16;

/// A session's number on its link, chosen by the side that dialed.
type SessionId = u32;

/// One frame on the link.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Open(SessionId),
    Data(SessionId, Vec<u8>),
    Close(SessionId),
}

impl Frame {
    const CLOSE: u8 = 2;
    const DATA: u8 = 1;
    const OPEN: u8 = 0;

    fn encode(&self) -> Vec<u8> {
        let (tag, session, data) = match self {
            Self::Open(session) => (Self::OPEN, session, &[][..]),
            Self::Data(session, data) => (Self::DATA, session, data.as_slice()),
            Self::Close(session) => (Self::CLOSE, session, &[][..]),
        };
        let mut bytes = Vec::with_capacity(5 + data.len());
        bytes.push(tag);
        bytes.extend_from_slice(&session.to_be_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn decode(mut bytes: Vec<u8>) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "a malformed link frame");
        let header: [u8; 5] = bytes
            .get(..5)
            .and_then(|header| header.try_into().ok())
            .ok_or_else(invalid)?;
        let [tag, session @ ..] = header;
        let session = SessionId::from_be_bytes(session);
        match tag {
            Self::OPEN if bytes.len() == 5 => Ok(Self::Open(session)),
            Self::DATA => Ok(Self::Data(session, bytes.split_off(5))),
            Self::CLOSE if bytes.len() == 5 => Ok(Self::Close(session)),
            _ => Err(invalid()),
        }
    }
}

/// Opens sessions on a link. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Link {
    control: mpsc::UnboundedSender<Control>,
    ended: watch::Receiver<Option<String>>,
}

/// Sessions the far side opened on a link, in order.
#[derive(Debug)]
pub struct Incoming {
    sessions: mpsc::Receiver<DuplexStream>,
}

impl Incoming {
    /// The next session the far side opened; `None` once the link ended.
    pub async fn next(&mut self) -> Option<DuplexStream> {
        self.sessions.recv().await
    }
}

/// Why a session could not be opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    #[error("the link ended: {0}")]
    Ended(String),
    #[error("the link already carries {MAX_SESSIONS} sessions")]
    Full,
}

enum Control {
    Open(oneshot::Sender<Result<DuplexStream, OpenError>>),
    /// A session's local end stopped: its reader hit EOF or failed.
    Ended(SessionId),
}

impl Link {
    /// Runs a link over `stream`: the returned [`Link`] opens sessions and
    /// [`Incoming`] yields those the far side opens. The side that dialed
    /// opens; the other accepts.
    pub fn start<S>(stream: S) -> (Self, Incoming)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (read, write) = tokio::io::split(stream);
        let (control, controls) = mpsc::unbounded_channel();
        let (outgoing, frames) = mpsc::channel(OUTGOING);
        let (accepted, sessions) = mpsc::channel(INCOMING);
        let (ended, watched) = watch::channel(None);
        let actor = Actor {
            frames: Frames::new(read),
            outgoing,
            controls,
            control: control.clone(),
            accepted,
            sessions: HashMap::new(),
            pumps: JoinSet::new(),
            next: 0,
        };
        tokio::spawn(async move {
            let reason = actor.run(write, frames).await;
            ended.send_replace(Some(reason));
        });
        (
            Self {
                control,
                ended: watched,
            },
            Incoming { sessions },
        )
    }

    /// Opens a session to the far side.
    ///
    /// # Errors
    ///
    /// Returns why the link cannot carry another session.
    pub async fn open(&self) -> Result<DuplexStream, OpenError> {
        let (reply, opened) = oneshot::channel();
        if self.control.send(Control::Open(reply)).is_err() {
            return Err(OpenError::Ended(self.end_reason()));
        }
        opened
            .await
            .unwrap_or_else(|_dropped| Err(OpenError::Ended(self.end_reason())))
    }

    /// Why the link ended, once it has.
    #[must_use]
    pub fn ended(&self) -> Option<String> {
        self.ended.borrow().clone()
    }

    /// Waits until the link ends, and says why.
    pub async fn closed(&self) -> String {
        let mut ended = self.ended.clone();
        match ended.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap_or_default(),
            Err(_gone) => "the link stopped".to_owned(),
        }
    }

    fn end_reason(&self) -> String {
        self.ended()
            .unwrap_or_else(|| "the link stopped".to_owned())
    }
}

/// A live session: where its incoming bytes go, and the task carrying its
/// outgoing ones.
struct Session {
    incoming: mpsc::Sender<Vec<u8>>,
    outgoing: AbortHandle,
}

/// Owns the link's read half and its sessions.
struct Actor<R> {
    frames: Frames<R>,
    outgoing: mpsc::Sender<Frame>,
    controls: mpsc::UnboundedReceiver<Control>,
    /// Handed to each session's outgoing pump to report its end.
    control: mpsc::UnboundedSender<Control>,
    accepted: mpsc::Sender<DuplexStream>,
    sessions: HashMap<SessionId, Session>,
    pumps: JoinSet<()>,
    next: SessionId,
}

impl<R: AsyncRead + Unpin + Send + 'static> Actor<R> {
    /// Carries the link until it ends, and says why.
    async fn run<W>(mut self, write: W, frames: mpsc::Receiver<Frame>) -> String
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut writer = tokio::spawn(write_link(write, frames));
        loop {
            tokio::select! {
                read = self.frames.next() => match read {
                    Ok(Some(bytes)) => match Frame::decode(bytes) {
                        Ok(frame) => self.receive(frame).await,
                        Err(error) => return format!("reading the link: {error}"),
                    },
                    Ok(None) => return "the far side closed the link".to_owned(),
                    Err(error) => return format!("reading the link: {error}"),
                },
                Some(control) = self.controls.recv() => match control {
                    Control::Open(reply) => {
                        let opened = self.open().await;
                        if reply.send(opened).is_err() {
                            tracing::debug!("a session opened after its opener left");
                        }
                    }
                    Control::Ended(session) => self.close(session).await,
                },
                written = &mut writer => {
                    return match written {
                        Ok(Ok(())) => "the link's writer stopped".to_owned(),
                        Ok(Err(error)) => format!("writing the link: {error}"),
                        Err(error) => format!("the link's writer failed: {error}"),
                    };
                }
                Some(_) = self.pumps.join_next() => {}
            }
        }
    }

    async fn receive(&mut self, frame: Frame) {
        match frame {
            Frame::Open(session) => {
                if self.sessions.len() >= MAX_SESSIONS || self.sessions.contains_key(&session) {
                    send(&self.outgoing, Frame::Close(session)).await;
                    return;
                }
                let theirs = self.attach(session);
                if self.accepted.try_send(theirs).is_err() {
                    self.close(session).await;
                }
            }
            Frame::Data(session, bytes) => {
                let Some(live) = self.sessions.get(&session) else {
                    return;
                };
                if live.incoming.try_send(bytes).is_err() {
                    tracing::debug!(session, "a session's reader fell behind; closing it");
                    self.close(session).await;
                }
            }
            Frame::Close(session) => {
                if let Some(ended) = self.sessions.remove(&session) {
                    ended.outgoing.abort();
                }
            }
        }
    }

    async fn open(&mut self) -> Result<DuplexStream, OpenError> {
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(OpenError::Full);
        }
        let session = self.next;
        self.next = self.next.wrapping_add(1);
        send(&self.outgoing, Frame::Open(session)).await;
        Ok(self.attach(session))
    }

    /// Starts carrying `session`, returning the end its user holds.
    fn attach(&mut self, session: SessionId) -> DuplexStream {
        let (ours, theirs) = tokio::io::duplex(DUPLEX);
        let (read, write) = tokio::io::split(ours);
        let (incoming, queued) = mpsc::channel(SESSION_QUEUE);
        self.pumps.spawn(deliver(write, queued));
        let outgoing = self.pumps.spawn(carry(
            session,
            read,
            self.outgoing.clone(),
            self.control.clone(),
        ));
        self.sessions
            .insert(session, Session { incoming, outgoing });
        theirs
    }

    /// Ends `session` on both sides, if it is still live.
    async fn close(&mut self, session: SessionId) {
        if let Some(ended) = self.sessions.remove(&session) {
            ended.outgoing.abort();
            send(&self.outgoing, Frame::Close(session)).await;
        }
    }
}

/// Queues `frame` for the link's writer.
async fn send(outgoing: &mpsc::Sender<Frame>, frame: Frame) {
    if outgoing.send(frame).await.is_err() {
        tracing::debug!("a link frame after its writer stopped");
    }
}

/// Writes queued frames to the link until the queue closes.
async fn write_link<W: AsyncWrite + Unpin>(
    mut write: W,
    mut frames: mpsc::Receiver<Frame>,
) -> io::Result<()> {
    while let Some(frame) = frames.recv().await {
        write_frame(&mut write, &frame.encode()).await?;
    }
    Ok(())
}

/// Writes a session's incoming bytes to its user, then ends its stream.
async fn deliver<W: AsyncWrite + Unpin>(mut write: W, mut queued: mpsc::Receiver<Vec<u8>>) {
    while let Some(bytes) = queued.recv().await {
        if write.write_all(&bytes).await.is_err() {
            return;
        }
    }
    if let Err(error) = write.shutdown().await {
        tracing::debug!(%error, "ending a session's stream");
    }
}

/// Sends what a session's user writes over the link, then reports its end.
async fn carry<R: AsyncRead + Unpin>(
    session: SessionId,
    mut read: R,
    outgoing: mpsc::Sender<Frame>,
    control: mpsc::UnboundedSender<Control>,
) {
    let mut buffer = vec![0; CHUNK];
    loop {
        match read.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let data = buffer.get(..read).unwrap_or_default().to_vec();
                if outgoing.send(Frame::Data(session, data)).await.is_err() {
                    break;
                }
            }
        }
    }
    if control.send(Control::Ended(session)).is_err() {
        tracing::debug!(session, "a session ended after its link");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{Frame, Link};

    proptest! {
        // Each case runs a link; a stalled case waits out its timeout, so
        // shrinking one is kept short.
        #![proptest_config(ProptestConfig { cases: 24, max_shrink_iters: 8, ..ProptestConfig::default() })]

        /// Frames read back as written.
        #[test]
        fn frames_round_trip(session: u32, data: Vec<u8>, kind in 0..3_u8) {
            let frame = match kind {
                0 => Frame::Open(session),
                1 => Frame::Data(session, data),
                _ => Frame::Close(session),
            };
            prop_assert_eq!(Frame::decode(frame.encode()).expect("decodes"), frame);
        }

        /// Sessions written to concurrently, each over several data frames,
        /// arrive whole, in order and apart from one another, both ways.
        #[test]
        fn sessions_carry_their_own_bytes(
            messages in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..150_000), 1..5),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let carried = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), async {
                let (near, far) = tokio::io::duplex(4096);
                let (link, _ignored) = Link::start(near);
                let (_unused, mut incoming) = Link::start(far);
                let mut sent = Vec::new();
                for message in &messages {
                    let mut opened = link.open().await.expect("open a session");
                    let message = message.clone();
                    sent.push(tokio::spawn(async move {
                        opened.write_all(&message).await.expect("write");
                        let mut echoed = vec![0; message.len()];
                        opened.read_exact(&mut echoed).await.expect("read the echo");
                        echoed
                    }));
                }
                for _ in &messages {
                    let mut accepted = incoming.next().await.expect("a session");
                    tokio::spawn(async move {
                        let (mut read, mut write) = tokio::io::split(&mut accepted);
                        tokio::io::copy(&mut read, &mut write).await.expect("echo");
                    });
                }
                for (task, message) in sent.into_iter().zip(&messages) {
                    let echoed = task.await.expect("the session finished");
                    assert!(echoed == *message, "a session's bytes came back changed");
                }
            }).await });
            prop_assert!(carried.is_ok(), "the sessions stalled");
        }
    }
}
