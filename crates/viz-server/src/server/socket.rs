//! Client sessions, incremental watches, and their writer.

use std::{
    collections::{HashMap, VecDeque},
    future::ready,
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{BufReader, ReadHalf, WriteHalf},
    sync::{broadcast, mpsc},
    task::{AbortHandle, JoinSet},
};
use tokio_stream::{StreamExt as _, StreamMap, wrappers::BroadcastStream};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    Delta, DirectoryPage, Empty, Encoded, GitObservation, HarnessList, Notification, Snapshot,
    ThreadChange, ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGeneration, WatchGit,
    WatchWorkspace, WorkspaceChange, limits,
    rpc::{RequestFrame, ServerFrame},
};

use super::{Server, SessionError, Stream};
use crate::{
    error::Error,
    rpc::{CallCtx, HandleOnConnection, Route, route, unknown},
    wire::{ThreadId, encode_reply, rpc_error},
    workspace::{
        Change, WatchLease,
        broadcast::{BindingChange, PAGE_BYTES, RecordChange},
    },
};

type Result<T, E = SessionError> = std::result::Result<T, E>;

const MAX_SERVICE_REQUESTS: usize = 32;
const MAX_THREAD_WATCHES: usize = 32;
const MAX_CHECKOUT_WATCHES: usize = 32;
/// Replies buffered for the writer; covers every accepted service call plus
/// inline responses. A slower client is closed rather than parking a producer.
const REPLY_QUEUE: usize = MAX_SERVICE_REQUESTS * 2;
/// Notifications buffered for the writer. A slow reader gets a generous burst
/// before the connection closes.
const NOTIFICATION_QUEUE: usize = 1024;
/// One deadline covers accepted work and the final reply drain after EOF.
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// A notification whose thread and workspace changes were encoded once, at
/// commit.
type CommittedNotification = Notification<Encoded<ThreadChange>, Encoded<WorkspaceChange>>;

/// Encodes a notification frame.
fn notification_frame<N: serde::Serialize>(note: &N) -> Result<Vec<u8>> {
    viz_protocol::encode(&ServerFrame::Notification(note)).map_err(SessionError::Encode)
}

/// The bounded queue owned by one connection's writer.
#[derive(Clone)]
struct Wire {
    frames: mpsc::Sender<Vec<u8>>,
    /// Wakes the session when a bounded queue overflows.
    closed: CancellationToken,
}

impl Wire {
    /// Queues a reply without waiting for a stalled writer.
    fn reply(&self, frame: Vec<u8>) -> Result<()> {
        self.enqueue(frame, "reply")
    }

    /// Queues a notification without waiting for a stalled writer.
    fn note(&self, frame: Vec<u8>) -> Result<()> {
        self.enqueue(frame, "notification")
    }

    /// Reserves reply capacity before a call is accepted.
    fn reserve_reply(&self) -> Result<mpsc::OwnedPermit<Vec<u8>>> {
        self.frames.clone().try_reserve_owned().map_err(|error| {
            tracing::debug!(%error, "the connection's reply queue closed");
            self.closed.cancel();
            SessionError::Closed
        })
    }

    /// Tries the bounded queue, closing the connection when it is full.
    fn enqueue(&self, frame: Vec<u8>, kind: &str) -> Result<()> {
        match self.frames.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!(kind, "closing a connection whose writer queue is full");
                self.closed.cancel();
                Err(SessionError::Closed)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.closed.cancel();
                Err(SessionError::Closed)
            }
        }
    }

    fn send_note(&self, note: &Notification) -> Result<()> {
        self.note(notification_frame(note)?)
    }

    fn send_response(&self, id: u64, result: std::result::Result<Vec<u8>, Error>) -> Result<()> {
        self.reply(response_frame(id, result)?)
    }
}

struct WatchCursor {
    stream: WatchGeneration,
    seq: u64,
}

struct ThreadWatch {
    cursor: WatchCursor,
    _lease: WatchLease,
}

struct DirectoryPages {
    stream: WatchGeneration,
    seq: u64,
    updates: broadcast::Receiver<Change>,
    remaining: VecDeque<(usize, WorkspaceChange)>,
}

impl DirectoryPages {
    fn page(&mut self) -> Vec<WorkspaceChange> {
        let mut bytes = 0;
        let mut result = Vec::new();
        while let Some((size, _)) = self.remaining.front() {
            if !result.is_empty() && bytes + size + 1 > limits::FIRST_PAGE_WIRE_BYTES {
                break;
            }
            bytes += size + 1;
            if let Some((_, change)) = self.remaining.pop_front() {
                result.push(change);
            }
        }
        result
    }
}

/// Serves one local client until it disconnects, writes fail, or the server
/// stops.
pub(super) async fn local_session(
    stream: BufReader<Stream>,
    server: Arc<Server>,
    ctx: CallCtx,
) -> Result<()> {
    let (read, write) = tokio::io::split(stream);
    let (frames, outgoing) = mpsc::channel(REPLY_QUEUE + NOTIFICATION_QUEUE);
    let wire = Wire {
        frames,
        closed: CancellationToken::new(),
    };
    let writer = tokio::spawn(write_frames(write, outgoing));
    session(read, &server, &ctx, wire, writer).await
}

/// One FIFO preserves the order of baseline replies and subsequent
/// notifications.
async fn write_frames(
    mut write: WriteHalf<BufReader<Stream>>,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
) -> std::io::Result<()> {
    while let Some(frame) = outgoing.recv().await {
        viz_rpc::write_frame(&mut write, &frame).await?;
    }
    Ok(())
}

/// Serves requests until the client closes stdin or the connection ends.
///
/// The writer task is scoped here: on a clean EOF it gets one deadline to
/// finish replies for accepted requests, then the session aborts it.
/// Per-connection state that survives across requests.
struct SessionState {
    subscriptions: Subscriptions,
    checkout: CheckoutWatches,
    jobs: JoinSet<Result<()>>,
    git_jobs: JoinSet<()>,
}

impl SessionState {
    fn new(server: &Arc<Server>) -> Self {
        Self {
            subscriptions: Subscriptions::new(Arc::clone(server)),
            checkout: CheckoutWatches::new(Arc::clone(server)),
            jobs: JoinSet::new(),
            git_jobs: JoinSet::new(),
        }
    }

    /// Handles one request frame. A frame that is not a request ends the
    /// session: it carries no id to answer.
    async fn dispatch(
        &mut self,
        frame: &[u8],
        server: &Arc<Server>,
        ctx: &CallCtx,
        wire: &Wire,
    ) -> Result<()> {
        let request = viz_protocol::decode::<RequestFrame>(frame).map_err(SessionError::Frame)?;
        let id = request.id;
        match route(&request.method) {
            Some(Route::Subscription(call)) => {
                let result = server
                    .unless_stopping(call(&mut self.subscriptions, ctx, &request.params.0))
                    .await;
                let ok = result.is_ok();
                wire.send_response(id, result)?;
                if ok && self.subscriptions.take_harness_push() {
                    let harnesses = server.workspace.list_harnesses();
                    wire.send_note(&Notification::HarnessesChanged(HarnessList { harnesses }))?;
                }
            }
            Some(Route::Checkout(call)) => {
                let result = server
                    .unless_stopping(call(&mut self.checkout, ctx, &request.params.0))
                    .await;
                wire.send_response(id, result)?;
                self.start_git_watch(server, wire);
            }
            Some(Route::Service(..)) if self.jobs.len() >= MAX_SERVICE_REQUESTS => {
                wire.send_response(id, Err(Error::unavailable("too many requests in flight")))?;
            }
            Some(Route::Service(call)) => {
                let pending = PendingCall::accept(wire, request, call)?;
                let server = Arc::clone(server);
                let ctx = ctx.clone();
                self.jobs
                    .spawn(async move { client_call(&server, &ctx, pending).await });
            }
            None => {
                let error = unknown(&request.method);
                wire.send_response(id, Err(error))?;
            }
        }
        Ok(())
    }

    /// Starts the watcher requested by the checkout call just handled.
    fn start_git_watch(&mut self, server: &Arc<Server>, wire: &Wire) {
        let Some(job) = self.checkout.pending.take() else {
            return;
        };
        let thread = job.thread;
        let handle = self
            .git_jobs
            .spawn(watch_checkout(Arc::clone(server), wire.clone(), job));
        self.checkout.watches.insert(thread, handle);
    }
}

async fn session(
    read: ReadHalf<BufReader<Stream>>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    wire: Wire,
    mut writer: tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<()> {
    let mut shutdown = Shutdown::ConnectionClosed;
    let mut state = SessionState::new(server);
    let result = async {
        let mut frames = viz_rpc::Frames::new(read);

        loop {
            tokio::select! {
                () = server.stop.cancelled() => return Ok(()),
                () = wire.closed.cancelled() => return Err(SessionError::Closed),
                result = &mut writer => {
                    return match result {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(error)) => Err(error.into()),
                        Err(error) => Err(SessionError::Io(std::io::Error::other(error))),
                    };
                }
                result = state.jobs.join_next(), if !state.jobs.is_empty() => reap(result)?,
                result = state.git_jobs.join_next_with_id(), if !state.git_jobs.is_empty() => {
                    if let Some(result) = result {
                        let id = result.map_or_else(
                            |error: tokio::task::JoinError| error.id(),
                            |(id, ())| id,
                        );
                        state.checkout.watches.retain(|_, handle| handle.id() != id);
                    }
                }
                Some((scope, event)) = state.subscriptions.events.next(), if !state.subscriptions.events.is_empty() => {
                    let change = event.map_err(|error| { tracing::debug!(%error, "subscription lagged"); SessionError::Closed })?;
                    state.subscriptions.publish(scope, change, &wire)?;
                }
                frame = frames.next() => {
                    let Some(frame) = frame? else {
                        shutdown = Shutdown::InputClosed;
                        break;
                    };
                    state.dispatch(&frame, server, ctx, &wire).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    finish(shutdown, state, wire, writer).await;
    result
}

/// How a session stopped reading requests.
#[derive(Clone, Copy)]
enum Shutdown {
    /// The peer half-closed its stream and may still read queued replies.
    InputClosed,
    /// The connection was cancelled or failed; no reader is waiting.
    ConnectionClosed,
}

/// Releases request, sender, and writer resources after the read loop ends.
///
/// A clean EOF keeps accepted requests alive and gives the writer one overall
/// deadline to flush replies. A failed connection aborts immediately because
/// no reader is waiting. Either way a stalled writer cannot park the session.
async fn finish(
    shutdown: Shutdown,
    mut state: SessionState,
    wire: Wire,
    mut writer: tokio::task::JoinHandle<std::io::Result<()>>,
) {
    if matches!(shutdown, Shutdown::ConnectionClosed) {
        writer.abort();
        let cleanup = async {
            state.jobs.abort_all();
            while let Some(result) = state.jobs.join_next().await {
                log_finished_job(
                    result,
                    "accepted request stopped after the connection closed",
                );
            }
            state.git_jobs.abort_all();
            while state.git_jobs.join_next().await.is_some() {}
            drop(state);
            drop(wire);
            if let Err(error) = writer.await {
                tracing::debug!(%error, "session writer stopped after disconnect");
            }
        };
        if tokio::time::timeout(EOF_DRAIN_TIMEOUT, cleanup)
            .await
            .is_err()
        {
            tracing::debug!("timed out releasing a disconnected session");
        }
        return;
    }
    let drain = async {
        while let Some(result) = state.jobs.join_next().await {
            log_finished_job(result, "accepted request failed after stdin closed");
        }
        // Checkout watchers never finish on their own; stop them before the
        // channel closes so their senders release the writer.
        state.git_jobs.abort_all();
        while state.git_jobs.join_next().await.is_some() {}
        drop(state);
        // Closing the last senders tells the writer to finish its queues.
        drop(wire);
        match (&mut writer).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(%error, "session writer failed after stdin closed"),
            Err(error) => tracing::debug!(%error, "session writer stopped after stdin closed"),
        }
    };
    if tokio::time::timeout(EOF_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        tracing::debug!("timed out draining accepted work after stdin closed");
    }
    writer.abort();
}

fn log_finished_job(
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
    message: &'static str,
) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(error = %error, "{message}"),
        Err(error) => tracing::debug!(error = %error, "{message}"),
    }
}

/// Reports a finished client call; a failed call ends the session rather than
/// leaving its reply queued behind notifications.
fn reap(result: Option<std::result::Result<Result<()>, tokio::task::JoinError>>) -> Result<()> {
    match result {
        None => Ok(()),
        Some(Ok(result)) => result,
        Some(Err(error)) => Err(SessionError::Io(std::io::Error::other(error))),
    }
}

/// Encodes one reply, replacing an oversized body with a protocol error.
fn response_frame(id: u64, result: std::result::Result<Vec<u8>, Error>) -> Result<Vec<u8>> {
    let frame = encode_reply(id, result.map_err(|error| rpc_error(&error)))
        .map_err(SessionError::Encode)?;
    if frame.len() > limits::MAX_FRAME_BYTES {
        encode_reply(
            id,
            Err(rpc_error(&Error::unavailable(
                "response exceeds the wire budget",
            ))),
        )
        .map_err(SessionError::Encode)
    } else {
        Ok(frame)
    }
}

/// One parsed service request waiting for its reply.
struct PendingCall {
    id: u64,
    params: Vec<u8>,
    call: crate::rpc::ServiceCall<Server>,
    /// Reply capacity reserved before the call was accepted.
    permit: mpsc::OwnedPermit<Vec<u8>>,
}

impl PendingCall {
    /// Accepts a service call with its reply slot, which it owns even when
    /// the peer stops reading.
    fn accept(
        wire: &Wire,
        request: RequestFrame,
        call: crate::rpc::ServiceCall<Server>,
    ) -> Result<Self> {
        Ok(Self {
            id: request.id,
            params: request.params.0,
            call,
            permit: wire.reserve_reply()?,
        })
    }
}

async fn client_call(server: &Server, ctx: &CallCtx, pending: PendingCall) -> Result<()> {
    let PendingCall {
        id,
        params,
        call,
        permit,
    } = pending;
    let result = call(server, ctx, &params).await;
    permit.send(response_frame(id, result)?);
    Ok(())
}

pub(crate) struct Subscriptions {
    server: Arc<Server>,
    watches: HashMap<ThreadId, ThreadWatch>,
    workspace: Option<WatchCursor>,
    directory: Option<DirectoryPages>,
    events: StreamMap<Option<ThreadId>, BroadcastStream<Change>>,
    push_harnesses: bool,
}

impl Subscriptions {
    fn new(server: Arc<Server>) -> Self {
        Self {
            server,
            watches: HashMap::new(),
            workspace: None,
            directory: None,
            events: StreamMap::new(),
            push_harnesses: false,
        }
    }

    fn take_harness_push(&mut self) -> bool {
        std::mem::take(&mut self.push_harnesses)
    }

    fn publish(&mut self, scope: Option<ThreadId>, change: Change, wire: &Wire) -> Result<()> {
        let records = match change {
            Change::Committed(batch) => batch.records,
            Change::Harnesses if scope.is_none() => {
                let harnesses = self.server.workspace.list_harnesses();
                return wire.send_note(&Notification::HarnessesChanged(HarnessList { harnesses }));
            }
            Change::Harnesses => return Ok(()),
        };
        let cursor = match scope {
            Some(thread) => self.watches.get_mut(&thread).map(|watch| &mut watch.cursor),
            None => self.workspace.as_mut(),
        };
        let Some(cursor) = cursor else { return Ok(()) };
        for record in records.iter().filter(|record| record.thread == scope) {
            // A baseline subscribes at its pinned revision, so only later
            // records reach it; a delta never repeats what its base reflects.
            if record.seq <= cursor.seq {
                continue;
            }
            let note: CommittedNotification = match &record.change {
                RecordChange::Thread(change) => Notification::ThreadDelta(Delta {
                    stream: cursor.stream,
                    base: cursor.seq,
                    seq: record.seq,
                    change: change.clone(),
                }),
                RecordChange::Directory(change) => Notification::WorkspaceDelta(Delta {
                    stream: cursor.stream,
                    base: cursor.seq,
                    seq: record.seq,
                    change: vec![change.clone()],
                }),
            };
            wire.note(notification_frame(&note)?)?;
            cursor.seq = record.seq;
            if matches!(record.binding, BindingChange::Removed)
                && let Some(thread) = scope
            {
                self.watches.remove(&thread);
                self.events.remove(&scope);
                return Ok(());
            }
        }
        if scope.is_none()
            && let Some(last) = records.last()
            && last.seq > cursor.seq
        {
            let note: CommittedNotification = Notification::WorkspaceDelta(Delta {
                stream: cursor.stream,
                base: cursor.seq,
                seq: last.seq,
                change: Vec::new(),
            });
            wire.note(notification_frame(&note)?)?;
            cursor.seq = last.seq;
        }
        Ok(())
    }
}

impl HandleOnConnection<Watch> for Subscriptions {
    async fn handle(
        &mut self,
        _: &CallCtx,
        Watch { thread, stream }: Watch,
    ) -> Result<Snapshot<ThreadSnapshot>, Error> {
        if self.watches.len() >= MAX_THREAD_WATCHES && !self.watches.contains_key(&thread) {
            return Err(Error::unavailable("too many thread subscriptions"));
        }
        let lease = self.server.workspace.open_watch(thread).await?;
        let (updates, snapshot) = self.server.workspace.watch_snapshot(thread, stream).await?;
        self.events
            .insert(Some(thread), BroadcastStream::new(updates));
        self.watches.insert(
            thread,
            ThreadWatch {
                cursor: WatchCursor {
                    stream,
                    seq: snapshot.seq,
                },
                _lease: lease,
            },
        );
        Ok(snapshot)
    }
}

impl HandleOnConnection<Unwatch> for Subscriptions {
    fn handle(
        &mut self,
        _: &CallCtx,
        Unwatch { thread }: Unwatch,
    ) -> impl Future<Output = Result<Empty, Error>> {
        self.watches.remove(&thread);
        self.events.remove(&Some(thread));
        ready(Ok(Empty {}))
    }
}

impl HandleOnConnection<WatchWorkspace> for Subscriptions {
    async fn handle(
        &mut self,
        _: &CallCtx,
        WatchWorkspace { stream, next }: WatchWorkspace,
    ) -> Result<DirectoryPage, Error> {
        if !next {
            self.workspace = None;
            self.push_harnesses = false;
            self.events.remove(&None);
            let baseline = self.server.workspace.snapshot().await?;
            let mut remaining = VecDeque::with_capacity(baseline.changes.len());
            for change in baseline.changes {
                let bytes = viz_protocol::encoded_len(&change).map_err(Error::Encode)?;
                if bytes > PAGE_BYTES {
                    return Err(Error::unavailable("directory item exceeds the wire budget"));
                }
                remaining.push_back((bytes, change));
            }
            self.directory = Some(DirectoryPages {
                stream,
                seq: baseline.seq,
                remaining,
                updates: baseline.updates,
            });
        }
        let mut pages = self
            .directory
            .take()
            .filter(|pages| pages.stream == stream)
            .ok_or_else(|| Error::invalid("no workspace baseline to continue"))?;
        if pages.updates.len() > crate::workspace::broadcast::BROADCAST_CAPACITY {
            return Err(Error::unavailable(
                "workspace subscription overflowed during baseline",
            ));
        }
        let state = pages.page();
        let seq = pages.seq;
        let more = !pages.remaining.is_empty();
        if more {
            self.directory = Some(pages);
        } else {
            self.workspace = Some(WatchCursor { stream, seq });
            self.events
                .insert(None, BroadcastStream::new(pages.updates));
            self.push_harnesses = true;
        }
        Ok(DirectoryPage { seq, state, more })
    }
}

struct CheckoutWatch {
    thread: ThreadId,
    repo: viz_git::Repository,
    cwd: String,
    snapshot: viz_protocol::GitSnapshot,
    changes: broadcast::Receiver<Change>,
}

pub(crate) struct CheckoutWatches {
    server: Arc<Server>,
    watches: HashMap<ThreadId, AbortHandle>,
    pending: Option<CheckoutWatch>,
}

impl CheckoutWatches {
    fn new(server: Arc<Server>) -> Self {
        Self {
            server,
            watches: HashMap::new(),
            pending: None,
        }
    }
}

impl HandleOnConnection<WatchGit> for CheckoutWatches {
    async fn handle(
        &mut self,
        _: &CallCtx,
        WatchGit { thread, stream }: WatchGit,
    ) -> Result<viz_protocol::GitSnapshot, Error> {
        if self.watches.len() >= MAX_CHECKOUT_WATCHES && !self.watches.contains_key(&thread) {
            return Err(Error::unavailable("too many checkout subscriptions"));
        }
        let changes = self.server.workspace.subscribe();
        let (cwd, repo) = self.server.workspace.git_binding(thread).await?;
        let snapshot = Snapshot {
            stream,
            seq: 0,
            state: self.server.workspace.observe_git(&repo).await,
        };
        if let Some(previous) = self.watches.remove(&thread) {
            previous.abort();
        }
        self.pending = Some(CheckoutWatch {
            thread,
            repo,
            cwd,
            snapshot: snapshot.clone(),
            changes,
        });
        Ok(snapshot)
    }
}

impl HandleOnConnection<UnwatchGit> for CheckoutWatches {
    fn handle(
        &mut self,
        _: &CallCtx,
        UnwatchGit { thread }: UnwatchGit,
    ) -> impl Future<Output = Result<Empty, Error>> {
        if let Some(handle) = self.watches.remove(&thread) {
            handle.abort();
        }
        ready(Ok(Empty {}))
    }
}

/// Sends the final delta when the checkout is removed or cannot be reopened.
fn end_checkout_watch(
    wire: &Wire,
    snapshot: &mut viz_protocol::GitSnapshot,
    outcome: GitObservation,
) {
    if let Err(error) = wire.send_note(&git_delta(snapshot, outcome)) {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "checkout watcher could not send a Git delta"
        );
    }
}

/// Falls back to a periodic Git status poll when filesystem watching is
/// unavailable or fails.
fn checkout_timer() -> tokio::time::Interval {
    let mut timer = tokio::time::interval(Duration::from_secs(3));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer
}

async fn watch_checkout(
    server: Arc<Server>,
    wire: Wire,
    CheckoutWatch {
        thread,
        mut repo,
        mut cwd,
        snapshot: mut previous,
        mut changes,
    }: CheckoutWatch,
) {
    let cancel = server.stop.child_token();
    let mut watch = open_checkout_watch(&repo, thread, &cancel).await;
    let mut timer = checkout_timer();
    if !push_git_status(&server, &wire, &repo, &mut previous).await {
        return;
    }
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = timer.tick(), if watch.is_none() => {},
            changed = checkout_watch_changed(&cancel, &mut watch, thread), if watch.is_some() => {
                if !changed {
                    break;
                }
            },
            event = changes.recv() => {
                match event {
                    Ok(Change::Committed(batch)) => {
                        let Some(record) = batch.records.iter().find(|record| record.thread == Some(thread) && !matches!(record.binding, BindingChange::Unchanged)) else {continue};
                        match &record.binding {
                            BindingChange::Directory(path) if path != &cwd => {}
                            BindingChange::Removed => {
                                end_checkout_watch(&wire, &mut previous, GitObservation::Stopped);
                                break;
                            }
                            BindingChange::Unchanged | BindingChange::Directory(_) => continue,
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => continue,
                }
                match server.workspace.git_binding(thread).await {
                    Ok((path, next)) => {
                        cwd = path;
                        if next.identity() != repo.identity() {
                            repo = next;
                            watch = open_checkout_watch(&repo, thread, &cancel).await;
                        }
                    }
                    Err(error) => {
                        let failure = GitObservation::Failed(viz_rpc::Report(&error).to_string());
                        end_checkout_watch(&wire, &mut previous, failure);
                        break;
                    }
                }
            }
        }
        if !push_git_status(&server, &wire, &repo, &mut previous).await {
            break;
        }
    }
}

/// Polls one Git watcher; a cancellation ends the whole checkout job, while a
/// watcher failure falls back to polling.
async fn checkout_watch_changed(
    cancel: &CancellationToken,
    watch: &mut Option<viz_git::StatusWatch>,
    thread: ThreadId,
) -> bool {
    let Some(active) = watch.as_mut() else {
        return true;
    };
    match active.changed(cancel).await {
        Ok(()) => true,
        Err(viz_git::Error::Cancelled) => false,
        Err(error) => {
            tracing::warn!(
                %thread,
                error = &error as &dyn std::error::Error,
                "checkout watcher failed, polling for Git changes"
            );
            *watch = None;
            true
        }
    }
}

async fn open_checkout_watch(
    repo: &viz_git::Repository,
    thread: ThreadId,
    cancel: &CancellationToken,
) -> Option<viz_git::StatusWatch> {
    match repo.watch(Duration::from_millis(200), cancel).await {
        Ok(watch) => Some(watch),
        Err(viz_git::Error::Cancelled) => None,
        Err(error) => {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "checkout watcher unavailable, polling for Git changes");
            None
        }
    }
}

async fn push_git_status(
    server: &Server,
    wire: &Wire,
    repo: &viz_git::Repository,
    previous: &mut viz_protocol::GitSnapshot,
) -> bool {
    let status = server.workspace.observe_git(repo).await;
    if status == previous.state {
        return true;
    }
    wire.send_note(&git_delta(previous, status)).is_ok()
}

fn git_delta(previous: &mut viz_protocol::GitSnapshot, status: GitObservation) -> Notification {
    let base = previous.seq;
    previous.seq += 1;
    previous.state.clone_from(&status);
    Notification::GitDelta(Delta {
        stream: previous.stream,
        base,
        seq: previous.seq,
        change: status,
    })
}
