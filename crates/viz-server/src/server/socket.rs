//! Client sessions, incremental watches, and their writer.

use std::{
    collections::{HashMap, VecDeque},
    future::{Future, ready},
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
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    Delta, Empty, JournalCursor, Snapshot, StreamId, ThreadChange, ThreadSnapshot, Unwatch,
    UnwatchGit, Watch, WatchGit, WatchPage, WatchWorkspace, WorkspaceChange, limits,
};

use super::{Route, Server, SessionError, parse_request, route};
use crate::{
    error::Error,
    rpc::{CallCtx, SessionHandler, unknown},
    wire::{Id, Notification, ThreadId, encode_reply, raw_params, rpc_error},
    workspace::{
        Change, LiveUpdate, WatchLease,
        journal::{BindingChange, PAGE_BYTES, Payload, Record},
    },
};

type Result<T, E = SessionError> = std::result::Result<T, E>;

const MAX_SERVICE_REQUESTS: usize = 32;
const MAX_THREAD_WATCHES: usize = 32;
const MAX_CHECKOUT_WATCHES: usize = 32;
/// Lines buffered for the writer before producers wait for capacity.
const WRITE_QUEUE: usize = 8;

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
    stream: StreamId,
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

async fn send_note(outgoing: &mpsc::Sender<String>, value: Notification) -> Result<()> {
    #[derive(Serialize)]
    struct Note {
        jsonrpc: &'static str,
        #[serde(flatten)]
        notification: Notification,
    }
    queue(
        outgoing,
        json_line(&Note {
            jsonrpc: "2.0",
            notification: value,
        })?,
    )
    .await
}

struct WatchCursor {
    stream: StreamId,
    seq: u64,
}

struct ThreadWatch {
    cursor: WatchCursor,
    live_version: u64,
    live_revision: u64,
    live: Option<viz_protocol::LiveTurn>,
    _lease: WatchLease,
}

struct DirectoryPages {
    stream: StreamId,
    cursor: JournalCursor,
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
    let (outgoing, lines) = mpsc::channel(WRITE_QUEUE);
    let writer = tokio::spawn(write_lines(write, lines));
    session(read, &server, &ctx, outgoing, writer).await
}

/// Writes queued lines until the session closes.
///
/// The writer is a separate task, so a blocked socket write cannot itself
/// stall request parsing; producers apply backpressure through the queue.
/// There is deliberately no write timeout.
async fn write_lines(
    mut write: WriteHalf<BufReader<UnixStream>>,
    mut lines: mpsc::Receiver<String>,
) -> std::io::Result<()> {
    while let Some(line) = lines.recv().await {
        write.write_all(line.as_bytes()).await?;
        write.write_all(b"\n").await?;
    }
    Ok(())
}

/// Serves requests until the client closes stdin or the connection ends.
///
/// The writer task is scoped here: on a clean EOF it gets up to two seconds to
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
        outgoing: &mpsc::Sender<String>,
    ) -> Result<()> {
        let request = match parse_request(line.as_bytes()) {
            Ok(request) => request,
            Err(error) => {
                send_response(outgoing, Id::Null, Err(error.into())).await?;
                return Ok(());
            }
        };
        match route(request.method_name()) {
            Some(Route::Subscription(call)) => {
                let raw = raw_params(&request).to_owned();
                let result = call(&mut self.subscriptions, ctx, &raw).await;
                send_response(outgoing, request.id.into_owned(), result).await?;
                self.subscriptions.refresh_previews(outgoing).await?;
            }
            Some(Route::Checkout(call)) => {
                let raw = raw_params(&request).to_owned();
                let result = call(&mut self.checkout, ctx, &raw).await;
                send_response(outgoing, request.id.into_owned(), result).await?;
                self.start_git_watch(server, outgoing);
            }
            Some(Route::Service(_)) if self.jobs.len() >= MAX_SERVICE_REQUESTS => {
                send_response(
                    outgoing,
                    request.id.into_owned(),
                    Err(Error::unavailable("too many requests in flight")),
                )
                .await?;
            }
            Some(Route::Service(call)) => {
                let raw = raw_params(&request).to_owned();
                let pending = PendingCall {
                    id: request.id.into_owned(),
                    method: request.method.into_owned(),
                    raw,
                    call,
                };
                let server = Arc::clone(server);
                let outgoing = outgoing.clone();
                let ctx = ctx.clone();
                self.jobs
                    .spawn(async move { client_call(&server, &ctx, &outgoing, pending).await });
            }
            None => {
                let error = unknown(request.method_name());
                send_response(outgoing, request.id.into_owned(), Err(error)).await?;
            }
        }
        Ok(())
    }

    /// Starts the watcher requested by the checkout call just handled.
    fn start_git_watch(&mut self, server: &Arc<Server>, outgoing: &mpsc::Sender<String>) {
        let Some(job) = self.checkout.pending.take() else {
            return;
        };
        let thread = job.thread;
        let handle = self
            .git_jobs
            .spawn(watch_checkout(Arc::clone(server), outgoing.clone(), job));
        self.checkout.watches.insert(thread, handle);
    }
}

async fn session(
    read: ReadHalf<BufReader<UnixStream>>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: mpsc::Sender<String>,
    mut writer: tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<()> {
    let mut shutdown = Shutdown::ConnectionClosed;
    let mut state = SessionState::new(server);
    let result = async {
        let mut lines = viz_rpc::Lines::new(read);
        let mut events = server.workspace.subscribe();
        loop {
            tokio::select! {
                () = server.stop.cancelled() => return Ok(()),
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
                event = events.recv() => match event {
                    Ok(change) => state.subscriptions.publish(change, &outgoing).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        state.subscriptions.invalidate(&outgoing).await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
                line = lines.next() => {
                    let Some(line) = line? else {
                        shutdown = Shutdown::InputClosed;
                        break;
                    };
                    state.dispatch(&line, server, ctx, &outgoing).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    finish(shutdown, state, outgoing, writer).await;
    result
}

/// How a session stopped reading requests.
#[derive(Clone, Copy)]
enum Shutdown {
    /// The stream ended, so a stdio bridge may expect queued replies.
    InputClosed,
    /// The connection was cancelled or failed; no reader is waiting.
    ConnectionClosed,
}

/// Releases request, sender, and writer resources after the read loop ends.
async fn finish(
    shutdown: Shutdown,
    mut state: SessionState,
    outgoing: mpsc::Sender<String>,
    mut writer: tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let input_closed = matches!(shutdown, Shutdown::InputClosed);
    if input_closed {
        // A clean EOF only stops reading new requests. Requests already
        // accepted still own their replies, so let them finish rather than
        // committing work whose caller never hears the answer.
        while let Some(result) = state.jobs.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::debug!(error = %error, "accepted request failed after stdin closed");
                }
                Err(error) => {
                    tracing::debug!(error = %error, "accepted request stopped after stdin closed");
                }
            }
        }
    }
    // Socket failures and stops have no reader waiting for replies. Abort
    // remaining work and reap it so its writer senders are gone before the
    // queue is closed.
    state.jobs.abort_all();
    while state.jobs.join_next().await.is_some() {}
    state.git_jobs.abort_all();
    while state.git_jobs.join_next().await.is_some() {}
    drop(state);
    // Closing the last sender is what tells the writer to finish its queue.
    drop(outgoing);
    if input_closed
        && tokio::time::timeout(Duration::from_secs(2), &mut writer)
            .await
            .is_err()
    {
        tracing::debug!("timed out draining replies after stdin closed");
    }
    writer.abort();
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

async fn send_response(
    outgoing: &mpsc::Sender<String>,
    id: Id<'_>,
    result: std::result::Result<Box<RawValue>, Error>,
) -> Result<()> {
    let line = encode_reply(id.clone(), result.map_err(|error| rpc_error(&error)))?;
    let line = if line.len() > limits::MAX_LINE_BYTES {
        encode_reply::<serde_json::Value>(
            id,
            Err(rpc_error(&Error::unavailable(
                "response exceeds the wire budget",
            ))),
        )?
    } else {
        line
    };
    queue(outgoing, line).await
}

/// Waits for room in the bounded writer queue.
///
/// A notification burst backs up here instead of filling a reply slot or
/// dropping updates. A closed writer ends the session.
async fn queue(outgoing: &mpsc::Sender<String>, line: String) -> Result<()> {
    outgoing
        .send(line)
        .await
        .map_err(|_error| SessionError::Closed)
}

/// One parsed service request waiting for its reply.
struct PendingCall {
    id: Id<'static>,
    method: String,
    raw: String,
    call: super::ServiceCall<Server>,
}

async fn client_call(
    server: &Server,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<String>,
    pending: PendingCall,
) -> Result<()> {
    let PendingCall {
        id,
        method,
        raw,
        call,
    } = pending;
    let result = call(server, ctx, &raw).await;
    let result = if viz_protocol::publishes_revision(&method) {
        result.and_then(|value| {
            let rev = server.workspace.revision();
            crate::wire::encode(viz_protocol::Revisioned { rev, value })
        })
    } else {
        result
    };
    send_response(outgoing, id, result).await
}

pub(super) struct Subscriptions {
    server: Arc<Server>,
    watches: HashMap<ThreadId, ThreadWatch>,
    workspace: Option<WatchCursor>,
    directory: Option<DirectoryPages>,
    observed: u64,
}

impl Subscriptions {
    fn new(server: Arc<Server>) -> Self {
        Self {
            server,
            watches: HashMap::new(),
            workspace: None,
            directory: None,
            observed: 0,
        }
    }

    async fn activate_thread(
        &mut self,
        thread: ThreadId,
        stream: StreamId,
        seq: u64,
    ) -> Result<(), Error> {
        let lease = self.server.workspace.open_watch(thread).await?;
        self.install_thread(thread, stream, seq, lease);
        Ok(())
    }

    fn install_thread(&mut self, thread: ThreadId, stream: StreamId, seq: u64, lease: WatchLease) {
        self.watches.insert(
            thread,
            ThreadWatch {
                cursor: WatchCursor { stream, seq },
                live_version: 0,
                live_revision: 0,
                live: None,
                _lease: lease,
            },
        );
    }

    async fn publish(&mut self, change: Change, notes: &mpsc::Sender<String>) -> Result<()> {
        match change {
            Change::Committed(record) => self.publish_committed(&record, notes).await,
            Change::Watermark(seq) => self.publish_watermark(seq, notes).await,
            Change::Live { thread, update } => self.publish_live(thread, &update, notes).await,
            Change::Thread(thread) | Change::Settled(thread) => {
                self.refresh_preview(thread, notes).await
            }
            Change::Harnesses if self.workspace.is_some() => {
                send_note(notes, Notification::HarnessesChanged(Empty {})).await
            }
            Change::Harnesses => Ok(()),
        }
    }

    async fn publish_committed(
        &mut self,
        record: &Record,
        notes: &mpsc::Sender<String>,
    ) -> Result<()> {
        let Some(thread) = record.thread else {
            if let Some(watch) = &mut self.workspace
                && record.seq > watch.seq
            {
                notes
                    .send(delta_line(
                        "workspace.delta",
                        watch.stream,
                        watch.seq,
                        record.seq,
                        &[record.change.as_ref()],
                    )?)
                    .await?;
                watch.seq = record.seq;
            }
            return Ok(());
        };
        if let Some(watch) = self.watches.get_mut(&thread)
            && record.seq > watch.cursor.seq
        {
            let cursor = &mut watch.cursor;
            notes
                .send(delta_line(
                    "thread.delta",
                    cursor.stream,
                    cursor.seq,
                    record.seq,
                    &record.change,
                )?)
                .await?;
            cursor.seq = record.seq;
        }
        if matches!(&record.binding, BindingChange::Removed) {
            self.watches.remove(&thread);
        }
        Ok(())
    }

    async fn publish_watermark(&mut self, seq: u64, notes: &mpsc::Sender<String>) -> Result<()> {
        self.observed = seq;
        if let Some(watch) = &mut self.workspace
            && seq > watch.seq
        {
            notes
                .send(delta_line(
                    "workspace.delta",
                    watch.stream,
                    watch.seq,
                    seq,
                    &[] as &[WorkspaceChange; 0],
                )?)
                .await?;
            watch.seq = seq;
        }
        for watch in self.watches.values_mut() {
            if seq > watch.cursor.seq {
                notes
                    .send(delta_line(
                        "thread.delta",
                        watch.cursor.stream,
                        watch.cursor.seq,
                        seq,
                        &ThreadChange::Cursor,
                    )?)
                    .await?;
                watch.cursor.seq = seq;
            }
        }
        Ok(())
    }

    async fn publish_live(
        &mut self,
        thread: ThreadId,
        update: &LiveUpdate,
        notes: &mpsc::Sender<String>,
    ) -> Result<()> {
        let Some(watch) = self.watches.get_mut(&thread) else {
            return Ok(());
        };
        if update.revision <= watch.live_revision {
            return Ok(());
        }
        if watch.live_version == update.base
            && update.committed <= self.observed.max(watch.cursor.seq)
        {
            let delta = update.delta.clone();
            watch.live_revision = update.revision;
            delta.clone().apply(&mut watch.live);
            watch.live_version = update.next;
            send_preview(notes, &watch.cursor, delta).await?;
        } else {
            self.refresh_preview(thread, notes).await?;
        }
        Ok(())
    }

    /// Starts a workspace watch, returning a replay page when it has one.
    ///
    /// A snapshot is paged through `self.directory` by the caller; a replay
    /// installs its cursor here and returns the page to send.
    async fn begin_workspace(
        &mut self,
        stream: StreamId,
        since: Option<JournalCursor>,
    ) -> Result<Option<WatchPage<Vec<WorkspaceChange>, WorkspaceChange>>, Error> {
        self.workspace = None;
        self.directory = None;
        let Some(since) = since else {
            let (cursor, changes) = self.server.workspace.snapshot().await?;
            let mut remaining = VecDeque::with_capacity(changes.len());
            for change in changes {
                let bytes = serde_json::to_vec(&change)?.len();
                if bytes > PAGE_BYTES {
                    return Err(Error::unavailable("directory item exceeds the wire budget"));
                }
                remaining.push_back((bytes, change));
            }
            self.directory = Some(DirectoryPages {
                stream,
                cursor,
                remaining,
            });
            return Ok(None);
        };
        let Some((cursor, changes, more)) = self.server.workspace.replay(since, None).await? else {
            return Ok(Some(WatchPage::Reset));
        };
        let changes = changes
            .into_iter()
            .filter_map(|record| match record {
                Payload::Directory(change) => Some(change),
                Payload::Thread(_) => None,
            })
            .collect();
        if !more {
            self.workspace = Some(WatchCursor {
                stream,
                seq: cursor.seq,
            });
        }
        Ok(Some(WatchPage::Replay {
            cursor,
            changes,
            more,
        }))
    }

    async fn refresh_previews(&mut self, notes: &mpsc::Sender<String>) -> Result<()> {
        for (&thread, watch) in &mut self.watches {
            refresh_preview(&self.server.workspace, self.observed, thread, watch, notes).await?;
        }
        Ok(())
    }

    async fn refresh_preview(
        &mut self,
        thread: ThreadId,
        notes: &mpsc::Sender<String>,
    ) -> Result<()> {
        if let Some(watch) = self.watches.get_mut(&thread) {
            refresh_preview(&self.server.workspace, self.observed, thread, watch, notes).await?;
        }
        Ok(())
    }

    async fn invalidate_directory(&mut self, notes: &mpsc::Sender<String>) -> Result<()> {
        if let Some(watch) = self.workspace.take() {
            notes
                .send(delta_line(
                    "workspace.delta",
                    watch.stream,
                    watch.seq,
                    watch.seq,
                    &[WorkspaceChange::Resync],
                )?)
                .await?;
        }
        Ok(())
    }

    async fn invalidate(&mut self, notes: &mpsc::Sender<String>) -> Result<()> {
        self.invalidate_directory(notes).await?;
        for (_, watch) in self.watches.drain() {
            let cursor = watch.cursor;
            notes
                .send(delta_line(
                    "thread.delta",
                    cursor.stream,
                    cursor.seq,
                    cursor.seq,
                    &ThreadChange::Reset,
                )?)
                .await?;
        }
        Ok(())
    }
}

impl SessionHandler<Watch> for Subscriptions {
    async fn handle(
        &mut self,
        _: &CallCtx,
        Watch {
            thread,
            stream,
            since,
        }: Watch,
    ) -> Result<WatchPage<ThreadSnapshot, ThreadChange>, Error> {
        if self.watches.len() >= MAX_THREAD_WATCHES && !self.watches.contains_key(&thread) {
            return Err(Error::unavailable("too many thread subscriptions"));
        }
        if let Some(since) = since {
            let Some((cursor, changes, more)) =
                self.server.workspace.replay(since, Some(thread)).await?
            else {
                return Ok(WatchPage::Reset);
            };
            let changes: Vec<_> = changes
                .into_iter()
                .filter_map(|record| match record {
                    Payload::Thread(change) => Some(change),
                    Payload::Directory(_) => None,
                })
                .collect();
            if changes.contains(&ThreadChange::Reset) {
                return Ok(WatchPage::Reset);
            }
            if !more {
                self.activate_thread(thread, stream, cursor.seq).await?;
            }
            return Ok(WatchPage::Replay {
                cursor,
                changes,
                more,
            });
        }

        let lease = self.server.workspace.open_watch(thread).await?;
        let (cursor, state) = self.server.workspace.watch_snapshot(thread).await?;
        self.install_thread(thread, stream, cursor.seq, lease);
        Ok(WatchPage::Baseline {
            cursor,
            state,
            more: false,
        })
    }
}

impl SessionHandler<Unwatch> for Subscriptions {
    fn handle(
        &mut self,
        _: &CallCtx,
        Unwatch { thread }: Unwatch,
    ) -> impl Future<Output = Result<Empty, Error>> {
        self.watches.remove(&thread);
        ready(Ok(Empty {}))
    }
}

impl SessionHandler<WatchWorkspace> for Subscriptions {
    async fn handle(
        &mut self,
        _: &CallCtx,
        WatchWorkspace {
            stream,
            since,
            next,
        }: WatchWorkspace,
    ) -> Result<WatchPage<Vec<WorkspaceChange>, WorkspaceChange>, Error> {
        if !next && let Some(page) = self.begin_workspace(stream, since).await? {
            return Ok(page);
        }
        let pages = self
            .directory
            .as_mut()
            .filter(|pages| pages.stream == stream)
            .ok_or_else(|| Error::invalid("no workspace baseline to continue"))?;
        let cursor = pages.cursor;
        let state = pages.page();
        let more = !pages.remaining.is_empty();
        if !more {
            self.directory = None;
        }
        Ok(WatchPage::Baseline {
            cursor,
            state,
            more,
        })
    }
}

async fn refresh_preview(
    workspace: &crate::workspace::Workspace,
    observed: u64,
    thread: ThreadId,
    watch: &mut ThreadWatch,
    notes: &mpsc::Sender<String>,
) -> Result<()> {
    let (revision, version, committed, live) = workspace.live_snapshot(thread);
    if committed > observed.max(watch.cursor.seq) {
        return Ok(());
    }
    watch.live_revision = revision;
    if live != watch.live {
        let delta = viz_protocol::LiveDelta::between(watch.live.as_ref(), live.as_ref());
        watch.live = live;
        send_preview(notes, &watch.cursor, delta).await?;
    }
    watch.live_version = version;
    Ok(())
}

async fn send_preview(
    notes: &mpsc::Sender<String>,
    cursor: &WatchCursor,
    delta: viz_protocol::LiveDelta,
) -> Result<()> {
    notes
        .send(delta_line(
            "thread.delta",
            cursor.stream,
            cursor.seq,
            cursor.seq,
            &ThreadChange::Live(delta),
        )?)
        .await?;
    Ok(())
}

struct CheckoutWatch {
    thread: ThreadId,
    repo: viz_git::Repository,
    cwd: String,
    snapshot: viz_protocol::GitSnapshot,
    changes: broadcast::Receiver<Change>,
}

pub(super) struct CheckoutWatches {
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

impl SessionHandler<WatchGit> for CheckoutWatches {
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
}

impl SessionHandler<UnwatchGit> for CheckoutWatches {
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

/// Sends the empty snapshot that ends a removed checkout watch.
async fn send_checkout_stopped(
    outgoing: &mpsc::Sender<String>,
    snapshot: &mut viz_protocol::GitSnapshot,
) {
    if let Err(error) = send_note(outgoing, git_delta(snapshot, None)).await {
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
    outgoing: mpsc::Sender<String>,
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
    if !push_git_status(&server, &outgoing, &repo, &mut previous).await {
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
                    Ok(Change::Committed(record)) if record.thread == Some(thread) => {
                        match &record.binding {
                            BindingChange::Directory(path) if path != &cwd => {}
                            BindingChange::Removed => {
                                send_checkout_stopped(&outgoing, &mut previous).await;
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
                    send_checkout_stopped(&outgoing, &mut previous).await;
                    break;
                }
            }
        }
        if !push_git_status(&server, &outgoing, &repo, &mut previous).await {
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
    outgoing: &mpsc::Sender<String>,
    repo: &viz_git::Repository,
    previous: &mut viz_protocol::GitSnapshot,
) -> bool {
    let status = server.workspace.git_status(repo).await.ok();
    if status == previous.state {
        return true;
    }
    send_note(outgoing, git_delta(previous, status))
        .await
        .is_ok()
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
