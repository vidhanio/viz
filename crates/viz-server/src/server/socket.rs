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
    io::{AsyncWriteExt as _, ReadHalf, WriteHalf},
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
    rpc::{CallCtx, SessionHandler},
    wire::{Id, Notification, Response, ThreadId, raw_params},
    workspace::{
        Change, WatchLease,
        journal::{BindingChange, PAGE_BYTES, Payload},
    },
};

type Result<T, E = SessionError> = std::result::Result<T, E>;

const MAX_SERVICE_REQUESTS: usize = 32;
const MAX_THREAD_WATCHES: usize = 32;
const MAX_CHECKOUT_WATCHES: usize = 32;
const WRITE_QUEUE: usize = 64;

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
    outgoing
        .send(json_line(&Note {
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

/// Serves one local client until it disconnects, writes fail, or the server
/// stops.
pub(super) async fn local_session(
    stream: UnixStream,
    server: Arc<Server>,
    ctx: CallCtx,
) -> Result<()> {
    let (read, write) = tokio::io::split(stream);
    let (outgoing, lines) = mpsc::channel(WRITE_QUEUE);
    let mut writer = tokio::spawn(write_lines(write, lines));
    let result = session(read, &server, &ctx, outgoing.clone(), &mut writer).await;
    writer.abort();
    result
}

async fn write_lines(
    mut write: WriteHalf<UnixStream>,
    mut lines: mpsc::Receiver<String>,
) -> std::io::Result<()> {
    while let Some(line) = lines.recv().await {
        write.write_all(line.as_bytes()).await?;
        write.write_all(b"\n").await?;
    }
    Ok(())
}

async fn session(
    read: ReadHalf<UnixStream>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: mpsc::Sender<String>,
    writer: &mut tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<()> {
    let mut lines = viz_rpc::Lines::new(read);
    let mut events = server.workspace.subscribe();
    let mut subscriptions = Subscriptions::new(Arc::clone(server));
    let mut checkout = CheckoutWatches::new(Arc::clone(server));
    let mut jobs = JoinSet::new();
    let mut git_jobs = JoinSet::new();
    loop {
        tokio::select! {
            () = server.stop.cancelled() => return Ok(()),
            result = &mut *writer => {
                return match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error.into()),
                    Err(error) => Err(SessionError::Io(std::io::Error::other(error))),
                };
            }
            result = jobs.join_next(), if !jobs.is_empty() => reap(result),
            result = git_jobs.join_next_with_id(), if !git_jobs.is_empty() => {
                if let Some(result) = result {
                    let id = result.map_or_else(
                        |error: tokio::task::JoinError| error.id(),
                        |(id, ())| id,
                    );
                    checkout.watches.retain(|_, handle| handle.id() != id);
                }
            }
            event = events.recv() => match event {
                Ok(change) => subscriptions.publish(change, &outgoing).await?,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    subscriptions.invalidate(&outgoing).await?;
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            line = lines.next() => {
                let Some(line) = line? else { return Ok(()) };
                let request = match parse_request(line.as_bytes()) {
                    Ok(request) => request,
                    Err(error) => {
                        send_response(&outgoing, Id::Null, Err(error.into())).await?;
                        continue;
                    }
                };
                match route(request.method_name()) {
                    Some(Route::Subscription(call)) => {
                        let raw = raw_params(&request).to_owned();
                        let result = call(&mut subscriptions, ctx, &raw).await;
                        send_response(&outgoing, request.id.into_owned(), result).await?;
                        subscriptions.refresh_previews(&outgoing).await?;
                    }
                    Some(Route::Checkout(call)) => {
                        let raw = raw_params(&request).to_owned();
                        let result = call(&mut checkout, ctx, &raw).await;
                        send_response(&outgoing, request.id.into_owned(), result).await?;
                        if let Some(job) = checkout.pending.take() {
                            let thread = job.thread;
                            let handle = git_jobs.spawn(watch_checkout(
                                Arc::clone(server),
                                outgoing.clone(),
                                job,
                            ));
                            checkout.watches.insert(thread, handle);
                        }
                    }
                    _selected if jobs.len() >= MAX_SERVICE_REQUESTS => {
                        send_response(
                            &outgoing,
                            request.id.into_owned(),
                            Err(Error::unavailable("too many requests in flight")),
                        )
                        .await?;
                    }
                    selected => {
                        let args = raw_params(&request).to_owned();
                        let method = request.method.into_owned();
                        let id = request.id.into_owned();
                        let server = Arc::clone(server);
                        let outgoing = outgoing.clone();
                        let ctx = ctx.clone();
                        jobs.spawn(async move {
                            if let Err(error) = client_call(
                                &server, &ctx, id, &method, &args, selected, &outgoing,
                            )
                            .await
                            {
                                tracing::debug!(
                                    error = &error as &dyn std::error::Error,
                                    %method,
                                    "client request ended"
                                );
                            }
                        });
                    }
                }
            }
        }
    }
}

fn reap(result: Option<std::result::Result<(), tokio::task::JoinError>>) {
    if let Some(Err(error)) = result {
        tracing::warn!(
            error = &error as &dyn std::error::Error,
            "client request task failed"
        );
    }
}

async fn send_response(
    outgoing: &mpsc::Sender<String>,
    id: Id<'_>,
    result: std::result::Result<Box<RawValue>, Error>,
) -> Result<()> {
    let line = serde_json::to_string(&Response::new(id.clone(), result))?;
    let line = if line.len() > limits::MAX_LINE_BYTES {
        serde_json::to_string(&Response::<serde_json::Value>::new(
            id,
            Err(Error::unavailable("response exceeds the wire budget")),
        ))?
    } else {
        line
    };
    outgoing.send(line).await?;
    Ok(())
}

async fn client_call(
    server: &Server,
    ctx: &CallCtx,
    id: Id<'_>,
    method: &str,
    raw: &str,
    selected: Option<Route>,
    outgoing: &mpsc::Sender<String>,
) -> Result<()> {
    let call = server.call(ctx, method, raw, selected);
    let result = if viz_protocol::publishes_revision(method) {
        call.await.and_then(|value| {
            let rev = server.workspace.revision();
            crate::wire::encode(viz_protocol::Revisioned { rev, value })
        })
    } else {
        call.await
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
        }
        Ok(WatchPage::Baseline {
            cursor,
            state,
            more,
        })
    }
}

impl Subscriptions {
    async fn publish(&mut self, change: Change, notes: &mpsc::Sender<String>) -> Result<()> {
        match change {
            Change::Committed(record) => match record.thread {
                None => {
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
                }
                Some(thread) => {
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
