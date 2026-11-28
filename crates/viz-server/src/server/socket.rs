//! WebSocket hello, peer proxying, and incremental watches.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::{AbortHandle, JoinSet},
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message as PeerMessage;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    ConnectionChannel, Delta, Empty, ListEnvironments, Method, Snapshot, StreamId, TaskId,
    ThreadChange, ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGit, WatchWorkspace, Watching,
    WorkspaceChange, WorkspaceSnapshot,
};

use super::{Server, parse_request, session};
use crate::{
    error::{Error, RequestError},
    rpc::{CallCtx, Principal},
    wire::{
        ClientKind, EntryId, Hello, HelloParams, Id, Notification, Request, Response, ThreadId,
        ThreadState, params, raw_params,
    },
    workspace::{Change, EntityChange, LiveUpdate, WatchLease},
};

const PAGE: usize = 500;
const MAX_CONTROL_REQUESTS: usize = 32;
const MAX_CHECKOUT_WATCHES: usize = 32;

pub(super) async fn connect(
    mut socket: WebSocket,
    server: Arc<Server>,
    principal: Principal,
    delegation: bool,
) -> Result<()> {
    let Some(message) = read_hello(&mut socket, &server).await? else {
        return Ok(());
    };
    let message = message.into_data();
    let request = match parse_request(&message) {
        Ok(request) if request.method == HelloParams::NAME => request,
        Ok(request) => {
            session::send_hello(
                &mut socket,
                json_message(&Response::<Value>::new(
                    request.id,
                    Err(RequestError::HelloRequired.into()),
                ))?,
                &server.stop,
            )
            .await?;
            return Ok(());
        }
        Err(error) => {
            session::send_hello(
                &mut socket,
                json_message(&Response::<Value>::new(Id::Null, Err(error.into())))?,
                &server.stop,
            )
            .await?;
            return Ok(());
        }
    };
    let params = match params::<HelloParams>(&request) {
        Ok(pair) => pair,
        Err(error) => {
            session::send_hello(
                &mut socket,
                json_message(&Response::<Value>::new(request.id, Err(error)))?,
                &server.stop,
            )
            .await?;
            return Ok(());
        }
    };
    let mut params = params;
    let hello = server.hello(&params);
    if hello.protocol.is_none() {
        session::send_hello(
            &mut socket,
            json_message(&Response::new(request.id, Ok(hello)))?,
            &server.stop,
        )
        .await?;
        return Ok(());
    }
    if let Some(environment) = params
        .environment
        .take()
        .filter(|id| *id != server.environment)
    {
        if matches!(principal, Principal::Peer(_)) {
            session::send_hello(
                &mut socket,
                json_message(&Response::<Value>::new(
                    request.id,
                    Err(Error::invalid(
                        "peer connections cannot proxy to another environment",
                    )),
                ))?,
                &server.stop,
            )
            .await?;
            return Ok(());
        }
        return proxy(socket, &server, &environment, request.id, params, principal).await;
    }
    session::send_hello(
        &mut socket,
        json_message(&Response::new(request.id, Ok(hello)))?,
        &server.stop,
    )
    .await?;
    let ctx = if delegation {
        CallCtx::delegation(principal)
    } else {
        CallCtx::websocket(principal, params.client)
    };
    match params.channel {
        ConnectionChannel::Control => local_session(socket, server, ctx).await,
        ConnectionChannel::Content => super::content::session(socket, server, ctx).await,
    }
}

async fn read_hello(socket: &mut WebSocket, server: &Server) -> Result<Option<Message>> {
    let read = async {
        loop {
            match socket.next().await.transpose()? {
                Some(Message::Ping(_)) => socket.flush().await?,
                Some(Message::Pong(_)) => {}
                Some(Message::Close(_)) | None => return Ok(None),
                message => return Ok(message),
            }
        }
    };
    tokio::select! {
        () = server.stop.cancelled() => Ok(None),
        message = timeout(session::HELLO_TIMEOUT, read) => {
            message.context("WebSocket hello deadline elapsed")?
        }
    }
}

#[derive(Serialize)]
struct NotificationFrame {
    jsonrpc: &'static str,
    #[serde(flatten)]
    notification: Notification,
}

fn notification(value: Notification) -> serde_json::Result<Message> {
    json_message(&NotificationFrame {
        jsonrpc: "2.0",
        notification: value,
    })
}

fn json_message(value: &impl Serialize) -> serde_json::Result<Message> {
    serde_json::to_string(value).map(|text| Message::Text(text.into()))
}

struct WatchCursor {
    stream: StreamId,
    seq: u64,
    last: Option<EntryId>,
    state: ThreadState,
    live_cursor: (u64, u64),
    _lease: Option<WatchLease>,
}

impl WatchCursor {
    const fn delta(&mut self, change: ThreadChange) -> Notification {
        let base = self.seq;
        self.seq += 1;
        Notification::ThreadDelta(Delta {
            stream: self.stream,
            base,
            seq: self.seq,
            change,
        })
    }
}

async fn watch_thread(
    server: &Server,
    Watch { thread, stream }: Watch,
    app: bool,
) -> Result<(WatchCursor, Snapshot<ThreadSnapshot>), Error> {
    let lease = if app {
        Some(server.workspace.open_watch(thread).await?)
    } else {
        None
    };
    let (page, last, state, live_cursor) = server.workspace.watch_snapshot(thread, PAGE).await?;
    let seq = 0;
    let snapshot = Snapshot {
        stream,
        seq,
        state: ThreadSnapshot {
            page,
            state: state.clone(),
        },
    };
    let cursor = WatchCursor {
        stream,
        seq,
        last,
        state,
        live_cursor,
        _lease: lease,
    };
    Ok((cursor, snapshot))
}

async fn watch_workspace(
    server: &Server,
    stream: StreamId,
) -> Result<Snapshot<WorkspaceSnapshot>, Error> {
    for _ in 0..16 {
        let seq = server.workspace.revision();
        let (projects, drafts, threads, tasks) = tokio::try_join!(
            server.workspace.list_projects(),
            server.workspace.list_drafts(),
            server.workspace.list_threads(None, None),
            server.tasks.list(None),
        )?;
        if seq == server.workspace.revision() {
            return Ok(Snapshot {
                stream,
                seq,
                state: WorkspaceSnapshot {
                    projects,
                    drafts,
                    threads,
                    tasks,
                },
            });
        }
        tokio::task::yield_now().await;
    }
    Err(Error::unavailable(
        "workspace changed while taking a snapshot",
    ))
}

async fn send_note(outgoing: &mpsc::Sender<Message>, value: Notification) -> Result<()> {
    outgoing
        .send(notification(value)?)
        .await
        .context("client disconnected")
}

async fn refresh_watch(
    server: &Server,
    watches: &mut HashMap<ThreadId, WatchCursor>,
    thread: ThreadId,
    outgoing: &mpsc::Sender<Message>,
) -> Result<()> {
    let Some(watch) = watches.get_mut(&thread) else {
        return Ok(());
    };
    loop {
        let (entries, state) = match server
            .workspace
            .watch_changes(thread, watch.last, PAGE)
            .await
        {
            Ok(changes) => changes,
            Err(Error::NoThread(_)) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let last = entries.last().map(|entry| entry.id).or(watch.last);
        let has_entries = !entries.is_empty();
        if has_entries {
            send_note(outgoing, watch.delta(ThreadChange::Append(entries))).await?;
        }
        watch.last = last;
        let Some((state, live_cursor)) = state else {
            continue;
        };
        watch.live_cursor = live_cursor;
        if state != watch.state {
            let mut previous = watch.state.clone();
            let previous_live = previous.live.take();
            let mut next = state.clone();
            let next_live = next.live.take();
            let note = if previous == next {
                let delta =
                    viz_protocol::LiveDelta::between(previous_live.as_ref(), next_live.as_ref());
                ThreadChange::Live(delta)
            } else {
                ThreadChange::State(Box::new(state.clone()))
            };
            send_note(outgoing, watch.delta(note)).await?;
        }
        watch.state = state;
        break;
    }
    Ok(())
}

async fn local_session(socket: WebSocket, server: Arc<Server>, ctx: CallCtx) -> Result<()> {
    let mut calls = JoinSet::new();
    let mut git_jobs = JoinSet::new();
    let result = session::run(socket, &server.stop, async |read, outgoing| {
        let (watch_commands, commands) = mpsc::channel(1);
        tokio::select! {
            result = control_requests(read, &server, &ctx, &outgoing, watch_commands, &mut calls, &mut git_jobs) => result,
            result = notify_workspace(&server, &ctx, &outgoing, commands) => result,
        }
    }).await;
    tokio::join!(calls.shutdown(), git_jobs.shutdown());
    result
}

struct WatchCommand {
    id: Id<'static>,
    request: Subscription,
    done: oneshot::Sender<()>,
}

enum Subscription {
    Thread(Watch),
    Unwatch(Unwatch),
    Workspace(WatchWorkspace),
}

async fn notify_workspace(
    server: &Server,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    mut commands: mpsc::Receiver<WatchCommand>,
) -> Result<()> {
    let mut workspace_events = server.workspace.subscribe();
    let mut watches = HashMap::new();
    let mut workspace_watch = None;
    let app = ctx
        .client
        .as_ref()
        .is_some_and(|client| client.kind == ClientKind::App);
    loop {
        tokio::select! {
            event = workspace_events.recv() => {
                if !handle_workspace_event(event, &mut workspace_events, server, &mut watches, &mut workspace_watch, outgoing).await? {
                    return Ok(());
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { return Ok(()); };
                let result = match command.request {
                    Subscription::Thread(request) => watch_thread(server, request, app).await
                        .and_then(|(cursor, snapshot)| {
                            watches.insert(request.thread, cursor);
                            crate::wire::encode(snapshot)
                        }),
                    Subscription::Unwatch(Unwatch { thread }) => {
                        watches.remove(&thread);
                        crate::wire::encode(Watching { watching: false })
                    }
                    Subscription::Workspace(WatchWorkspace { stream }) => watch_workspace(server, stream).await
                        .and_then(|snapshot| {
                            workspace_watch = Some((stream, snapshot.seq));
                            crate::wire::encode(snapshot)
                        }),
                };
                outgoing.send(json_message(&Response::new(command.id, result))?).await?;
                let _ = command.done.send(());
            }
        }
    }
}

async fn control_requests(
    mut read: mpsc::Receiver<Message>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    watch_commands: mpsc::Sender<WatchCommand>,
    calls: &mut JoinSet<()>,
    git_jobs: &mut JoinSet<()>,
) -> Result<()> {
    let mut git_watches: HashMap<ThreadId, AbortHandle> = HashMap::new();
    loop {
        tokio::select! {
            result = git_jobs.join_next_with_id(), if !git_jobs.is_empty() => {
                if let Some(result) = result {
                    let id = result.map_or_else(|error| error.id(), |(id, ())| id);
                    git_watches.retain(|_, handle| handle.id() != id);
                }
            },
            _ = calls.join_next(), if !calls.is_empty() => {},
            frame = read.recv() => {
                let Some(frame) = frame else { break; };
                let frame = frame.into_data();
                let request = match parse_request(&frame) {
                    Ok(request) => request,
                    Err(error) => {
                        outgoing.send(json_message(&Response::<Value>::new(Id::Null, Err(error.into())))?).await?;
                        continue;
                    }
                };
                match request.method_name() {
                    Watch::NAME | Unwatch::NAME | WatchWorkspace::NAME => {
                        let command = match request.method_name() {
                            Watch::NAME => ctx.require(Watch::SCOPE, Watch::NAME)
                                .and_then(|()| params(&request).map(Subscription::Thread)),
                            Unwatch::NAME => ctx.require(Unwatch::SCOPE, Unwatch::NAME)
                                .and_then(|()| params(&request).map(Subscription::Unwatch)),
                            _ => ctx.require(WatchWorkspace::SCOPE, WatchWorkspace::NAME)
                                .and_then(|()| params(&request).map(Subscription::Workspace)),
                        };
                        match command {
                            Ok(subscription) => {
                                let (done, finished) = oneshot::channel();
                                watch_commands.send(WatchCommand {
                                    id: request.id.into_owned(), request: subscription, done,
                                }).await.context("workspace notifier stopped")?;
                                finished.await?;
                            }
                            Err(error) => outgoing.send(json_message(&Response::<Value>::new(request.id, Err(error)))?).await?,
                        }
                    }
                    WatchGit::NAME | UnwatchGit::NAME => {
                        let result = match ctx.require(if request.method == WatchGit::NAME { WatchGit::SCOPE } else { UnwatchGit::SCOPE }, request.method_name()) {
                            Ok(()) => update_git_watch(server, &request, &mut git_watches).await,
                            Err(error) => Err(error),
                        };
                        let (reply, job) = match result {
                            Ok((reply, job)) => (Ok(reply), job),
                            Err(error) => (Err(error), None),
                        };
                        outgoing.send(json_message(&Response::new(request.id, reply))?).await?;
                        if let Some(job) = job {
                            let thread = job.thread;
                            let handle = git_jobs.spawn(watch_checkout(Arc::clone(server), outgoing.clone(), job));
                            git_watches.insert(thread, handle);
                        }
                    }
                    HelloParams::NAME => {
                        outgoing.send(json_message(&Response::<Value>::new(request.id, Err(Error::invalid("hello already sent"))))?).await?;
                    }
                    _ if calls.len() >= MAX_CONTROL_REQUESTS => {
                        outgoing.send(json_message(&Response::<Value>::new(request.id, Err(Error::unavailable("too many requests in flight"))))?).await?;
                    }
                    _ => {
                        let args = raw_params(&request).to_owned();
                        let server = Arc::clone(server);
                        let outgoing = outgoing.clone();
                        let ctx = ctx.clone();
                        let method = request.method.into_owned();
                        let id = request.id.into_owned();
                        calls.spawn(async move {
                            if let Err(error) = client_call(&server, &ctx, id, &method, &args, &outgoing).await {
                                tracing::debug!(%error, %method, "client request ended");
                            }
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct EventBatch {
    live_deltas: Vec<(ThreadId, Arc<LiveUpdate>)>,
    dirty_watches: HashSet<ThreadId>,
    harnesses_dirty: bool,
    entity_span: Option<(u64, u64)>,
    resync: bool,
    threads: HashMap<ThreadId, bool>,
    projects: HashMap<String, bool>,
    drafts: HashMap<viz_protocol::DraftId, bool>,
    tasks: HashMap<TaskId, bool>,
}

impl EventBatch {
    fn push(&mut self, event: Change, workspace_seq: Option<u64>) {
        match event {
            Change::Live { thread, update } => self.live_deltas.push((thread, update)),
            Change::Thread(id) | Change::Settled(id) => {
                self.dirty_watches.insert(id);
            }
            Change::Harnesses => self.harnesses_dirty = true,
            Change::Entity {
                base_rev,
                rev,
                change,
            } if workspace_seq.is_some_and(|seq| seq < rev) => {
                self.entity_span = Some(match self.entity_span {
                    Some((min_base, max_rev)) => (min_base.min(base_rev), max_rev.max(rev)),
                    None => (base_rev, rev),
                });
                match change {
                    EntityChange::ThreadUpsert(id) => {
                        self.threads.insert(id, true);
                    }
                    EntityChange::ThreadRemoved(id) => {
                        self.threads.insert(id, false);
                    }
                    EntityChange::ProjectUpsert(path) => {
                        self.projects.insert(path, true);
                    }
                    EntityChange::ProjectRemoved(path) => {
                        self.projects.insert(path, false);
                    }
                    EntityChange::DraftUpsert(id) => {
                        self.drafts.insert(id, true);
                    }
                    EntityChange::DraftRemoved(id) => {
                        self.drafts.insert(id, false);
                    }
                    EntityChange::TaskUpsert(id) => {
                        self.tasks.insert(id, true);
                    }
                    EntityChange::TaskRemoved(id) => {
                        self.tasks.insert(id, false);
                    }
                    EntityChange::Resync => self.resync = true,
                }
            }
            Change::Entity { .. } => {}
        }
    }

    fn mark_lagged(&mut self, rev: u64, watched: impl Iterator<Item = ThreadId>) {
        self.dirty_watches.extend(watched);
        self.harnesses_dirty = true;
        self.resync = true;
        self.entity_span = Some(match self.entity_span {
            Some((min_base, max_rev)) => (min_base, max_rev.max(rev)),
            None => (rev, rev),
        });
    }
}

async fn handle_workspace_event(
    event: std::result::Result<Change, broadcast::error::RecvError>,
    workspace_events: &mut broadcast::Receiver<Change>,
    server: &Server,
    watches: &mut HashMap<ThreadId, WatchCursor>,
    workspace_watch: &mut Option<(StreamId, u64)>,
    outgoing: &mpsc::Sender<Message>,
) -> Result<bool> {
    let mut batch = EventBatch::default();
    let workspace_seq = workspace_watch.map(|(_, seq)| seq);
    match event {
        Ok(change) => batch.push(change, workspace_seq),
        Err(broadcast::error::RecvError::Lagged(_)) => {
            batch.mark_lagged(server.workspace.revision(), watches.keys().copied());
        }
        Err(broadcast::error::RecvError::Closed) => return Ok(false),
    }
    for _ in 0..256 {
        match workspace_events.try_recv() {
            Ok(change) => batch.push(change, workspace_seq),
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                batch.mark_lagged(server.workspace.revision(), watches.keys().copied());
                break;
            }
            Err(broadcast::error::TryRecvError::Closed) => return Ok(false),
        }
    }
    for &(thread, ref update) in &batch.live_deltas {
        if batch.dirty_watches.contains(&thread) {
            continue;
        }
        if let Some(watch) = watches.get_mut(&thread) {
            let (revision, baseline) = watch.live_cursor;
            if update.revision <= revision {
                continue;
            }
            if update.base != baseline {
                batch.dirty_watches.insert(thread);
                continue;
            }
            let delta = update.delta.clone();
            delta.clone().apply(&mut watch.state.live);
            watch.live_cursor = (update.revision, update.next);
            send_note(outgoing, watch.delta(ThreadChange::Live(delta))).await?;
        }
    }
    for &id in &batch.dirty_watches {
        refresh_watch(server, watches, id, outgoing).await?;
    }
    if let Some((stream, current)) = workspace_watch
        && let Some((base, seq)) = batch.entity_span
        && seq > *current
    {
        let change = resolve_entity_changes(server, &batch).await?;
        send_note(
            outgoing,
            Notification::WorkspaceDelta(Delta {
                stream: *stream,
                base,
                seq,
                change,
            }),
        )
        .await?;
        *current = seq;
    }
    if workspace_watch.is_some() && batch.harnesses_dirty {
        send_note(outgoing, Notification::HarnessesChanged(Empty {})).await?;
    }
    Ok(true)
}

async fn resolve_entity_changes(
    server: &Server,
    batch: &EventBatch,
) -> Result<Vec<WorkspaceChange>> {
    if batch.resync {
        return Ok(vec![WorkspaceChange::Resync]);
    }
    let mut changes =
        Vec::with_capacity(batch.projects.len() + batch.threads.len() + batch.tasks.len());
    for (path, present) in &batch.projects {
        if *present {
            match server.workspace.read_project_opt(path).await? {
                Some(project) => changes.push(WorkspaceChange::ProjectUpsert {
                    project: Box::new(project),
                }),
                None => changes.push(WorkspaceChange::ProjectRemoved {
                    project: path.clone(),
                }),
            }
        } else {
            changes.push(WorkspaceChange::ProjectRemoved {
                project: path.clone(),
            });
        }
    }
    for (&draft, &present) in &batch.drafts {
        match present.then_some(draft) {
            Some(draft) => match server.workspace.read_draft(draft).await? {
                Some(saved) => changes.push(WorkspaceChange::DraftUpsert {
                    draft: Box::new(saved),
                }),
                None => changes.push(WorkspaceChange::DraftRemoved { draft }),
            },
            None => changes.push(WorkspaceChange::DraftRemoved { draft }),
        }
    }
    for (&thread, &present) in &batch.threads {
        if present {
            match server.workspace.read_thread_summary(thread).await? {
                Some(summary) => changes.push(WorkspaceChange::ThreadUpsert {
                    thread: Box::new(summary),
                }),
                None => changes.push(WorkspaceChange::ThreadRemoved { thread }),
            }
        } else {
            changes.push(WorkspaceChange::ThreadRemoved { thread });
        }
    }
    for (task_id, &present) in &batch.tasks {
        if present {
            match server.tasks.read_opt(task_id).await? {
                Some(task) => changes.push(WorkspaceChange::TaskUpsert {
                    task: Box::new(task),
                }),
                None => changes.push(WorkspaceChange::TaskRemoved { task: *task_id }),
            }
        } else {
            changes.push(WorkspaceChange::TaskRemoved { task: *task_id });
        }
    }
    Ok(changes)
}

struct CheckoutWatch {
    thread: ThreadId,
    repo: viz_git::Repository,
    snapshot: viz_protocol::GitSnapshot,
    changes: broadcast::Receiver<Change>,
}

/// The WebSocket owns the jobs, so closing it releases every checkout watch.
async fn update_git_watch(
    server: &Server,
    request: &Request<'_>,
    watches: &mut HashMap<ThreadId, AbortHandle>,
) -> Result<(Box<RawValue>, Option<CheckoutWatch>), Error> {
    if request.method_name() == UnwatchGit::NAME {
        let UnwatchGit { thread } = params(request)?;
        if let Some(handle) = watches.remove(&thread) {
            handle.abort();
        }
        return Ok((crate::wire::encode(Empty {})?, None));
    }
    let WatchGit { thread, stream } = params(request)?;
    if watches.len() >= MAX_CHECKOUT_WATCHES && !watches.contains_key(&thread) {
        return Err(Error::unavailable("too many checkout subscriptions"));
    }
    let changes = server.workspace.subscribe();
    let repo = server.workspace.git_repository(thread).await?;
    let status = server.workspace.git_status(&repo).await?;
    let snapshot = Snapshot {
        stream,
        seq: 0,
        state: Some(status),
    };
    let reply = crate::wire::encode(&snapshot)?;
    if let Some(previous) = watches.remove(&thread) {
        previous.abort();
    }
    Ok((
        reply,
        Some(CheckoutWatch {
            thread,
            repo,
            snapshot,
            changes,
        }),
    ))
}

async fn watch_checkout(
    server: Arc<Server>,
    outgoing: mpsc::Sender<Message>,
    CheckoutWatch {
        thread,
        mut repo,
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
                        tracing::warn!(%thread, %error, "checkout watcher failed, polling for Git changes");
                        watch = None;
                    }
                }
            },
            event = changes.recv() => {
                match event {
                    Ok(Change::Thread(id) | Change::Settled(id)) if id == thread => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => continue,
                }
                match server.workspace.git_repository(thread).await {
                    Ok(next) if next.identity() != repo.identity() => {
                        repo = next;
                        watch = open_checkout_watch(&repo, thread, &cancel).await;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = send_note(&outgoing, git_delta(&mut previous, None)).await;
                        break;
                    }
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
            tracing::warn!(%thread, %error, "checkout watcher unavailable, polling for Git changes");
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
) -> Result<()> {
    let call = server.call(ctx, method, raw);
    let result = if viz_protocol::publishes_revision(method) {
        let (result, rev) = crate::workspace::capture_revision(call).await;
        result.and_then(|value| {
            let rev = rev.ok_or_else(|| {
                Error::corrupt("mutation completed without publishing a revision")
            })?;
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

async fn connect_peer(
    server: &Server,
    environment: &str,
    id: &Id<'_>,
    params: &HelloParams,
) -> Result<(viz_client::Socket, Hello)> {
    let peer = server
        .peers
        .get(environment)
        .context("unknown environment")?;
    let frame_limit = match params.channel {
        ConnectionChannel::Control => viz_protocol::limits::MAX_WS_FRAME,
        ConnectionChannel::Content => viz_protocol::limits::MAX_CONTENT_FRAME_BYTES,
    };
    let mut link = viz_client::dial(
        &peer.endpoint,
        Some(viz_client::PeerIdentity {
            source: &server.peers.local,
            destination: environment,
            delegation: false,
        }),
        frame_limit,
    )
    .await?;
    session::send_hello(
        &mut link,
        PeerMessage::Text(
            serde_json::to_string(&viz_protocol::rpc::Request::new(
                id.clone(),
                HelloParams::NAME,
                params,
            ))?
            .into(),
        ),
        &server.stop,
    )
    .await?;
    let response = timeout(session::HELLO_TIMEOUT, link.next())
        .await?
        .context("peer closed before hello")??;
    let bytes = response.into_data();
    let result: viz_protocol::rpc::Response<'_, Hello> = serde_json::from_slice(&bytes)?;
    ensure!(result.id == *id, "peer returned the wrong request ID");
    let reply = result
        .payload
        .into_result()
        .map_err(|error| anyhow::anyhow!("peer rejected hello: {}", error.message))?;
    ensure!(
        reply.protocol == params.supported.negotiate(reply.supported)
            && reply.environment == environment,
        "peer identity or protocol changed"
    );
    Ok((link, reply))
}

async fn proxy(
    mut socket: WebSocket,
    server: &Server,
    environment: &str,
    id: Id<'_>,
    params: HelloParams,
    principal: Principal,
) -> Result<()> {
    let ctx = CallCtx::websocket(principal, params.client.clone());
    let connected = tokio::select! {
        () = server.stop.cancelled() => return Ok(()),
        result = connect_peer(server, environment, &id, &params) => result,
    };
    let (link, response) = match connected {
        Ok(pair) => pair,
        Err(error) => {
            let detail = error.to_string();
            let response = if error
                .downcast_ref::<viz_client::Error>()
                .is_some_and(viz_client::Error::is_permanent)
            {
                Error::invalid(detail)
            } else {
                Error::unavailable(detail)
            };
            session::send_hello(
                &mut socket,
                json_message(&Response::<Value>::new(id, Err(response)))?,
                &server.stop,
            )
            .await?;
            return Ok(());
        }
    };
    let channel = params.channel;
    let compatible = response.protocol.is_some();
    if compatible && !server.peers.reachable(environment) {
        server.peers.wake(environment);
    }
    session::send_hello(
        &mut socket,
        json_message(&Response::new(id, Ok(response)))?,
        &server.stop,
    )
    .await?;
    if !compatible {
        return Ok(());
    }
    let (peer_write, peer_read) = link.split();
    session::run(socket, &server.stop, async |mut from_client, to_client| {
        session::run_split(
            peer_write,
            peer_read,
            || PeerMessage::Ping(bytes::Bytes::new()),
            &server.stop,
            async |mut from_peer, to_peer| {
                let upstream = async {
                    while let Some(frame) = from_client.recv().await {
                        let bytes = match &frame {
                            Message::Text(text) => text.as_bytes(),
                            Message::Binary(bytes) => bytes,
                            _ => unreachable!("socket reader forwards data frames only"),
                        };
                        if channel == ConnectionChannel::Control
                            && let Ok(request) = parse_request(bytes)
                            && request.method == ListEnvironments::NAME
                        {
                            let result = server
                                .call(&ctx, request.method_name(), raw_params(&request))
                                .await;
                            to_client
                                .send(json_message(&Response::new(request.id, result))?)
                                .await?;
                        } else {
                            let frame = match frame {
                                Message::Text(text) => PeerMessage::Text(text.as_str().into()),
                                Message::Binary(bytes) => PeerMessage::Binary(bytes),
                                _ => unreachable!("socket reader forwards data frames only"),
                            };
                            to_peer.send(frame).await?;
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                };
                let downstream = async {
                    while let Some(frame) = from_peer.recv().await {
                        to_client.send(frame).await?;
                    }
                    Ok::<(), anyhow::Error>(())
                };
                tokio::select! {
                    result = upstream => result,
                    result = downstream => result,
                }
            },
        )
        .await
    })
    .await
}
