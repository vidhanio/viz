//! In-process viz-rpc protocol server and fixtures for client integration
//! tests.

#![expect(
    dead_code,
    reason = "shared test support exposes helpers used by several test binaries"
)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use tokio::{
    net::{UnixListener, UnixStream},
    sync::{broadcast, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use viz_client::{
    ClientOptions, ClientState, Endpoint, ExponentialBuilder, SocketPath, WorkspaceClient,
    protocol::{
        BotInfo, Entry, EntryCursor, EntryData, EntryId, EntryPage, Event, FileEntry,
        HarnessCapabilities, HarnessInfo, HarnessOption, HarnessPresence, HarnessProbeState, Hello,
        OptionCategory, OptionChoice, OptionKind, PROTOCOL_VERSION, Prompt, Request, Response,
        RpcError, SendOutcome, StreamOverlay, SubscriptionId, ThreadBaseline, ThreadDetail,
        ThreadEvent, ThreadId, ThreadStatus, ThreadSummary, TurnId, TurnOrigin, TurnStatus,
        TurnSummary, WaitOutcome, WorkspaceSnapshot, methods,
    },
};
use viz_rpc::{Connection, EventSender, IncomingRequest, Responder};

/// Per-thread server state.
#[derive(Debug, Clone)]
pub struct ThreadData {
    pub detail: ThreadDetail,
    pub entries: Vec<Entry>,
    pub turns: Vec<TurnSummary>,
    /// In-flight stream inlined into each subscribe baseline.
    pub overlay: Option<StreamOverlay>,
    /// Actor revision reported by each subscribe baseline.
    pub revision: u64,
}

impl ThreadData {
    pub const fn new(summary: ThreadSummary) -> Self {
        Self {
            detail: sample_detail(summary),
            entries: Vec::new(),
            turns: Vec::new(),
            overlay: None,
            revision: 0,
        }
    }
}

/// The subscription a connection minted for one thread, and the revision of
/// the last thread event it pushed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPoint {
    pub subscription_id: SubscriptionId,
    pub revision: u64,
}

#[expect(
    clippy::disallowed_types,
    reason = "a brief synchronous lock shared by one test connection and its control handle; never held across .await"
)]
type Subscriptions = Arc<std::sync::Mutex<BTreeMap<ThreadId, SyncPoint>>>;

#[expect(
    clippy::disallowed_types,
    reason = "a brief synchronous lock tracking active test connections; never held across .await"
)]
type ActiveConnections = Arc<std::sync::Mutex<Vec<broadcast::Sender<()>>>>;

#[expect(
    clippy::disallowed_types,
    reason = "a brief synchronous lock shared by test connections for queued subscribe gates; never held across .await"
)]
type SubscribeGates = Arc<std::sync::Mutex<VecDeque<watch::Receiver<bool>>>>;

/// Tags `change` with the thread's subscription and its next revision.
fn next_thread_event(
    subscriptions: &Subscriptions,
    thread_id: &ThreadId,
    change: ThreadEvent,
) -> Event {
    let point = subscriptions
        .lock()
        .expect("subscriptions lock")
        .get_mut(thread_id)
        .map(|point| {
            point.revision += 1;
            point.clone()
        })
        .expect("thread is subscribed on this connection");
    Event::Thread {
        subscription_id: point.subscription_id,
        revision: point.revision,
        thread_id: thread_id.clone(),
        change,
    }
}

/// Mutable server behavior read by each connection handler.
#[derive(Debug, Clone)]
pub struct ServerData {
    pub environment: String,
    pub server_instance_id: String,
    pub snapshot: WorkspaceSnapshot,
    pub threads: BTreeMap<ThreadId, ThreadData>,
    pub page_size: usize,
    pub files: Vec<FileEntry>,
    pub send_result: Result<SendOutcome, RpcError>,
    pub subscribe_gate: Option<watch::Receiver<bool>>,
    pub subscribe_gates: SubscribeGates,
    pub subscribe_errors: BTreeMap<ThreadId, RpcError>,
    pub subscribe_wrong_response: BTreeSet<ThreadId>,
    pub subscribe_events: BTreeMap<ThreadId, Vec<ThreadEvent>>,
    pub subscribe_events_before_response: BTreeMap<ThreadId, Vec<ThreadEvent>>,
    pub thread_get_errors: BTreeMap<ThreadId, RpcError>,
    pub thread_get_gate: Option<watch::Receiver<bool>>,
    pub send_gate: Option<watch::Receiver<bool>>,
    pub entries_gate: Option<watch::Receiver<bool>>,
    pub snapshot_gate: Option<watch::Receiver<bool>>,
    pub wait_gate: Option<watch::Receiver<bool>>,
    pub unsubscribe_gate: Option<watch::Receiver<bool>>,
    pub log: Option<mpsc::UnboundedSender<Request>>,
}

impl ServerData {
    pub fn new(thread: ThreadSummary) -> Self {
        let snapshot = sample_snapshot(vec![thread.clone()], Vec::new());
        let mut threads = BTreeMap::new();
        let id = thread.id.clone();
        threads.insert(id, ThreadData::new(thread));
        Self {
            environment: "test".into(),
            server_instance_id: "test-instance".into(),
            snapshot,
            threads,
            page_size: 100,
            files: Vec::new(),
            send_result: Err(RpcError::unavailable("no send configured")),
            subscribe_gate: None,
            subscribe_gates: Arc::default(),
            subscribe_errors: BTreeMap::new(),
            subscribe_wrong_response: BTreeSet::new(),
            subscribe_events: BTreeMap::new(),
            subscribe_events_before_response: BTreeMap::new(),
            thread_get_errors: BTreeMap::new(),
            thread_get_gate: None,
            send_gate: None,
            entries_gate: None,
            snapshot_gate: None,
            wait_gate: None,
            unsubscribe_gate: None,
            log: None,
        }
    }

    pub fn add_thread(&mut self, thread: ThreadSummary) -> &mut ThreadData {
        let id = thread.id.clone();
        if !self
            .snapshot
            .threads
            .iter()
            .any(|existing| existing.id == id)
        {
            self.snapshot.threads.push(thread.clone());
        }
        self.threads.insert(id.clone(), ThreadData::new(thread));
        self.threads.get_mut(&id).expect("inserted thread")
    }

    pub fn thread_mut(&mut self, id: &ThreadId) -> &mut ThreadData {
        self.threads.get_mut(id).expect("thread fixture")
    }

    pub fn set_page(&mut self, id: &ThreadId, entries: Vec<Entry>, turns: Vec<TurnSummary>) {
        let thread = self.thread_mut(id);
        thread.entries = entries;
        thread.turns = turns;
    }

    pub fn push_subscribe_gate(&self, gate: watch::Receiver<bool>) {
        self.subscribe_gates
            .lock()
            .expect("subscribe gates lock")
            .push_back(gate);
    }
}

/// Sample harness catalog with one model option.
pub fn sample_harness() -> HarnessInfo {
    HarnessInfo {
        id: "echo".into(),
        name: "Echo".into(),
        default: true,
        options: vec![HarnessOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some(OptionCategory::Model),
            kind: OptionKind::Select {
                value: "sonnet".into(),
                choices: vec![
                    OptionChoice {
                        value: "claude-sonnet-4".into(),
                        name: "Claude Sonnet 4".into(),
                        description: None,
                        group: Some("Anthropic".into()),
                    },
                    OptionChoice {
                        value: "claude-opus-4".into(),
                        name: "Claude Opus 4".into(),
                        description: None,
                        group: Some("Anthropic".into()),
                    },
                ],
            },
        }],
        commands: Vec::new(),
        probe_state: HarnessProbeState::Ready,
        capabilities: HarnessCapabilities::default(),
        model_thinking: BTreeMap::new(),
    }
}

pub fn sample_bot(handle: &str, name: &str, home_thread: ThreadId) -> BotInfo {
    BotInfo {
        handle: handle.into(),
        name: name.into(),
        home_thread,
        avatar: None,
        discord_connected: false,
    }
}

pub fn sample_thread(id: ThreadId, title: &str) -> ThreadSummary {
    ThreadSummary {
        id,
        title: title.into(),
        repo: "/repo".into(),
        cwd: "/repo".into(),
        worktree: None,
        harness: Some("echo".into()),
        settings: viz_client::protocol::ThreadSettings {
            model: Some("sonnet".into()),
            ..viz_client::protocol::ThreadSettings::default()
        },
        parent: None,
        bot: None,
        archived: false,
        unread: false,
        status: ThreadStatus::Idle,
        updated_at: 1_700_000_000_000,
    }
}

pub const fn sample_detail(summary: ThreadSummary) -> ThreadDetail {
    ThreadDetail {
        summary,
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Ready,
    }
}

pub fn sample_snapshot(threads: Vec<ThreadSummary>, bots: Vec<BotInfo>) -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        threads,
        pinned_repos: Vec::new(),
        harnesses: vec![sample_harness()],
        bots,
        subscriptions: Vec::new(),
    }
}

pub fn sample_turn(
    thread_id: &ThreadId,
    id: TurnId,
    seq: i64,
    status: TurnStatus,
    text: &str,
) -> TurnSummary {
    TurnSummary {
        id,
        thread_id: thread_id.clone(),
        seq,
        status,
        prompt: Prompt {
            text: text.into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: None,
        usage: None,
        created_at: 1_700_000_000_000 + seq,
        ended_at: status.is_terminal().then_some(1_700_000_000_500 + seq),
    }
}

pub const fn sample_entry(
    seq: i64,
    id: EntryId,
    thread_id: ThreadId,
    turn_id: Option<TurnId>,
    data: EntryData,
) -> Entry {
    Entry {
        seq,
        id,
        thread_id,
        turn_id,
        data,
        created_at: 1_700_000_000_000 + seq,
    }
}

/// Connection controls for the currently accepted server connection.
pub struct ConnectionControl {
    events: EventSender,
    close: broadcast::Sender<()>,
    subscriptions: Subscriptions,
}

impl ConnectionControl {
    /// Pushes a workspace-level event.
    pub async fn push(&self, event: Event) {
        self.events.send(event).await.expect("push event");
    }

    /// Pushes `change` on the thread's current subscription at the next
    /// revision, like a thread actor would.
    pub async fn push_thread(&self, thread_id: &ThreadId, change: ThreadEvent) {
        let event = next_thread_event(&self.subscriptions, thread_id, change);
        self.push(event).await;
    }

    /// Pushes `change` tagged with an explicit subscription and revision.
    pub async fn push_thread_at(
        &self,
        thread_id: &ThreadId,
        point: SyncPoint,
        change: ThreadEvent,
    ) {
        self.push(Event::Thread {
            subscription_id: point.subscription_id,
            revision: point.revision,
            thread_id: thread_id.clone(),
            change,
        })
        .await;
    }

    /// The thread's current subscription on this connection.
    pub fn sync_point(&self, thread_id: &ThreadId) -> SyncPoint {
        self.subscriptions
            .lock()
            .expect("subscriptions lock")
            .get(thread_id)
            .cloned()
            .expect("thread is subscribed on this connection")
    }

    pub fn disconnect(self) {
        let _sent = self.close.send(());
    }
}

/// Unix-socket in-process viz-rpc server.
pub struct TestServer {
    endpoint: Endpoint,
    socket: std::path::PathBuf,
    data: watch::Sender<ServerData>,
    ready: mpsc::UnboundedReceiver<ConnectionControl>,
    ready_tx: mpsc::UnboundedSender<ConnectionControl>,
    accept_task: Option<JoinHandle<()>>,
    connections: ActiveConnections,
    _directory: tempfile::TempDir,
}

impl TestServer {
    pub fn start(data: ServerData) -> Self {
        let directory = tempfile::tempdir().expect("temporary directory");
        let socket = directory.path().join("viz.sock");
        let listener = UnixListener::bind(&socket).expect("bind test socket");
        let endpoint = Endpoint::Unix(SocketPath::new(socket.clone()).expect("socket path"));
        let (data_tx, data_rx) = watch::channel(data);
        drop(data_rx);
        let (ready_tx, ready_rx) = mpsc::unbounded_channel();
        let connections: ActiveConnections = Arc::default();
        let accept_task = spawn_accept(
            listener,
            data_tx.subscribe(),
            ready_tx.clone(),
            Arc::clone(&connections),
        );
        Self {
            endpoint,
            socket,
            data: data_tx,
            ready: ready_rx,
            ready_tx,
            accept_task: Some(accept_task),
            connections,
            _directory: directory,
        }
    }

    pub fn endpoint(&self) -> Endpoint {
        self.endpoint.clone()
    }

    pub fn update(&self, data: ServerData) {
        self.data.send_replace(data);
    }

    pub fn snapshot_data(&self) -> ServerData {
        self.data.borrow().clone()
    }

    pub async fn next_connection(&mut self) -> ConnectionControl {
        tokio::time::timeout(Duration::from_secs(5), self.ready.recv())
            .await
            .expect("connection accepted before timeout")
            .expect("accept loop alive")
    }

    #[must_use]
    pub fn active_connection_count(&self) -> usize {
        self.connections
            .lock()
            .expect("connections lock")
            .iter()
            .filter(|close| close.receiver_count() > 0)
            .count()
    }

    /// Stops accepting and closes every active connection while keeping the
    /// socket path available for [`Self::restart`].
    pub async fn stop(&mut self) {
        if let Some(task) = self.accept_task.take() {
            task.abort();
            let _joined = task.await;
        }
        let _removed = std::fs::remove_file(&self.socket);
        let senders = {
            let mut active = self.connections.lock().expect("connections lock");
            std::mem::take(&mut *active)
        };
        for close in senders {
            let _sent = close.send(());
        }
    }

    /// Binds the same socket path again after [`Self::stop`].
    pub fn restart(&mut self) {
        let listener = UnixListener::bind(&self.socket).expect("rebind test socket");
        self.accept_task = Some(spawn_accept(
            listener,
            self.data.subscribe(),
            self.ready_tx.clone(),
            Arc::clone(&self.connections),
        ));
    }
}

fn spawn_accept(
    listener: UnixListener,
    data_rx: watch::Receiver<ServerData>,
    ready_tx: mpsc::UnboundedSender<ConnectionControl>,
    connections: ActiveConnections,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let data_rx = data_rx.clone();
            let ready_tx = ready_tx.clone();
            let connections = Arc::clone(&connections);
            tokio::spawn(async move {
                serve_connection(stream, data_rx, ready_tx, connections).await;
            });
        }
    })
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        let senders = {
            let mut active = self.connections.lock().expect("connections lock");
            std::mem::take(&mut *active)
        };
        for close in senders {
            let _sent = close.send(());
        }
    }
}

async fn serve_connection(
    stream: UnixStream,
    data_rx: watch::Receiver<ServerData>,
    ready_tx: mpsc::UnboundedSender<ConnectionControl>,
    connections: ActiveConnections,
) {
    let (connection, driver) = Connection::split(stream);
    tokio::spawn(driver);
    let (mut requests, responder, events) = connection.into_parts();
    let (close_tx, mut close_rx) = broadcast::channel(1);
    connections
        .lock()
        .expect("connections lock")
        .push(close_tx.clone());
    let subscriptions = Subscriptions::default();
    if ready_tx
        .send(ConnectionControl {
            events: events.clone(),
            close: close_tx,
            subscriptions: Arc::clone(&subscriptions),
        })
        .is_err()
    {
        return;
    }
    let mut handlers = JoinSet::new();
    loop {
        tokio::select! {
            _ = close_rx.recv() => break,
            incoming = requests.recv() => {
                let Some(incoming) = incoming else { break; };
                let data = data_rx.borrow().clone();
                if let Some(log) = &data.log {
                    let _sent = log.send(incoming.request.clone());
                }
                let responder = responder.clone();
                let events = events.clone();
                let subscriptions = Arc::clone(&subscriptions);
                handlers.spawn(async move {
                    reply(incoming, data, responder, events, subscriptions).await;
                });
            }
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
        }
    }
    handlers.abort_all();
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "the test server only implements requests used by client tests"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the test server dispatch table reads clearly as one protocol switch"
)]
async fn reply(
    incoming: IncomingRequest,
    data: ServerData,
    responder: Responder,
    events: EventSender,
    subscriptions: Subscriptions,
) {
    let id = incoming.id;
    let mut follow = Vec::new();
    let mut before = Vec::new();
    let result = match incoming.request {
        Request::Hello(methods::Hello { .. }) => Ok(Response::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            environment: data.environment.clone(),
            version: "0.5.0".into(),
            server_instance_id: data.server_instance_id.clone(),
        })),
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot) => {
            wait_gate(data.snapshot_gate.as_ref()).await;
            Ok(Response::WorkspaceSnapshot(data.snapshot.clone()))
        }
        Request::SubscriptionsRefresh(methods::SubscriptionsRefresh) => {
            Ok(Response::Subscriptions {
                subscriptions: data.snapshot.subscriptions.clone(),
            })
        }
        Request::HarnessesRefresh(methods::HarnessesRefresh) | Request::HarnessesThinking(_) => {
            Ok(Response::Harnesses {
                harnesses: data.snapshot.harnesses.clone(),
            })
        }
        Request::ThreadGet(methods::ThreadGet { id: thread_id }) => {
            wait_gate(data.thread_get_gate.as_ref()).await;
            if let Some(error) = data.thread_get_errors.get(&thread_id) {
                Err(error.clone())
            } else {
                data.threads.get(&thread_id).map_or_else(
                    || Err(RpcError::not_found("missing thread")),
                    |thread| Ok(Response::Thread(Box::new(thread.detail.clone()))),
                )
            }
        }
        Request::ThreadEntries(methods::ThreadEntries {
            id: thread_id,
            cursor,
            limit,
        }) => {
            wait_gate(data.entries_gate.as_ref()).await;
            data.threads.get(&thread_id).map_or_else(
                || Err(RpcError::not_found("missing thread")),
                |thread| {
                    let limit = limit.map_or(data.page_size, |limit| {
                        usize::try_from(limit).unwrap_or(usize::MAX)
                    });
                    Ok(page_response(thread, cursor, limit))
                },
            )
        }
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread_id }) => {
            let gate = data
                .subscribe_gates
                .lock()
                .expect("subscribe gates lock")
                .pop_front();
            wait_gate(gate.as_ref().or(data.subscribe_gate.as_ref())).await;
            if data.subscribe_wrong_response.contains(&thread_id) {
                Ok(Response::Ok)
            } else if let Some(error) = data.subscribe_errors.get(&thread_id) {
                Err(error.clone())
            } else if let Some(thread) = data.threads.get(&thread_id) {
                let baseline = SyncPoint {
                    subscription_id: SubscriptionId::new(),
                    revision: thread.revision,
                };
                let mut point = baseline.clone();
                if let Some(changes) = data.subscribe_events_before_response.get(&thread_id) {
                    for change in changes {
                        point.revision += 1;
                        before.push(Event::Thread {
                            subscription_id: baseline.subscription_id.clone(),
                            revision: point.revision,
                            thread_id: thread_id.clone(),
                            change: change.clone(),
                        });
                    }
                }
                subscriptions
                    .lock()
                    .expect("subscriptions lock")
                    .insert(thread_id.clone(), point);
                follow = data
                    .subscribe_events
                    .get(&thread_id)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|change| (thread_id.clone(), change))
                    .collect();
                Ok(subscribed_response(thread, baseline, data.page_size))
            } else {
                Err(RpcError::not_found("missing thread"))
            }
        }
        Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id: thread_id }) => {
            wait_gate(data.unsubscribe_gate.as_ref()).await;
            let _removed = subscriptions
                .lock()
                .expect("subscriptions lock")
                .remove(&thread_id);
            Ok(Response::Ok)
        }
        Request::ThreadStop(methods::ThreadStop { .. }) => Ok(Response::Ok),
        Request::ThreadSend(methods::ThreadSend { .. }) => {
            wait_gate(data.send_gate.as_ref()).await;
            data.send_result.clone().map(Response::Send)
        }
        Request::ThreadWait(methods::ThreadWait { .. }) => {
            wait_gate(data.wait_gate.as_ref()).await;
            Ok(Response::Wait {
                outcome: WaitOutcome::Timeout,
            })
        }
        Request::FileBrowse(methods::FileBrowse { .. }) => Ok(Response::Files {
            entries: data.files.clone(),
        }),
        other => Err(RpcError::invalid_input(format!(
            "unhandled request: {other:?}"
        ))),
    };
    for event in before {
        if events.send(event).await.is_err() {
            return;
        }
    }
    if responder.reply(id, result).await.is_err() {
        return;
    }
    for (thread_id, change) in follow {
        let event = next_thread_event(&subscriptions, &thread_id, change);
        if events.send(event).await.is_err() {
            break;
        }
    }
}

async fn wait_gate(gate: Option<&watch::Receiver<bool>>) {
    let Some(gate) = gate else {
        return;
    };
    let mut gate = gate.clone();
    if *gate.borrow() {
        return;
    }
    let _waited = gate.wait_for(|ready| *ready).await;
}

fn subscribed_response(thread: &ThreadData, point: SyncPoint, page_size: usize) -> Response {
    let (slice, has_more) = slice_page(&thread.entries, EntryCursor::Latest, page_size);
    Response::ThreadSubscribed(ThreadBaseline {
        subscription_id: point.subscription_id,
        revision: point.revision,
        detail: Box::new(thread.detail.clone()),
        entries: slice.to_vec(),
        turns: referenced_turns(&thread.turns, slice),
        overlay: thread.overlay.clone(),
        has_more,
    })
}

fn page_response(thread: &ThreadData, cursor: EntryCursor, limit: usize) -> Response {
    let (slice, has_more) = slice_page(&thread.entries, cursor, limit);
    Response::Entries(EntryPage {
        entries: slice.to_vec(),
        turns: referenced_turns(&thread.turns, slice),
        has_more,
    })
}

fn slice_page(entries: &[Entry], cursor: EntryCursor, limit: usize) -> (&[Entry], bool) {
    match cursor {
        EntryCursor::Latest => {
            let start = entries.len().saturating_sub(limit);
            (&entries[start..], start > 0)
        }
        EntryCursor::Before { seq } => {
            let end = entries.partition_point(|entry| entry.seq < seq);
            let start = end.saturating_sub(limit);
            (&entries[start..end], start > 0)
        }
        EntryCursor::After { seq } => {
            let start = entries.partition_point(|entry| entry.seq <= seq);
            let end = (start + limit).min(entries.len());
            (&entries[start..end], end < entries.len())
        }
    }
}

fn referenced_turns(turns: &[TurnSummary], entries: &[Entry]) -> Vec<TurnSummary> {
    turns
        .iter()
        .filter(|turn| {
            entries
                .iter()
                .any(|entry| entry.turn_id.as_ref() == Some(&turn.id))
        })
        .cloned()
        .collect()
}

pub fn fast_options() -> ClientOptions {
    ClientOptions {
        reconnect: ExponentialBuilder::new()
            .with_min_delay(Duration::from_millis(5))
            .with_max_delay(Duration::from_millis(20))
            .without_max_times(),
        ..ClientOptions::default()
    }
}

pub async fn wait_for<F>(client: &WorkspaceClient, predicate: F) -> Arc<ClientState>
where
    F: Fn(&ClientState) -> bool,
{
    let mut state = client.state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let matched = {
            let current = state.borrow();
            predicate(current.as_ref())
        };
        if matched {
            let current = state.borrow();
            return Arc::clone(&current);
        }
        let now = tokio::time::Instant::now();
        assert!(now < deadline, "condition was not reached before timeout");
        tokio::time::timeout(deadline - now, state.changed())
            .await
            .expect("state change before timeout")
            .expect("client task alive");
    }
}
