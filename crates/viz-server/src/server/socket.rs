//! WebSocket sessions, peer proxying, and incremental watches.

use std::{
    collections::{HashMap, VecDeque},
    future::{Future, ready},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{
        WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::Response as HttpResponse,
};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use tokio::{
    sync::{broadcast, mpsc},
    task::{AbortHandle, JoinSet},
};
use tokio_tungstenite::tungstenite::Message as PeerMessage;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    Delta, Empty, JournalCursor, ListEnvironments, Method, Snapshot, StreamId, ThreadChange,
    ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGit, WatchPage, WatchWorkspace,
    WorkspaceChange, limits, upgrade,
};

use super::{
    Route, Server, parse_request, route,
    session::{self, SessionError},
};

type Result<T, E = SessionError> = std::result::Result<T, E>;
use crate::{
    error::Error,
    rpc::{CallCtx, Principal, SessionHandler},
    wire::{Id, Notification, Response, ThreadId, raw_params},
    workspace::{
        Change, WatchLease,
        journal::{BindingChange, PAGE_BYTES, Payload},
    },
};

const MAX_CONTROL_REQUESTS: usize = 32;
const MAX_CHECKOUT_WATCHES: usize = 32;

#[derive(Serialize)]
struct NotificationFrame<'a, T> {
    jsonrpc: &'static str,
    method: &'static str,
    params: Delta<&'a T>,
}

fn json_message(value: &impl Serialize) -> serde_json::Result<Message> {
    serde_json::to_string(value).map(|text| Message::Text(text.into()))
}

fn delta_frame<T: Serialize>(
    method: &'static str,
    stream: StreamId,
    base: u64,
    seq: u64,
    change: &T,
) -> serde_json::Result<Message> {
    json_message(&NotificationFrame {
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

async fn send_note(outgoing: &mpsc::Sender<Message>, value: Notification) -> Result<()> {
    #[derive(Serialize)]
    struct Note {
        jsonrpc: &'static str,
        #[serde(flatten)]
        notification: Notification,
    }
    outgoing
        .send(json_message(&Note {
            jsonrpc: "2.0",
            notification: value,
        })?)
        .await?;
    Ok(())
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

pub(super) async fn local_session(
    socket: WebSocket,
    server: Arc<Server>,
    ctx: CallCtx,
) -> Result<()> {
    let mut calls = JoinSet::new();
    let result = session::run(socket, &server.stop, async |read, outgoing, notes, content| {
        let (watch_commands, commands) = mpsc::channel(MAX_CONTROL_REQUESTS);
        let (checkout_commands, checkout) = mpsc::channel(MAX_CONTROL_REQUESTS);
        tokio::select! {
            result = control_requests(read.control, &server, &ctx, &outgoing, watch_commands, checkout_commands, &mut calls) => result,
            result = checkout_requests(&server, &ctx, &outgoing, &notes, checkout) => result,
            result = notify_workspace(&server, &ctx, &outgoing, &notes, commands) => result,
            result = super::content::requests(read.content, content, &server, &ctx) => result,
        }
    }).await;
    calls.shutdown().await;
    result
}

struct WatchCommand<T> {
    id: Id<'static>,
    call: super::SessionCall<T>,
    raw: String,
}

pub(super) struct Subscriptions {
    server: Arc<Server>,
    watches: HashMap<ThreadId, ThreadWatch>,
    workspace: Option<WatchCursor>,
    directory: Option<DirectoryPages>,
    observed: u64,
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
        if self.watches.len() >= MAX_CONTROL_REQUESTS && !self.watches.contains_key(&thread) {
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

impl Subscriptions {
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
        if !next {
            self.workspace = None;
            self.directory = None;
            if let Some(since) = since {
                let Some((cursor, changes, more)) =
                    self.server.workspace.replay(since, None).await?
                else {
                    return Ok(WatchPage::Reset);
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
                return Ok(WatchPage::Replay {
                    cursor,
                    changes,
                    more,
                });
            }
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
            // Rows committed between pages may already have passed through
            // the notifier, so the client finishes by replaying from here.
        }
        Ok(WatchPage::Baseline {
            cursor,
            state,
            more,
        })
    }
}

async fn notify_workspace(
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    notes: &mpsc::Sender<Message>,
    mut commands: mpsc::Receiver<WatchCommand<Subscriptions>>,
) -> Result<()> {
    let mut workspace_events = server.workspace.subscribe();
    let mut subscriptions = Subscriptions {
        server: Arc::clone(server),
        watches: HashMap::new(),
        workspace: None,
        directory: None,
        observed: 0,
    };
    loop {
        tokio::select! {
            event = workspace_events.recv() => {
                match event {
                    Ok(change) => subscriptions.publish(change, notes).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => subscriptions.invalidate(notes).await?,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()); };
                let result = (command.call)(&mut subscriptions, ctx, &command.raw).await;
                let reply = json_message(&Response::new(command.id.clone(), result))?;
                let reply = if matches!(&reply, Message::Text(text) if text.len() > limits::MAX_WS_FRAME) {
                    json_message(&Response::<Value>::new(command.id, Err(Error::unavailable("subscription response exceeds the wire budget"))))?
                } else {
                    reply
                };
                outgoing.send(reply).await?;
                subscriptions.refresh_previews(notes).await?;
            }
        }
    }
}

async fn control_requests(
    mut read: mpsc::Receiver<axum::extract::ws::Utf8Bytes>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    watch_commands: mpsc::Sender<WatchCommand<Subscriptions>>,
    checkout_commands: mpsc::Sender<WatchCommand<CheckoutWatches>>,
    calls: &mut JoinSet<()>,
) -> Result<()> {
    loop {
        tokio::select! {
            _ = calls.join_next(), if !calls.is_empty() => {},
            frame = read.recv() => {
                let Some(frame) = frame else { break; };
                let request = match parse_request(frame.as_bytes()) {
                    Ok(request) => request,
                    Err(error) => {
                        outgoing.send(json_message(&Response::<Value>::new(Id::Null, Err(error.into())))?).await?;
                        continue;
                    }
                };
                match route(request.method_name()) {
                    Some(Route::Subscription(call)) => {
                        queue_watch(&watch_commands, outgoing, request, call).await?;
                    }
                    Some(Route::Checkout(call)) => {
                        queue_watch(&checkout_commands, outgoing, request, call).await?;
                    }
                    _ if calls.len() >= MAX_CONTROL_REQUESTS => {
                        outgoing.send(json_message(&Response::<Value>::new(request.id, Err(Error::unavailable("too many requests in flight"))))?).await?;
                    }
                    selected => {
                        let args = raw_params(&request).to_owned();
                        let server = Arc::clone(server);
                        let outgoing = outgoing.clone();
                        let ctx = ctx.clone();
                        let method = request.method.into_owned();
                        let id = request.id.into_owned();
                        calls.spawn(async move {
                            if let Err(error) = client_call(&server, &ctx, id, &method, &args, &outgoing, selected).await {
                                tracing::debug!(error = &error as &dyn std::error::Error, %method, "client request ended");
                            }
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

async fn queue_watch<T>(
    commands: &mpsc::Sender<WatchCommand<T>>,
    outgoing: &mpsc::Sender<Message>,
    request: crate::wire::Request<'_>,
    call: super::SessionCall<T>,
) -> Result<()> {
    let raw = raw_params(&request).to_owned();
    let id = request.id.into_owned();
    if commands
        .try_send(WatchCommand {
            id: id.clone(),
            call,
            raw,
        })
        .is_err()
    {
        outgoing
            .send(json_message(&Response::<Value>::new(
                id,
                Err(Error::unavailable(
                    "too many subscription requests in flight",
                )),
            ))?)
            .await?;
    }
    Ok(())
}

async fn checkout_requests(
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    notes: &mpsc::Sender<Message>,
    mut commands: mpsc::Receiver<WatchCommand<CheckoutWatches>>,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    let mut checkout = CheckoutWatches {
        server: Arc::clone(server),
        watches: HashMap::new(),
        pending: None,
    };
    loop {
        tokio::select! {
            result = jobs.join_next_with_id(), if !jobs.is_empty() => {
                if let Some(result) = result {
                    let id = result.map_or_else(|error: tokio::task::JoinError| error.id(), |(id, ())| id);
                    checkout.watches.retain(|_, handle| handle.id() != id);
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()); };
                let result = (command.call)(&mut checkout, ctx, &command.raw).await;
                outgoing.send(json_message(&Response::new(command.id, result))?).await?;
                if let Some(job) = checkout.pending.take() {
                    let thread = job.thread;
                    let handle = jobs.spawn(watch_checkout(Arc::clone(server), notes.clone(), job));
                    checkout.watches.insert(thread, handle);
                }
            }
        }
    }
}

impl Subscriptions {
    async fn publish(&mut self, change: Change, notes: &mpsc::Sender<Message>) -> Result<()> {
        match change {
            Change::Committed(record) => match record.thread {
                None => {
                    if let Some(watch) = &mut self.workspace
                        && record.seq > watch.seq
                    {
                        notes
                            .send(delta_frame(
                                "workspace.delta",
                                watch.stream,
                                watch.seq,
                                record.seq,
                                &[record.change.as_ref()],
                            )?)
                            .await?;
                        watch.seq = record.seq;
                    }
                }
                Some(thread) => {
                    if let Some(watch) = self.watches.get_mut(&thread)
                        && record.seq > watch.cursor.seq
                    {
                        let cursor = &mut watch.cursor;
                        notes
                            .send(delta_frame(
                                "thread.delta",
                                cursor.stream,
                                cursor.seq,
                                record.seq,
                                &record.change,
                            )?)
                            .await?;
                        cursor.seq = record.seq;
                    }
                    // A committed deletion is final for this watch. Keep the
                    // reset enqueued for the client but release the lease;
                    // otherwise deleted threads exhaust the control-request
                    // slots and later watches fail unavailable.
                    if matches!(record.binding, BindingChange::Removed) {
                        self.watches.remove(&thread);
                    }
                }
            },
            Change::Watermark(seq) => {
                self.observed = seq;
                if let Some(watch) = &mut self.workspace
                    && seq > watch.seq
                {
                    notes
                        .send(delta_frame(
                            "workspace.delta",
                            watch.stream,
                            watch.seq,
                            seq,
                            &[] as &[WorkspaceChange; 0],
                        )?)
                        .await?;
                    watch.seq = seq;
                }
                // Records published before this watermark have already been
                // sent to each watch. Advance idle thread cursors now so a
                // reconnect can resume even when their journal rows have been
                // pruned by later unrelated activity.
                for watch in self.watches.values_mut() {
                    if seq > watch.cursor.seq {
                        notes
                            .send(delta_frame(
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
            }
            Change::Live { thread, update } => {
                if let Some(watch) = self.watches.get_mut(&thread) {
                    if update.revision <= watch.live_revision {
                        return Ok(());
                    }
                    if watch.live_version == update.base
                        && update.committed <= self.observed.max(watch.cursor.seq)
                    {
                        watch.live_revision = update.revision;
                        update.delta.clone().apply(&mut watch.live);
                        watch.live_version = update.next;
                        send_preview(notes, &watch.cursor, update.delta.clone()).await?;
                    } else {
                        self.refresh_preview(thread, notes).await?;
                    }
                }
            }
            Change::Thread(thread) | Change::Settled(thread) => {
                self.refresh_preview(thread, notes).await?;
            }
            Change::Harnesses if self.workspace.is_some() => {
                send_note(notes, Notification::HarnessesChanged(Empty {})).await?;
            }
            Change::Harnesses => {}
        }
        Ok(())
    }

    async fn refresh_previews(&mut self, notes: &mpsc::Sender<Message>) -> Result<()> {
        for (&thread, watch) in &mut self.watches {
            refresh_preview(&self.server.workspace, self.observed, thread, watch, notes).await?;
        }
        Ok(())
    }

    async fn refresh_preview(
        &mut self,
        thread: ThreadId,
        notes: &mpsc::Sender<Message>,
    ) -> Result<()> {
        if let Some(watch) = self.watches.get_mut(&thread) {
            refresh_preview(&self.server.workspace, self.observed, thread, watch, notes).await?;
        }
        Ok(())
    }

    async fn invalidate_directory(&mut self, notes: &mpsc::Sender<Message>) -> Result<()> {
        if let Some(watch) = self.workspace.take() {
            notes
                .send(delta_frame(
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

    async fn invalidate(&mut self, notes: &mpsc::Sender<Message>) -> Result<()> {
        self.invalidate_directory(notes).await?;
        for (_, watch) in self.watches.drain() {
            let cursor = watch.cursor;
            notes
                .send(delta_frame(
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

async fn refresh_preview(
    workspace: &crate::workspace::Workspace,
    observed: u64,
    thread: ThreadId,
    watch: &mut ThreadWatch,
    notes: &mpsc::Sender<Message>,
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
    notes: &mpsc::Sender<Message>,
    cursor: &WatchCursor,
    delta: viz_protocol::LiveDelta,
) -> Result<()> {
    notes
        .send(delta_frame(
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

/// The WebSocket owns the jobs, so closing it releases every checkout watch.
pub(super) struct CheckoutWatches {
    server: Arc<Server>,
    watches: HashMap<ThreadId, AbortHandle>,
    /// Start the job after sending its snapshot so deltas cannot overtake it.
    pending: Option<CheckoutWatch>,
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

async fn watch_checkout(
    server: Arc<Server>,
    outgoing: mpsc::Sender<Message>,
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
    let mut timer = tokio::time::interval(Duration::from_secs(3));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    if !push_git_status(&server, &outgoing, &repo, &mut previous).await {
        return;
    }
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = timer.tick(), if watch.is_none() => {},
            result = async { watch.as_mut().expect("watch present").changed(&cancel).await }, if watch.is_some() => {
                match result {
                    Ok(()) => {}
                    Err(viz_git::Error::Cancelled) => break,
                    Err(error) => {
                        tracing::warn!(%thread, error = &error as &dyn std::error::Error, "checkout watcher failed, polling for Git changes");
                        watch = None;
                    }
                }
            },
            event = changes.recv() => {
                match event {
                    Ok(Change::Committed(record)) if record.thread == Some(thread) => {
                        match &record.binding {
                            BindingChange::Directory(path) if path != &cwd => {}
                            BindingChange::Removed => {
                                let _ = send_note(&outgoing, git_delta(&mut previous, None)).await;
                                break;
                            }
                            _ => continue,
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
                    let _ = send_note(&outgoing, git_delta(&mut previous, None)).await;
                    break;
                }
            }
        }
        if !push_git_status(&server, &outgoing, &repo, &mut previous).await {
            break;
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
    outgoing: &mpsc::Sender<Message>,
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

async fn client_call(
    server: &Server,
    ctx: &CallCtx,
    id: Id<'_>,
    method: &str,
    raw: &str,
    outgoing: &mpsc::Sender<Message>,
    selected: Option<Route>,
) -> Result<()> {
    let call = server.call(ctx, method, raw, selected);
    let result = if viz_protocol::publishes_revision(method) {
        // The revision after the call covers the call's own writes; the
        // client waits for its replica to reach it.
        call.await.and_then(|value| {
            let rev = server.workspace.revision();
            crate::wire::encode(viz_protocol::Revisioned { rev, value })
        })
    } else {
        call.await
    };
    outgoing
        .send(json_message(&Response::new(id, result))?)
        .await?;
    Ok(())
}

/// Proxies a user to peer `environment`: dials it before answering the
/// upgrade, so a failure is the upgrade's error, then forwards frames both
/// ways. The `101` describes the peer, as a direct connection would.
pub(super) async fn proxy(
    server: Arc<Server>,
    ws: WebSocketUpgrade,
    environment: String,
    principal: Principal,
) -> HttpResponse {
    let Some(peer) = server.peers.get(&environment) else {
        return super::refuse(
            StatusCode::NOT_FOUND,
            &[],
            format!("unknown environment {environment}"),
        );
    };
    let identity = viz_rpc::PeerIdentity {
        source: &server.peers.local,
        delegation: false,
    };
    let dialed = tokio::select! {
        () = server.stop.cancelled() => {
            return super::refuse(StatusCode::SERVICE_UNAVAILABLE, &[], "the server is stopping".into());
        }
        dialed = viz_rpc::dial(&peer.endpoint, Some(&environment), Some(identity)) => dialed,
    };
    let (link, hello) = match dialed {
        Ok(pair) => pair,
        Err(error) => {
            // Relay what the caller needs to classify the failure as if it
            // had dialed the peer itself.
            let headers = match &error {
                viz_rpc::Error::Protocol { server } => {
                    vec![(upgrade::PROTOCOL, server.to_string())]
                }
                viz_rpc::Error::Environment { actual, .. } => {
                    vec![(upgrade::ENVIRONMENT, actual.clone())]
                }
                _ => Vec::new(),
            };
            let status = if error.is_permanent() {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::BAD_GATEWAY
            };
            return super::refuse(status, &headers, viz_rpc::report(&error));
        }
    };
    if !server.peers.reachable(&environment) {
        server.peers.wake(&environment);
    }
    let response = ws.on_upgrade(move |socket| async move {
        if let Err(error) = forward_peer(socket, link, &server, principal).await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "proxied client disconnected"
            );
        }
    });
    super::with_hello(response, &hello)
}

async fn forward_peer(
    socket: WebSocket,
    link: viz_rpc::Socket,
    server: &Server,
    principal: Principal,
) -> Result<()> {
    let ctx = CallCtx::operator(principal);
    let (peer_write, peer_read) = link.split();
    session::run(socket, &server.stop, async |mut from_client, to_client, _notes_to_client, content_to_client| {
        session::run_split(
            peer_write,
            peer_read,
            || PeerMessage::Ping(bytes::Bytes::new()),
            &server.stop,
            async |from_peer, to_peer, _notes_to_peer, content_to_peer| {
                let upstream = async {
                    while let Some(text) = from_client.control.recv().await {
                        if let Ok(request) = parse_request(text.as_bytes())
                            && request.method == ListEnvironments::NAME
                        {
                            let result = server
                                .call(
                                    &ctx,
                                    request.method_name(),
                                    raw_params(&request),
                                    route(request.method_name()),
                                )
                                .await;
                            to_client
                                .send(json_message(&Response::new(request.id, result))?)
                                .await?;
                        } else {
                            to_peer.send(PeerMessage::Text(text.as_str().into())).await?;
                        }
                    }
                    Ok::<(), SessionError>(())
                };
                tokio::select! {
                    result = upstream => result,
                    result = forward(from_client.content, content_to_peer, PeerMessage::Binary) => result,
                    result = forward(from_peer.control, to_client.clone(), Message::Text) => result,
                    result = forward(from_peer.content, content_to_client, Message::Binary) => result,
                }
            },
        )
        .await
    })
    .await
}

async fn forward<T, M>(
    mut incoming: mpsc::Receiver<T>,
    outgoing: mpsc::Sender<M>,
    message: impl Fn(T) -> M,
) -> Result<()> {
    while let Some(frame) = incoming.recv().await {
        outgoing
            .send(message(frame))
            .await
            .map_err(|_| SessionError::Disconnected)?;
    }
    Ok(())
}
