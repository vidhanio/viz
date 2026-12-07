//! Client sessions, incremental watches, and their writer.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::{
    io::{AsyncWriteExt as _, BufReader, ReadHalf, WriteHalf},
    net::UnixStream,
    sync::{broadcast, mpsc},
    task::{AbortHandle, JoinSet},
};
use tokio_stream::{StreamExt as _, StreamMap, wrappers::BroadcastStream};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    Delta, DirectoryPage, Empty, Method as _, PutBlob, ReadBlob, ReadEntry, ReadFileBytes,
    ReadRequestBody, Snapshot, ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGeneration,
    WatchGit, WatchWorkspace, WorkspaceChange, limits, rpc::IncomingRequest,
};

use super::{Server, SessionError, parse_request};
use crate::{
    error::Error,
    rpc::{CallCtx, Route, route, unknown},
    wire::{Id, Notification, ThreadId, encode_reply, raw_params, rpc_error},
    workspace::{
        Change, WatchLease,
        broadcast::{BindingChange, PAGE_BYTES},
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

#[derive(Serialize)]
struct NotificationFrame<'a, T> {
    jsonrpc: &'static str,
    method: &'static str,
    params: Delta<&'a T>,
}

fn json_line(value: &impl Serialize) -> serde_json::Result<String> {
    serde_json::to_string(value)
}

fn delta_line<T: Serialize>(
    method: &'static str,
    stream: WatchGeneration,
    base: u64,
    seq: u64,
    change: &T,
) -> serde_json::Result<String> {
    json_line(&NotificationFrame {
        jsonrpc: "2.0",
        method,
        params: Delta {
            stream,
            base,
            seq,
            change,
        },
    })
}

/// The two bounded queues owned by one connection's writer.
#[derive(Clone)]
struct Wire {
    lines: mpsc::Sender<String>,
    /// Wakes the session when a bounded queue overflows.
    closed: CancellationToken,
}

impl Wire {
    /// Queues a reply without waiting for a stalled writer.
    fn reply(&self, line: String) -> Result<()> {
        self.enqueue(&self.lines, line, "reply")
    }

    /// Queues a notification without waiting for a stalled writer.
    fn note(&self, line: String) -> Result<()> {
        self.enqueue(&self.lines, line, "notification")
    }

    /// Reserves reply capacity before a call is accepted.
    fn reserve_reply(&self) -> Result<mpsc::OwnedPermit<String>> {
        self.lines.clone().try_reserve_owned().map_err(|error| {
            tracing::debug!(%error, "the connection's reply queue closed");
            self.closed.cancel();
            SessionError::Closed
        })
    }

    /// Tries one bounded queue, closing the connection when it is full.
    fn enqueue(&self, queue: &mpsc::Sender<String>, line: String, kind: &str) -> Result<()> {
        match queue.try_send(line) {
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

    fn send_note(&self, value: Notification) -> Result<()> {
        #[derive(Serialize)]
        struct Note {
            jsonrpc: &'static str,
            #[serde(flatten)]
            notification: Notification,
        }
        self.note(json_line(&Note {
            jsonrpc: "2.0",
            notification: value,
        })?)
    }

    fn send_response(
        &self,
        id: Id<'_>,
        result: std::result::Result<Box<RawValue>, Error>,
    ) -> Result<()> {
        self.reply(response_line(id, result)?)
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
    stream: BufReader<UnixStream>,
    server: Arc<Server>,
    ctx: CallCtx,
) -> Result<()> {
    let (read, write) = tokio::io::split(stream);
    let (lines, outgoing) = mpsc::channel(REPLY_QUEUE + NOTIFICATION_QUEUE);
    let wire = Wire {
        lines,
        closed: CancellationToken::new(),
    };
    let writer = tokio::spawn(write_lines(write, outgoing));
    session(read, &server, &ctx, wire, writer).await
}

/// One FIFO preserves the order of baseline replies and subsequent
/// notifications.
async fn write_lines(
    mut write: WriteHalf<BufReader<UnixStream>>,
    mut outgoing: mpsc::Receiver<String>,
) -> std::io::Result<()> {
    while let Some(line) = outgoing.recv().await {
        write.write_all(line.as_bytes()).await?;
        write.write_all(b"\n").await?;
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

    /// Handles one request line, including reporting a parse failure.
    async fn dispatch(
        &mut self,
        line: &str,
        server: &Arc<Server>,
        ctx: &CallCtx,
        wire: &Wire,
    ) -> Result<()> {
        let request = match parse_request(line.as_bytes()) {
            Ok(request) => request,
            Err(error) => {
                wire.send_response(Id::Null, Err(error.into()))?;
                return Ok(());
            }
        };
        let id = request.id.clone().into_owned();
        match route(request.method_name()) {
            Some(Route::Subscription(call)) => {
                let raw = raw_params(&request).to_owned();
                let result = server
                    .unless_stopping(call(&mut self.subscriptions, ctx, &raw))
                    .await;
                wire.send_response(id, result)?;
            }
            Some(Route::Checkout(call)) => {
                let raw = raw_params(&request).to_owned();
                let result = server
                    .unless_stopping(call(&mut self.checkout, ctx, &raw))
                    .await;
                wire.send_response(id, result)?;
                self.start_git_watch(server, wire);
            }
            Some(Route::Service(_)) if self.jobs.len() >= MAX_SERVICE_REQUESTS => {
                wire.send_response(id, Err(Error::unavailable("too many requests in flight")))?;
            }
            Some(Route::Service(call)) => {
                let accepted = PendingCall::accept(server, wire, &request, id, call)?;
                if let Some(pending) = accepted {
                    let server = Arc::clone(server);
                    let ctx = ctx.clone();
                    self.jobs
                        .spawn(async move { client_call(&server, &ctx, pending).await });
                }
            }
            None => {
                let error = unknown(request.method_name());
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

/// Methods whose whole request or response can hold a large payload.
fn is_bulk(method: &str) -> bool {
    matches!(
        method,
        ReadBlob::NAME
            | ReadEntry::NAME
            | ReadFileBytes::NAME
            | viz_protocol::ReadChildQuestion::NAME
            | ReadRequestBody::NAME
            | PutBlob::NAME
    )
}

async fn session(
    read: ReadHalf<BufReader<UnixStream>>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    wire: Wire,
    mut writer: tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<()> {
    let mut shutdown = Shutdown::ConnectionClosed;
    let mut state = SessionState::new(server);
    let result = async {
        let mut lines = viz_rpc::Lines::new(read);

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
                line = lines.next() => {
                    let Some(line) = line? else {
                        shutdown = Shutdown::InputClosed;
                        break;
                    };
                    state.dispatch(&line, server, ctx, &wire).await?;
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
fn response_line(id: Id<'_>, result: std::result::Result<Box<RawValue>, Error>) -> Result<String> {
    let line = encode_reply(id.clone(), result.map_err(|error| rpc_error(&error)))?;
    if line.len() > limits::MAX_LINE_BYTES {
        Ok(encode_reply::<serde_json::Value>(
            id,
            Err(rpc_error(&Error::unavailable(
                "response exceeds the wire budget",
            ))),
        )?)
    } else {
        Ok(line)
    }
}

/// One parsed service request waiting for its reply.
struct PendingCall {
    id: Id<'static>,
    raw: String,
    call: crate::rpc::ServiceCall<Server>,
    /// Reply capacity reserved before the call was accepted.
    permit: mpsc::OwnedPermit<String>,
    /// Held for the whole transfer so bulk requests stay bounded.
    _bulk: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl PendingCall {
    /// Accepts a service call with its reply slot and, for a bulk transfer,
    /// its bulk permit, or answers at once that the server is saturated.
    fn accept(
        server: &Server,
        wire: &Wire,
        request: &IncomingRequest<'_>,
        id: Id<'static>,
        call: crate::rpc::ServiceCall<Server>,
    ) -> Result<Option<Self>> {
        let bulk = if is_bulk(request.method_name()) {
            if let Ok(permit) = Arc::clone(&server.bulk).try_acquire_owned() {
                Some(permit)
            } else {
                wire.send_response(
                    id,
                    Err(Error::unavailable("too many bulk transfers in flight")),
                )?;
                return Ok(None);
            }
        } else {
            None
        };
        // Reserve before cloning parameters: an accepted call owns a reply
        // slot even when the peer stops reading.
        let permit = wire.reserve_reply()?;
        Ok(Some(Self {
            id,
            raw: raw_params(request).to_owned(),
            call,
            permit,
            _bulk: bulk,
        }))
    }
}

async fn client_call(server: &Server, ctx: &CallCtx, pending: PendingCall) -> Result<()> {
    let PendingCall {
        id,
        raw,
        call,
        permit,
        _bulk,
    } = pending;
    let result = call(server, ctx, &raw).await;
    permit.send(response_line(id, result)?);
    Ok(())
}

pub(crate) struct Subscriptions {
    server: Arc<Server>,
    watches: HashMap<ThreadId, ThreadWatch>,
    workspace: Option<WatchCursor>,
    directory: Option<DirectoryPages>,
    events: StreamMap<Option<ThreadId>, BroadcastStream<Change>>,
}

impl Subscriptions {
    fn new(server: Arc<Server>) -> Self {
        Self {
            server,
            watches: HashMap::new(),
            workspace: None,
            directory: None,
            events: StreamMap::new(),
        }
    }

    fn publish(&mut self, scope: Option<ThreadId>, change: Change, wire: &Wire) -> Result<()> {
        let records = match change {
            Change::Committed(records) => records,
            Change::Harnesses if scope.is_none() => {
                return wire.send_note(Notification::HarnessesChanged(Empty {}));
            }
            Change::Thread(_) | Change::Settled(_) | Change::Harnesses => return Ok(()),
        };
        let cursor = match scope {
            Some(thread) => self.watches.get_mut(&thread).map(|watch| &mut watch.cursor),
            None => self.workspace.as_mut(),
        };
        let Some(cursor) = cursor else { return Ok(()) };
        for record in records.iter().filter(|record| record.thread == scope) {
            let line = if scope.is_some() {
                delta_line(
                    "thread.delta",
                    cursor.stream,
                    cursor.seq,
                    record.seq,
                    &record.change,
                )?
            } else {
                delta_line(
                    "workspace.delta",
                    cursor.stream,
                    cursor.seq,
                    record.seq,
                    &[record.change.as_ref()],
                )?
            };
            wire.note(line)?;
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
            wire.note(delta_line(
                "workspace.delta",
                cursor.stream,
                cursor.seq,
                last.seq,
                &[] as &[WorkspaceChange; 0],
            )?)?;
            cursor.seq = last.seq;
        }
        Ok(())
    }

    pub(crate) async fn watch(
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

    pub(crate) fn unwatch(&mut self, _: &CallCtx, Unwatch { thread }: Unwatch) -> Empty {
        self.watches.remove(&thread);
        self.events.remove(&Some(thread));
        Empty {}
    }

    pub(crate) async fn watch_workspace(
        &mut self,
        _: &CallCtx,
        WatchWorkspace { stream, next }: WatchWorkspace,
    ) -> Result<DirectoryPage, Error> {
        if !next {
            self.workspace = None;
            self.events.remove(&None);
            let baseline = self.server.workspace.snapshot().await?;
            let mut remaining = VecDeque::with_capacity(baseline.changes.len());
            for change in baseline.changes {
                let bytes = serde_json::to_vec(&change)?.len();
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

    pub(crate) async fn watch_git(
        &mut self,
        _: &CallCtx,
        WatchGit { thread, stream }: WatchGit,
    ) -> Result<viz_protocol::GitSnapshot, Error> {
        if self.watches.len() >= MAX_CHECKOUT_WATCHES && !self.watches.contains_key(&thread) {
            return Err(Error::unavailable("too many checkout subscriptions"));
        }
        let changes = self.server.workspace.subscribe();
        let (cwd, repo) = self.server.workspace.git_binding(thread).await?;
        let status = self.server.workspace.git_status(&repo).await?;
        let snapshot = Snapshot {
            stream,
            seq: 0,
            state: Some(status),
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

    pub(crate) fn unwatch_git(&mut self, _: &CallCtx, UnwatchGit { thread }: UnwatchGit) -> Empty {
        if let Some(handle) = self.watches.remove(&thread) {
            handle.abort();
        }
        Empty {}
    }
}

/// Sends the empty snapshot that ends a removed checkout watch.
fn send_checkout_stopped(wire: &Wire, snapshot: &mut viz_protocol::GitSnapshot) {
    if let Err(error) = wire.send_note(git_delta(snapshot, None)) {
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
                    Ok(Change::Committed(records)) => {
                        let Some(record) = records.iter().find(|record| record.thread == Some(thread) && !matches!(record.binding, BindingChange::Unchanged)) else {continue};
                        match &record.binding {
                            BindingChange::Directory(path) if path != &cwd => {}
                            BindingChange::Removed => {
                                send_checkout_stopped(&wire, &mut previous);
                                break;
                            }
                            BindingChange::Unchanged | BindingChange::Directory(_) => continue,
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => continue,
                }
                if let Ok((path, next)) = server.workspace.git_binding(thread).await {
                    cwd = path;
                    if next.identity() != repo.identity() {
                        repo = next;
                        watch = open_checkout_watch(&repo, thread, &cancel).await;
                    }
                } else {
                    send_checkout_stopped(&wire, &mut previous);
                    break;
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
    let status = server.workspace.git_status(repo).await.ok();
    if status == previous.state {
        return true;
    }
    wire.send_note(git_delta(previous, status)).is_ok()
}

fn git_delta(
    previous: &mut viz_protocol::GitSnapshot,
    status: Option<viz_protocol::GitStatus>,
) -> Notification {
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
