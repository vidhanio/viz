//! JSON-RPC and binary transfers on one WebSocket.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex, atomic::AtomicU64},
};

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::{Notify, Semaphore};
use tokio_tungstenite::tungstenite::Message;
use viz_protocol::{ContentResponse, decode_content_frame_offset, rpc::Response};

use crate::{
    Endpoint, Error, PeerIdentity, Result,
    protocol::{Hello, Method, Notification, StreamId, ThreadChange},
    transport::{self, Pending, RpcReply, Transport},
};

/// The receive pump never waits for subscription consumers.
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
    pub notifications: Notifications,
    /// The serving environment, from the upgrade response.
    pub hello: Hello,
    /// Whether the server shares this process's machine, so workspace paths in
    /// its replies name files on the local filesystem. False when either side
    /// lacks a machine identifier, since locality cannot then be established.
    pub same_host: bool,
}

/// Dropped notification identities.
#[derive(Debug, Default)]
pub struct NotificationGap {
    streams: HashSet<StreamId>,
    pub harnesses: bool,
}

impl NotificationGap {
    /// Records a dropped frame.
    ///
    /// Returns whether the gap exceeded its bound. The caller must then end
    /// this notification stream and reconnect so every subscription is rebuilt
    /// from a fresh baseline.
    fn record(&mut self, note: &Notification) -> bool {
        let Some(stream) = note_stream(note) else {
            self.harnesses = true;
            return false;
        };
        self.streams.insert(stream);
        self.streams.len() > NOTIFICATION_CAPACITY
    }

    /// Whether an update for this stream may have been dropped.
    #[must_use]
    pub fn affects(&self, stream: StreamId) -> bool {
        self.streams.contains(&stream)
    }

    /// Whether this queued update belongs to a subscription being replaced.
    fn discards(&self, note: &Notification) -> bool {
        note_stream(note).is_some_and(|stream| self.affects(stream))
    }

    /// Retires every subscription this gap invalidated. A stream ID identifies
    /// one subscription, so a caller that repairs the gap must choose a new
    /// one; notes still in flight for the lost subscription are not updates
    /// the caller can apply.
    fn retire(&self, retired: &mut HashSet<StreamId>) {
        retired.extend(self.streams.iter().copied());
    }
}

const fn note_stream(note: &Notification) -> Option<StreamId> {
    match note {
        Notification::WorkspaceDelta(delta) => Some(delta.stream),
        Notification::ThreadDelta(delta) => Some(delta.stream),
        Notification::GitDelta(delta) => Some(delta.stream),
        Notification::HarnessesChanged(_) => None,
    }
}

/// Whether a frame only advances its subscription's resume cursor.
const fn cursor_only(note: &Notification) -> bool {
    match note {
        Notification::WorkspaceDelta(delta) => delta.change.is_empty(),
        Notification::ThreadDelta(delta) => matches!(delta.change, ThreadChange::Cursor),
        Notification::GitDelta(_) | Notification::HarnessesChanged(_) => false,
    }
}

#[derive(Debug)]
pub enum NotificationEvent {
    Note(Notification),
    Lagged(NotificationGap),
}

/// Queued subscription updates for one connection.
///
/// A stream reported through [`NotificationEvent::Lagged`] is retired: its
/// notes are discarded from then on. Resubscribing requires a new stream ID,
/// because notes already in flight for the lost subscription cannot be
/// distinguished from a continuation of its sequence.
#[derive(Debug)]
pub struct Notifications {
    queue: Arc<NotificationQueue>,
}

impl Notifications {
    /// Reads the next notification or invalidation. The queue can lag while
    /// RPC replies continue to be routed independently.
    ///
    /// Returns `None` when the connection closes or when notification gap
    /// bookkeeping exceeds its bounds. In the latter case the caller must
    /// reconnect to rebuild every subscription; no partially valid
    /// notifications remain.
    pub async fn recv(&mut self) -> Option<NotificationEvent> {
        loop {
            let ready = self.queue.ready.notified();
            match self.poll() {
                QueuePoll::Event(event) => return Some(event),
                QueuePoll::Closed => return None,
                QueuePoll::Waiting => ready.await,
            }
        }
    }

    fn poll(&self) -> QueuePoll {
        let mut state = self.queue.lock();
        if state.reconnect {
            return QueuePoll::Closed;
        }
        if state.gap_pending() {
            return QueuePoll::Event(NotificationEvent::Lagged(std::mem::take(&mut state.gap)));
        }
        state.notes.pop_front().map_or_else(
            || {
                if state.closed {
                    QueuePoll::Closed
                } else {
                    QueuePoll::Waiting
                }
            },
            |note| QueuePoll::Event(NotificationEvent::Note(note)),
        )
    }
}

enum QueuePoll {
    Event(NotificationEvent),
    Waiting,
    Closed,
}

/// Everything admitted into the bounded notification queue.
#[derive(Debug, Default)]
struct QueueState {
    notes: VecDeque<Notification>,
    /// Streams a gap invalidated. Notes for them may still be in flight and
    /// must never be mistaken for a later subscription's sequence.
    retired: HashSet<StreamId>,
    gap: NotificationGap,
    closed: bool,
    /// Notification gap bookkeeping exceeded its bounds. Deliver no notes;
    /// the caller must reconnect and rebuild every subscription from fresh
    /// baselines.
    reconnect: bool,
}

impl QueueState {
    fn gap_pending(&self) -> bool {
        self.gap.harnesses || !self.gap.streams.is_empty()
    }

    fn retires(&self, note: &Notification) -> bool {
        note_stream(note).is_some_and(|stream| self.retired.contains(&stream))
    }

    fn require_reconnect(&mut self) {
        self.reconnect = true;
        self.notes.clear();
        self.retired.clear();
        self.gap = NotificationGap::default();
    }

    /// Advances the trailing queued cursor-only frame for this stream to this
    /// frame's sequence, preserving the queued frame's base so the receiver
    /// can skip directly to the newest resume position.
    ///
    /// Cursor-only frames do not change model state. Coalescing them after the
    /// last state-bearing frame for a stream keeps the queue bounded without
    /// dropping any state change or breaking sequence acceptance.
    fn coalesce_cursor(&mut self, note: &Notification) -> bool {
        if !cursor_only(note) {
            return false;
        }
        let Some(stream) = note_stream(note) else {
            return false;
        };
        let Some(queued) = self
            .notes
            .iter_mut()
            .rfind(|queued| note_stream(queued) == Some(stream))
        else {
            return false;
        };
        match (queued, note) {
            (Notification::WorkspaceDelta(queued), Notification::WorkspaceDelta(note))
                if queued.change.is_empty() && note.base == queued.seq && note.seq > queued.seq =>
            {
                queued.seq = note.seq;
            }
            (Notification::ThreadDelta(queued), Notification::ThreadDelta(note))
                if matches!(queued.change, ThreadChange::Cursor)
                    && note.base == queued.seq
                    && note.seq > queued.seq =>
            {
                queued.seq = note.seq;
            }
            _ => return false,
        }
        true
    }
}

#[derive(Debug)]
struct NotificationQueue {
    state: Mutex<QueueState>,
    ready: Notify,
    capacity: usize,
}

impl NotificationQueue {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState::default()),
            ready: Notify::new(),
            capacity,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct NotificationSender {
    queue: Arc<NotificationQueue>,
    /// Whether this connection accepts subscription notifications. Peers only
    /// carry replies, but their sender still closes the queue on disconnect.
    deliver: bool,
}

impl NotificationSender {
    fn push(&self, note: Notification) {
        let mut state = self.queue.lock();
        if state.closed || state.reconnect || state.retires(&note) {
            return;
        }
        if state.coalesce_cursor(&note) {
            return;
        }
        if state.notes.len() < self.queue.capacity {
            state.notes.push_back(note);
            drop(state);
            self.queue.ready.notify_one();
            return;
        }
        // The queue is full. Remember which subscriptions lost a frame and
        // purge already-queued frames for them atomically with admission, so
        // the surviving stream keeps its FIFO order and bounded storage.
        if state.gap.record(&note) {
            // A distinct-stream gap cannot be represented without retaining
            // every stream ID. End the notification stream instead of silently
            // dropping updates; the connection-level reconnect rebuilds every
            // active subscription from fresh baselines.
            state.require_reconnect();
            drop(state);
            self.queue.ready.notify_one();
            return;
        }
        {
            let QueueState {
                notes,
                retired,
                gap,
                closed: _,
                reconnect: _,
            } = &mut *state;
            gap.retire(retired);
            notes.retain(|note| !gap.discards(note));
        }
        // A sequence of small gaps can accumulate every distinct stream it
        // retires. Bound that bookkeeping too; once it cannot be represented,
        // reconnect and rebuild instead of growing state for the connection's
        // lifetime.
        if state.retired.len() > NOTIFICATION_CAPACITY {
            state.require_reconnect();
        }
        drop(state);
        self.queue.ready.notify_one();
    }
}

impl Drop for NotificationSender {
    fn drop(&mut self) {
        self.queue.lock().closed = true;
        self.queue.ready.notify_one();
    }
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
        let queue = NotificationQueue::new(NOTIFICATION_CAPACITY);
        let notifications = Notifications {
            queue: Arc::clone(&queue),
        };
        let notify_tx = NotificationSender {
            queue,
            deliver: peer.is_none(),
        };
        let (transport, hello) =
            Transport::connect(endpoint, environment, peer, move |message, pending| {
                dispatch(message, pending, &notify_tx)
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
    notifications: &NotificationSender,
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
    } else if notifications.deliver && value.get("method").is_some() {
        match serde_json::from_value(value) {
            Ok(notification) => notifications.push(notification),
            Err(error) => tracing::debug!(
                error = &error as &dyn std::error::Error,
                "ignoring unknown notification"
            ),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use viz_protocol::{Delta, ThreadChange, WorkspaceChange};

    use super::*;

    fn note(stream: u64, seq: u64) -> Notification {
        Notification::ThreadDelta(Delta {
            stream: StreamId(stream),
            base: seq - 1,
            seq,
            change: ThreadChange::Reset,
        })
    }

    fn thread_cursor(stream: u64, base: u64, seq: u64) -> Notification {
        Notification::ThreadDelta(Delta {
            stream: StreamId(stream),
            base,
            seq,
            change: ThreadChange::Cursor,
        })
    }

    fn workspace_cursor(stream: u64, base: u64, seq: u64) -> Notification {
        Notification::WorkspaceDelta(Delta {
            stream: StreamId(stream),
            base,
            seq,
            change: Vec::new(),
        })
    }

    fn workspace_change(stream: u64, base: u64, seq: u64) -> Notification {
        Notification::WorkspaceDelta(Delta {
            stream: StreamId(stream),
            base,
            seq,
            change: vec![WorkspaceChange::Resync],
        })
    }

    fn queue(capacity: usize) -> (Arc<NotificationQueue>, Notifications, NotificationSender) {
        let queue = NotificationQueue::new(capacity);
        (
            Arc::clone(&queue),
            Notifications {
                queue: Arc::clone(&queue),
            },
            NotificationSender {
                queue,
                deliver: true,
            },
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gap_discards_only_queued_updates_for_lost_streams() {
        let (_queue, mut notifications, sender) = queue(4);
        for (stream, seq) in [(1, 1), (2, 1), (1, 2), (2, 2)] {
            sender.push(note(stream, seq));
        }
        // The queue is full; admitting this frame records a gap for stream 1
        // and purges the frames already queued for it.
        sender.push(note(1, 3));
        // Retired traffic is rejected immediately instead of refilling the
        // queue while the consumer recovers.
        sender.push(note(1, 4));
        sender.push(note(2, 3));

        let Some(NotificationEvent::Lagged(gap)) = notifications.recv().await else {
            panic!("expected a lag marker");
        };
        assert!(gap.affects(StreamId(1)));
        assert!(!gap.affects(StreamId(2)));

        for seq in [1, 2, 3] {
            let Some(NotificationEvent::Note(Notification::ThreadDelta(delta))) =
                notifications.recv().await
            else {
                panic!("expected the preserved update for stream 2");
            };
            assert_eq!((delta.stream, delta.seq), (StreamId(2), seq));
        }
        drop(sender);
        assert!(notifications.recv().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retired_traffic_does_not_displace_a_replacement_preview() {
        let (_queue, mut notifications, sender) = queue(2);
        sender.push(note(1, 1));
        sender.push(note(2, 1));
        // Overflow a third subscription, then keep sending retired stream 1
        // traffic and a replacement stream 3 preview before the consumer reads.
        sender.push(note(1, 2));
        for seq in 3..10 {
            sender.push(note(1, seq));
        }
        sender.push(note(3, 1));

        let Some(NotificationEvent::Lagged(gap)) = notifications.recv().await else {
            panic!("expected a lag marker");
        };
        assert!(gap.affects(StreamId(1)));

        let mut streams = Vec::new();
        while let Some(event) = notifications.recv().await {
            let NotificationEvent::Note(Notification::ThreadDelta(delta)) = event else {
                panic!("a second gap displaced the replacement preview");
            };
            streams.push(delta.stream);
            if delta.stream == StreamId(3) {
                break;
            }
        }
        assert_eq!(streams, [StreamId(2), StreamId(3)]);
        drop(sender);
        assert!(notifications.recv().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cursor_only_frames_coalesce_without_filling_the_queue() {
        let (_queue, mut notifications, sender) = queue(2);
        // Two idle watches advance together. Without coalescing, the second
        // pair overflows this queue even though neither frame changes state.
        for seq in 1..=600 {
            sender.push(thread_cursor(1, seq - 1, seq));
            sender.push(workspace_cursor(2, seq - 1, seq));
        }

        let Some(NotificationEvent::Note(Notification::ThreadDelta(thread))) =
            notifications.recv().await
        else {
            panic!("expected the coalesced thread cursor");
        };
        assert_eq!(
            (thread.stream, thread.base, thread.seq),
            (StreamId(1), 0, 600)
        );
        assert_eq!(thread.change, ThreadChange::Cursor);

        let Some(NotificationEvent::Note(Notification::WorkspaceDelta(workspace))) =
            notifications.recv().await
        else {
            panic!("expected the coalesced workspace cursor");
        };
        assert_eq!(
            (workspace.stream, workspace.base, workspace.seq),
            (StreamId(2), 0, 600)
        );
        assert_eq!(workspace.change, Vec::new());

        drop(sender);
        assert!(notifications.recv().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cursor_only_frames_do_not_coalesce_across_state_or_gaps() {
        let (_queue, mut notifications, sender) = queue(8);
        sender.push(thread_cursor(1, 0, 1));
        sender.push(note(1, 2));
        sender.push(thread_cursor(1, 2, 3));
        // Only the trailing cursor can advance: the reset frame still has to
        // arrive at its own sequence before the cursor skips to four.
        sender.push(thread_cursor(1, 3, 4));
        sender.push(thread_cursor(1, 5, 6));
        drop(sender);

        let mut deltas = Vec::new();
        while let Some(event) = notifications.recv().await {
            let NotificationEvent::Note(Notification::ThreadDelta(delta)) = event else {
                panic!("expected a thread delta");
            };
            deltas.push((delta.base, delta.seq, delta.change));
        }
        assert_eq!(
            deltas,
            [
                (0, 1, ThreadChange::Cursor),
                (1, 2, ThreadChange::Reset),
                (2, 4, ThreadChange::Cursor),
                (5, 6, ThreadChange::Cursor),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workspace_cursors_do_not_coalesce_across_state() {
        let (_queue, mut notifications, sender) = queue(8);
        sender.push(workspace_cursor(1, 0, 1));
        sender.push(workspace_change(1, 1, 2));
        sender.push(workspace_cursor(1, 2, 3));
        sender.push(workspace_cursor(1, 3, 4));
        drop(sender);

        let mut deltas = Vec::new();
        while let Some(event) = notifications.recv().await {
            let NotificationEvent::Note(Notification::WorkspaceDelta(delta)) = event else {
                panic!("expected a workspace delta");
            };
            deltas.push((delta.base, delta.seq, delta.change));
        }
        assert_eq!(
            deltas,
            [
                (0, 1, Vec::new()),
                (1, 2, vec![WorkspaceChange::Resync]),
                (2, 4, Vec::new()),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accumulated_retired_streams_end_the_notification_stream() {
        let (_queue, mut notifications, sender) = queue(1);
        sender.push(note(1, 1));
        for stream in 2..=NOTIFICATION_CAPACITY as u64 {
            sender.push(note(stream, 1));
        }
        let Some(NotificationEvent::Lagged(gap)) = notifications.recv().await else {
            panic!("expected a lag marker");
        };
        assert!(!gap.affects(StreamId(1)));

        // The first gap retired 1023 distinct streams but preserved stream 1.
        // Two more distinct streams exceed the same retirement bound even
        // though each individual gap is small.
        sender.push(note(NOTIFICATION_CAPACITY as u64 + 1, 1));
        sender.push(note(NOTIFICATION_CAPACITY as u64 + 2, 1));
        assert!(notifications.recv().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn too_many_distinct_gaps_end_the_notification_stream() {
        let (_queue, mut notifications, sender) = queue(1);
        sender.push(note(1, 1));
        for stream in 2..=(NOTIFICATION_CAPACITY as u64 + 2) {
            sender.push(note(stream, 1));
        }
        // The bounded gap identity set cannot describe every lost stream, so
        // the queue closes rather than silently admitting late traffic.
        assert!(notifications.recv().await.is_none());
        sender.push(note(1, 2));
        assert!(notifications.recv().await.is_none());
    }
}
