//! One owning connection task and its recovery path.
//!
//! [`SessionHandle`] runs a single loop on Tokio. Each iteration dials the
//! endpoint (with exponential backoff between failures), fetches a full
//! baseline, publishes the live [`Client`], and pumps notifications until the
//! connection ends. Any disconnect, sequence gap, notification overflow, or
//! unrecoverable watch error abandons the connection; the next iteration
//! re-snapshots. There is no replay, gap repair, or second reconnect path.
//!
//! Callers receive [`SessionEvent`]s in order on the callback they pass to
//! [`SessionHandle::start`] or [`SessionHandle::spawn`]. The callback runs on
//! the session task, so it must be fast; clients forward events to their own
//! event loop.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep_until},
};
use viz_protocol::{
    Delta, Environment, GitStatus, Harness, Hello, ListEnvironments, ListHarnesses, ListQueue,
    ListRequests, Notification, Snapshot, StreamId, ThreadChange, ThreadId, ThreadSnapshot,
    ThreadState, Unwatch, UnwatchGit, Watch, WatchGit, WatchPage, WatchWorkspace, WorkspaceChange,
    WorkspaceSnapshot, limits, rpc::ErrorCode,
};

use crate::{Client, Connection, Endpoint, Error, Result, SessionId, workspace::WorkspaceReplica};

/// Wait before the first automatic reconnect attempt.
const INITIAL_RETRY: Duration = Duration::from_secs(3);

/// Longest automatic reconnect wait.
const MAX_RETRY: Duration = Duration::from_secs(60);

/// A session that stayed up this long starts its retry delay fresh.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// Active connection handles valid for [`LiveConnection::session`].
#[derive(Debug, Clone)]
pub struct LiveConnection {
    /// Identity of this connection.
    pub session: SessionId,
    /// The live request handle.
    pub client: Client,
    /// Whether workspace paths on this connection are on the local filesystem.
    pub same_host: bool,
    /// The serving environment.
    pub environment: String,
}

/// Monotonic identity for one watch request.
///
/// A request ID is allocated when a frontend asks for a watch and travels with
/// every event derived from that request. Frontends compare IDs instead of
/// thread IDs so `A1 -> B -> A2` cannot apply an answer to `A1` after `A2` was
/// requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WatchId(u64);

impl WatchId {
    /// The numeric identity, useful for logs and tests.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A thread baseline attached to the watch request that produced it.
#[derive(Debug, Clone)]
pub struct ConnectedThread {
    /// The request this baseline answers.
    pub request: WatchId,
    /// The watched thread.
    pub thread: ThreadId,
    /// Its full view and runtime state.
    pub state: Box<ThreadSnapshot>,
}

/// One watch request: the frontend's identity plus the thread to watch.
#[derive(Debug, Clone, Copy)]
struct WatchRequest {
    id: WatchId,
    thread: ThreadId,
}

/// Sequenced lifecycle and push events emitted by a [`SessionHandle`].
#[derive(Debug)]
pub enum SessionEvent {
    /// Resolved server endpoint string (emitted once at startup).
    Endpoint(String),
    /// A new connection completed its handshake and installed full baselines.
    Connected {
        /// Identity of this connection.
        session: SessionId,
        /// The server's handshake.
        hello: Hello,
        /// Whether workspace paths are local to this machine.
        same_host: bool,
        /// Every environment this server knows.
        environments: Vec<Environment>,
        /// Every harness this server knows.
        harnesses: Vec<Harness>,
        /// The full workspace baseline.
        workspace: Snapshot<WorkspaceSnapshot>,
        /// The selected thread's baseline, when it still exists.
        thread: Option<ConnectedThread>,
    },
    /// One sequenced workspace, thread, or checkout change.
    Change {
        /// Identity of the connection that produced the change.
        session: SessionId,
        /// The accepted change.
        change: Change,
    },
    /// A thread watch failed with a non-disconnect error.
    WatchThreadFailed {
        /// Identity of the connection.
        session: SessionId,
        /// The request that failed.
        request: WatchId,
        /// The thread that could not be watched.
        thread: ThreadId,
        /// The watch kept until the failed one succeeded, if any.
        previous: Option<ThreadId>,
        /// Why the watch failed.
        error: Error,
    },
    /// A checkout watch failed with a non-disconnect error.
    WatchGitFailed {
        /// Identity of the connection.
        session: SessionId,
        /// The request that failed.
        request: WatchId,
        /// The thread whose checkout could not be watched.
        thread: ThreadId,
        /// Why the watch failed.
        error: Error,
    },
    /// A connection attempt failed or an established session dropped.
    Disconnected {
        /// Why the connection ended.
        error: Error,
        /// Whether the connection had reached [`SessionEvent::Connected`].
        was_connected: bool,
    },
    /// Configuration or runtime startup error before dialing.
    Fatal(String),
}

/// Accepted state changes emitted by the session loop.
#[derive(Debug)]
pub enum Change {
    /// Sequenced workspace changes.
    Workspace {
        /// The workspace revision after these changes.
        seq: u64,
        /// The ordered changes.
        changes: Vec<WorkspaceChange>,
    },
    /// A full replacement for the watched thread.
    ThreadSnapshot {
        /// The watch request this baseline answers.
        request: WatchId,
        /// The watched thread.
        thread: ThreadId,
        /// Its full view and runtime state.
        state: Box<ThreadSnapshot>,
    },
    /// One change to the watched thread.
    Thread {
        /// The watch request this change belongs to.
        request: WatchId,
        /// The watched thread.
        thread: ThreadId,
        /// The change.
        change: ThreadChange,
    },
    /// A checkout status change for the watched thread.
    Git {
        /// The checkout watch request this status belongs to.
        request: WatchId,
        /// The watched thread.
        thread: ThreadId,
        /// The checkout status, or `None` when it could not be read.
        status: Option<GitStatus>,
    },
    /// The server's harness list changed.
    Harnesses,
}

/// Instructions from a [`SessionHandle`] to its connection task.
#[derive(Debug)]
enum Control {
    WatchThread(WatchRequest),
    UnwatchThread,
    WatchGit(WatchRequest),
    UnwatchGit,
    SwitchEnvironment {
        environment: String,
        thread: Option<WatchRequest>,
    },
    Reconnect,
}

/// Handle to the background connection task.
#[derive(Clone)]
pub struct SessionHandle {
    /// The loop this handle drives; `None` when detached.
    attached: Option<Attached>,
    /// The connection the session loop has up, which it alone publishes.
    live: watch::Receiver<Option<LiveConnection>>,
    /// Allocates watch identities shared by every clone of this handle.
    next_watch: Arc<AtomicU64>,
}

#[derive(Clone)]
struct Attached {
    control: mpsc::UnboundedSender<Control>,
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("attached", &self.attached.is_some())
            .field("connected", &self.live().is_some())
            .finish_non_exhaustive()
    }
}

impl Default for SessionHandle {
    fn default() -> Self {
        Self::detached()
    }
}

impl SessionHandle {
    /// A handle with no loop, for headless models and detached previews.
    #[must_use]
    pub fn detached() -> Self {
        let (_, live) = watch::channel(None);
        Self {
            attached: None,
            live,
            next_watch: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Starts a session loop on the current Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime.
    #[must_use]
    pub fn start(
        endpoint: Result<Endpoint>,
        selected: Option<ThreadId>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Self {
        let runtime = tokio::runtime::Handle::current();
        let (handle, wiring) = Self::attach(runtime.clone());
        let session = Session::new(
            wiring,
            Init {
                on_event: Box::new(on_event),
                endpoint: endpoint.map_err(|error| crate::report(&error)),
                selected: selected.map(|thread| handle.request(thread)),
                first: None,
            },
        );
        runtime.spawn(session.run());
        handle
    }

    /// Starts a session loop on a dedicated thread and runtime.
    ///
    /// The returned receiver yields once after the first connection attempt
    /// resolves. Dropping it does not stop the loop.
    #[must_use]
    pub fn spawn(
        endpoint: std::result::Result<Endpoint, String>,
        selected: Option<ThreadId>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> (Self, std::sync::mpsc::Receiver<()>) {
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "could not start the connection runtime"
                );
                on_event(SessionEvent::Fatal(format!(
                    "Couldn’t start the connection thread: {error}"
                )));
                if let Err(error) = first_tx.send(()) {
                    tracing::debug!(%error, "the session startup waiter was dropped");
                }
                return (Self::detached(), first_rx);
            }
        };
        let (handle, wiring) = Self::attach(runtime.handle().clone());
        let session = Session::new(
            wiring,
            Init {
                on_event: Box::new(on_event),
                endpoint,
                selected: selected.map(|thread| handle.request(thread)),
                first: Some(first_tx),
            },
        );
        if let Err(error) = std::thread::Builder::new()
            .name(format!("viz-client-{}", std::process::id()))
            .spawn(move || runtime.block_on(session.run()))
        {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "could not start the connection thread"
            );
            return (Self::detached(), first_rx);
        }
        (handle, first_rx)
    }

    fn attach(runtime: tokio::runtime::Handle) -> (Self, Wiring) {
        let (control, receiver) = mpsc::unbounded_channel();
        let (live, receiver_live) = watch::channel(None);
        (
            Self {
                attached: Some(Attached { control, runtime }),
                live: receiver_live,
                next_watch: Arc::new(AtomicU64::new(1)),
            },
            Wiring {
                control: receiver,
                live,
            },
        )
    }

    /// The connection this loop currently has up.
    #[must_use]
    pub fn live(&self) -> Option<LiveConnection> {
        self.live.borrow().clone()
    }

    /// The runtime the connection task runs on.
    #[must_use]
    pub fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.attached
            .as_ref()
            .map(|attached| attached.runtime.clone())
    }

    /// Watches `thread`, replacing the previous watch after the new baseline
    /// arrives. Returns the identity carried by that request's events.
    #[must_use]
    pub fn watch_thread(&self, thread: ThreadId) -> WatchId {
        let request = self.request(thread);
        self.send(Control::WatchThread(request));
        request.id
    }

    /// Stops watching the selected thread.
    pub fn unwatch_thread(&self) {
        self.send(Control::UnwatchThread);
    }

    /// Watches the checkout of `thread`. Returns the identity carried by that
    /// request's events.
    #[must_use]
    pub fn watch_git(&self, thread: ThreadId) -> WatchId {
        let request = self.request(thread);
        self.send(Control::WatchGit(request));
        request.id
    }

    /// Stops watching the selected checkout.
    pub fn unwatch_git(&self) {
        self.send(Control::UnwatchGit);
    }

    /// Switches environments and optionally selects a thread there.
    pub fn switch_environment(&self, environment: String, thread: Option<ThreadId>) {
        self.send(Control::SwitchEnvironment {
            environment,
            thread: thread.map(|thread| self.request(thread)),
        });
    }

    /// Reconnects now instead of waiting out the retry delay.
    pub fn reconnect(&self) {
        self.send(Control::Reconnect);
    }

    fn request(&self, thread: ThreadId) -> WatchRequest {
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        WatchRequest {
            id: WatchId(id),
            thread,
        }
    }

    fn send(&self, control: Control) {
        let Some(attached) = &self.attached else {
            return;
        };
        if let Err(error) = attached.control.send(control) {
            tracing::debug!(%error, "the session loop has stopped");
        }
    }
}

/// The receiver and publisher a session loop owns.
struct Wiring {
    control: mpsc::UnboundedReceiver<Control>,
    live: watch::Sender<Option<LiveConnection>>,
}

/// What starts a session loop.
struct Init {
    on_event: Box<dyn Fn(SessionEvent) + Send + Sync>,
    endpoint: std::result::Result<Endpoint, String>,
    selected: Option<WatchRequest>,
    first: Option<std::sync::mpsc::Sender<()>>,
}

/// Everything one connection loop owns.
struct Session {
    control: mpsc::UnboundedReceiver<Control>,
    live: watch::Sender<Option<LiveConnection>>,
    on_event: Box<dyn Fn(SessionEvent) + Send + Sync>,
    first: Option<std::sync::mpsc::Sender<()>>,
    endpoint: std::result::Result<Endpoint, String>,
    environment: Option<String>,
    selected: Option<WatchRequest>,
    git: Option<WatchRequest>,
    identity: SessionId,
    stream: u64,
    retry: Duration,
}

/// Which loop owns the request handle, or why it ended.
enum Ended {
    /// The handle was dropped.
    Quit,
    /// The user chose another environment.
    SwitchEnvironment {
        environment: String,
        thread: Option<WatchRequest>,
    },
    /// The user asked to reconnect now.
    Reconnect,
    /// The connection is unusable and should be re-snapshotted.
    Lost(Error),
    /// The baseline could not be installed.
    SetupFailed(Error),
}

/// Outcome of one dial attempt.
enum Dialed {
    /// The handle was dropped.
    Quit,
    /// Try again, possibly after `at`.
    Retry(Option<Instant>),
    /// A live connection is ready to run.
    Connected(Connection),
}

/// Cursors for one live connection.
struct LiveState {
    session: SessionId,
    workspace_stream: StreamId,
    workspace_seq: u64,
    thread: Option<WatchedThread>,
    git: Option<WatchedGit>,
}

#[derive(Clone, Copy)]
struct WatchedThread {
    request: WatchRequest,
    cursor: WatchCursor,
}

impl WatchedThread {
    fn advance(&mut self, stream: StreamId, base: u64, seq: u64) -> std::result::Result<(), Ended> {
        if self.cursor.advances(stream, base, seq) {
            Ok(())
        } else {
            Err(Ended::Lost(Error::Closed(
                "the thread watch lost its place".into(),
            )))
        }
    }
}

#[derive(Clone, Copy)]
struct WatchedGit {
    request: WatchRequest,
    cursor: WatchCursor,
}

/// Position of one live watch stream.
#[derive(Clone, Copy)]
struct WatchCursor {
    stream: StreamId,
    seq: u64,
}

impl WatchCursor {
    const fn new(stream: StreamId, seq: u64) -> Self {
        Self { stream, seq }
    }

    /// Accepts a delta that advances this cursor to `seq`.
    fn advances(&mut self, stream: StreamId, base: u64, seq: u64) -> bool {
        if stream != self.stream || base != self.seq || seq <= self.seq {
            return false;
        }
        self.seq = seq;
        true
    }

    /// Whether a live delta reuses the current sequence instead of advancing.
    fn is_current(&self, stream: StreamId, base: u64, seq: u64) -> bool {
        stream == self.stream && base == self.seq && seq == self.seq
    }
}

/// Everything a fresh connection starts with, before it becomes live.
struct Established {
    environments: Vec<Environment>,
    harnesses: Vec<Harness>,
    workspace: Snapshot<WorkspaceSnapshot>,
    selected: Option<WatchRequest>,
    thread: Option<(WatchRequest, Baseline<ThreadSnapshot>)>,
    state: LiveState,
    stream: u64,
}

/// One thread baseline with the stream allocated for it.
struct Baseline<T> {
    stream: StreamId,
    seq: u64,
    state: T,
}

impl Session {
    fn new(wiring: Wiring, init: Init) -> Self {
        Self {
            control: wiring.control,
            live: wiring.live,
            on_event: init.on_event,
            first: init.first,
            endpoint: init.endpoint,
            environment: None,
            selected: init.selected,
            git: None,
            identity: SessionId(0),
            stream: 1,
            retry: INITIAL_RETRY,
        }
    }

    async fn run(mut self) {
        let endpoint = match &self.endpoint {
            Ok(endpoint) => endpoint.clone(),
            Err(detail) => {
                self.emit(SessionEvent::Fatal(detail.clone()));
                self.signal();
                return;
            }
        };
        self.emit(SessionEvent::Endpoint(endpoint.to_string()));

        let mut retry_at = Some(Instant::now());
        loop {
            if !self.wait_for_retry(&mut retry_at).await {
                self.signal();
                return;
            }
            let connection = match self.dial(&endpoint).await {
                Dialed::Quit => return,
                Dialed::Retry(at) => {
                    retry_at = at;
                    continue;
                }
                Dialed::Connected(connection) => connection,
            };
            let connected_at = Instant::now();
            match self.drive(connection).await {
                Ended::Quit => return,
                Ended::SwitchEnvironment {
                    environment,
                    thread,
                } => {
                    self.environment = Some(environment);
                    self.selected = thread;
                    self.git = None;
                    self.retry = INITIAL_RETRY;
                    retry_at = Some(Instant::now());
                }
                Ended::Reconnect => {
                    self.retry = INITIAL_RETRY;
                    retry_at = Some(Instant::now());
                }
                Ended::Lost(error) => {
                    self.failed(error, true);
                    if connected_at.elapsed() >= STABLE_AFTER {
                        self.retry = INITIAL_RETRY;
                    }
                    retry_at = Some(self.schedule_retry());
                }
                Ended::SetupFailed(error) => {
                    let permanent = error.is_permanent();
                    self.failed(error, false);
                    self.signal();
                    retry_at = (!permanent).then(|| self.schedule_retry());
                }
            }
        }
    }

    /// Dials once while staying responsive to controls that replace the
    /// attempt.
    async fn dial(&mut self, endpoint: &Endpoint) -> Dialed {
        let environment = self.environment.clone();
        let mut connect = Box::pin(Client::connect(endpoint, environment.as_deref()));
        let connection = loop {
            tokio::select! {
                result = &mut connect => break result,
                control = self.control.recv() => {
                    let Some(control) = control else {
                        self.signal();
                        return Dialed::Quit;
                    };
                    if self.idle_control(control) {
                        return Dialed::Retry(Some(Instant::now()));
                    }
                }
            }
        };
        match connection {
            Ok(connection) => Dialed::Connected(connection),
            Err(error) => {
                let permanent = error.is_permanent();
                self.failed(error, false);
                self.signal();
                Dialed::Retry((!permanent).then(|| self.schedule_retry()))
            }
        }
    }

    /// Waits for the next retry deadline, or forever for a user action when
    /// the last failure was permanent.
    ///
    /// Returns `false` when the handle was dropped.
    async fn wait_for_retry(&mut self, retry_at: &mut Option<Instant>) -> bool {
        if let Some(deadline) = *retry_at {
            loop {
                tokio::select! {
                    () = sleep_until(deadline) => return true,
                    control = self.control.recv() => {
                        let Some(control) = control else {
                            return false;
                        };
                        if self.idle_control(control) {
                            *retry_at = None;
                            return true;
                        }
                    }
                }
            }
        }
        while let Some(control) = self.control.recv().await {
            if self.idle_control(control) {
                return true;
            }
        }
        false
    }

    /// Applies a control received while no connection is live. Returns
    /// whether it should trigger a dial now.
    fn idle_control(&mut self, control: Control) -> bool {
        match control {
            Control::WatchThread(request) => {
                self.selected = Some(request);
                false
            }
            Control::UnwatchThread => {
                self.selected = None;
                false
            }
            Control::WatchGit(request) => {
                self.git = Some(request);
                false
            }
            Control::UnwatchGit => {
                self.git = None;
                false
            }
            Control::SwitchEnvironment {
                environment,
                thread,
            } => {
                self.environment = Some(environment);
                self.selected = thread;
                self.git = None;
                self.retry = INITIAL_RETRY;
                true
            }
            Control::Reconnect => {
                self.retry = INITIAL_RETRY;
                true
            }
        }
    }

    fn schedule_retry(&mut self) -> Instant {
        let deadline = Instant::now() + self.retry;
        self.retry = self.retry.saturating_mul(2).min(MAX_RETRY);
        deadline
    }

    /// Runs one connection from handshake to loss.
    async fn drive(&mut self, connection: Connection) -> Ended {
        let client = connection.client.clone();
        let established = match self.setup(&client).await {
            Ok(established) => established,
            Err(ended) => return ended,
        };
        self.selected = established.selected;
        self.stream = established.stream;
        self.identity = SessionId(self.identity.0.wrapping_add(1).max(1));
        let Established {
            environments,
            harnesses,
            workspace,
            thread,
            state,
            ..
        } = established;
        let state = LiveState {
            session: self.identity,
            ..state
        };
        let live = LiveConnection {
            session: state.session,
            client: client.clone(),
            same_host: connection.same_host,
            environment: connection.hello.environment.clone(),
        };
        self.publish(Some(live));
        self.emit(SessionEvent::Connected {
            session: state.session,
            hello: connection.hello.clone(),
            same_host: connection.same_host,
            environments,
            harnesses,
            workspace,
            thread: thread.map(|(request, baseline)| ConnectedThread {
                request: request.id,
                thread: request.thread,
                state: Box::new(baseline.state),
            }),
        });
        self.signal();
        self.run_connection(client, connection.notifications, state)
            .await
    }

    /// Establishes baselines, cancelling the attempt if a control replaces it.
    async fn setup(&mut self, client: &Client) -> std::result::Result<Established, Ended> {
        let mut stream = self.stream;
        let mut setup = Box::pin(establish(client, self.selected, &mut stream));
        let established = tokio::select! {
            result = &mut setup => result,
            control = self.control.recv() => {
                let Some(control) = control else {
                    client.close();
                    self.signal();
                    return Err(Ended::Quit);
                };
                let _immediate = self.idle_control(control);
                client.close();
                return Err(Ended::Reconnect);
            }
        };
        match established {
            Ok(established) => Ok(established),
            Err(error) => {
                client.close();
                Err(Ended::SetupFailed(error))
            }
        }
    }

    /// Watches Git, then pumps changes until this connection ends.
    async fn run_connection(
        &mut self,
        client: Client,
        mut notifications: viz_rpc::Notifications,
        mut state: LiveState,
    ) -> Ended {
        let mut result = if let Some(request) = self.git {
            self.watch_git(&client, &mut state, request).await
        } else {
            Ok(())
        };
        if result.is_ok() {
            result = self.pump(&client, &mut state, &mut notifications).await;
        }
        client.close();
        self.publish(None);
        match result {
            Ok(()) => Ended::Quit,
            Err(ended) => ended,
        }
    }

    /// Pumps notifications and controls until the connection ends.
    async fn pump(
        &mut self,
        client: &Client,
        state: &mut LiveState,
        notifications: &mut viz_rpc::Notifications,
    ) -> std::result::Result<(), Ended> {
        loop {
            tokio::select! {
                notification = notifications.recv() => {
                    let Some(notification) = notification else {
                        let reason = client
                            .close_reason()
                            .unwrap_or_else(|| "the notification stream ended".into());
                        return Err(Ended::Lost(Error::Closed(reason)));
                    };
                    self.notification(client, state, notification).await?;
                }
                control = self.control.recv() => {
                    let Some(control) = control else {
                        return Ok(());
                    };
                    self.control(client, state, control).await?;
                }
            }
        }
    }

    async fn notification(
        &self,
        client: &Client,
        state: &mut LiveState,
        notification: Notification,
    ) -> std::result::Result<(), Ended> {
        match notification {
            Notification::WorkspaceDelta(delta) => {
                self.workspace_delta(state, delta)?;
            }
            Notification::ThreadDelta(delta) => {
                self.thread_delta(client, state, delta).await?;
            }
            Notification::GitDelta(delta) => {
                self.git_delta(state, delta)?;
            }
            Notification::HarnessesChanged(_) => {
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::Harnesses,
                });
            }
        }
        Ok(())
    }

    fn workspace_delta(
        &self,
        state: &mut LiveState,
        delta: Delta<Vec<WorkspaceChange>>,
    ) -> std::result::Result<(), Ended> {
        if delta.stream != state.workspace_stream {
            return Ok(());
        }
        if delta.base != state.workspace_seq || delta.seq <= state.workspace_seq {
            return Err(Ended::Lost(Error::Closed(
                "the workspace watch lost its place".into(),
            )));
        }
        state.workspace_seq = delta.seq;
        if !delta.change.is_empty() {
            self.emit(SessionEvent::Change {
                session: state.session,
                change: Change::Workspace {
                    seq: delta.seq,
                    changes: delta.change,
                },
            });
        }
        Ok(())
    }

    async fn thread_delta(
        &self,
        client: &Client,
        state: &mut LiveState,
        delta: Delta<ThreadChange>,
    ) -> std::result::Result<(), Ended> {
        let Some(mut watched) = state.thread else {
            return Ok(());
        };
        if delta.stream != watched.cursor.stream {
            return Ok(());
        }
        match delta.change {
            ThreadChange::Live(update) => {
                // Live deltas reuse the baseline sequence instead of advancing
                // it.
                if !watched
                    .cursor
                    .is_current(delta.stream, delta.base, delta.seq)
                {
                    return Err(Ended::Lost(Error::Closed(
                        "the thread watch lost its place".into(),
                    )));
                }
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::Thread {
                        request: watched.request.id,
                        thread: watched.request.thread,
                        change: ThreadChange::Live(update),
                    },
                });
            }
            ThreadChange::Cursor => {
                watched.advance(delta.stream, delta.base, delta.seq)?;
                state.thread = Some(watched);
            }
            ThreadChange::Reset => {
                return Err(Ended::Lost(Error::Closed(
                    "the thread watch was reset".into(),
                )));
            }
            ThreadChange::State(value) => {
                watched.advance(delta.stream, delta.base, delta.seq)?;
                self.thread_state(client, state, watched, value).await?;
            }
            ThreadChange::Upsert(change) => {
                watched.advance(delta.stream, delta.base, delta.seq)?;
                state.thread = Some(watched);
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::Thread {
                        request: watched.request.id,
                        thread: watched.request.thread,
                        change: ThreadChange::Upsert(change),
                    },
                });
            }
        }
        Ok(())
    }

    async fn thread_state(
        &self,
        client: &Client,
        state: &mut LiveState,
        watched: WatchedThread,
        mut value: Box<ThreadState>,
    ) -> std::result::Result<(), Ended> {
        match value
            .hydrate_thread_state(client, watched.request.thread)
            .await
        {
            Ok(()) => {
                state.thread = Some(watched);
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::Thread {
                        request: watched.request.id,
                        thread: watched.request.thread,
                        change: ThreadChange::State(value),
                    },
                });
                Ok(())
            }
            // The thread was deleted between the change and its hydration; the
            // workspace watch reports the removal.
            Err(error) if is_missing(&error) => {
                state.thread = Some(watched);
                Ok(())
            }
            Err(error) => Err(Ended::Lost(error)),
        }
    }

    fn git_delta(
        &self,
        state: &mut LiveState,
        delta: Delta<Option<GitStatus>>,
    ) -> std::result::Result<(), Ended> {
        let Some(mut watched) = state.git else {
            return Ok(());
        };
        if delta.stream != watched.cursor.stream {
            return Ok(());
        }
        if !watched.cursor.advances(delta.stream, delta.base, delta.seq) {
            return Err(Ended::Lost(Error::Closed(
                "the checkout watch lost its place".into(),
            )));
        }
        state.git = Some(watched);
        self.emit(SessionEvent::Change {
            session: state.session,
            change: Change::Git {
                request: watched.request.id,
                thread: watched.request.thread,
                status: delta.change,
            },
        });
        Ok(())
    }

    async fn control(
        &mut self,
        client: &Client,
        state: &mut LiveState,
        control: Control,
    ) -> std::result::Result<(), Ended> {
        match control {
            Control::WatchThread(request) => self.watch_thread(client, state, request).await,
            Control::UnwatchThread => self.unwatch_thread(client, state).await,
            Control::WatchGit(request) => self.watch_git(client, state, request).await,
            Control::UnwatchGit => self.unwatch_git(client, state).await,
            Control::SwitchEnvironment {
                environment,
                thread,
            } => Err(Ended::SwitchEnvironment {
                environment,
                thread,
            }),
            Control::Reconnect => Err(Ended::Reconnect),
        }
    }

    async fn watch_thread(
        &mut self,
        client: &Client,
        state: &mut LiveState,
        request: WatchRequest,
    ) -> std::result::Result<(), Ended> {
        let previous = state.thread.map(|watched| watched.request);
        let stream = next_stream(&mut self.stream);
        match watch_thread_baseline(client, request, stream).await {
            Ok(baseline) => {
                state.thread = Some(WatchedThread {
                    request,
                    cursor: WatchCursor::new(baseline.stream, baseline.seq),
                });
                self.selected = Some(request);
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::ThreadSnapshot {
                        request: request.id,
                        thread: request.thread,
                        state: Box::new(baseline.state),
                    },
                });
                if let Some(previous) =
                    previous.filter(|previous| previous.thread != request.thread)
                {
                    self.stop_watching(client, previous.thread).await?;
                }
                Ok(())
            }
            Err(error) if is_closed(&error) => Err(Ended::Lost(error)),
            Err(error) => {
                self.emit(SessionEvent::WatchThreadFailed {
                    session: state.session,
                    request: request.id,
                    thread: request.thread,
                    previous: previous.map(|previous| previous.thread),
                    error,
                });
                Ok(())
            }
        }
    }

    async fn unwatch_thread(
        &mut self,
        client: &Client,
        state: &mut LiveState,
    ) -> std::result::Result<(), Ended> {
        self.selected = None;
        let Some(watched) = state.thread.take() else {
            return Ok(());
        };
        match client
            .request(&Unwatch {
                thread: watched.request.thread,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(error @ Error::Closed(_)) => Err(Ended::Lost(error)),
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "could not release the thread watch"
                );
                Ok(())
            }
        }
    }

    /// Installs a checkout watch. A non-transport error is reported without
    /// taking the workspace offline; the previous watch stays installed,
    /// including when the server does not know the replacement thread.
    async fn watch_git(
        &mut self,
        client: &Client,
        state: &mut LiveState,
        request: WatchRequest,
    ) -> std::result::Result<(), Ended> {
        let previous = state.git;
        match client
            .request(&WatchGit {
                stream: next_stream(&mut self.stream),
                thread: request.thread,
            })
            .await
        {
            Ok(snapshot) => {
                state.git = Some(WatchedGit {
                    request,
                    cursor: WatchCursor::new(snapshot.stream, snapshot.seq),
                });
                self.git = Some(request);
                self.emit(SessionEvent::Change {
                    session: state.session,
                    change: Change::Git {
                        request: request.id,
                        thread: request.thread,
                        status: snapshot.state,
                    },
                });
                if let Some(previous) =
                    previous.filter(|previous| previous.request.thread != request.thread)
                {
                    self.stop_watching_git(client, previous.request.thread)
                        .await?;
                }
                Ok(())
            }
            Err(error) if is_closed(&error) => Err(Ended::Lost(error)),
            Err(error) => {
                self.git = previous.map(|previous| previous.request);
                state.git = previous;
                self.emit(SessionEvent::WatchGitFailed {
                    session: state.session,
                    request: request.id,
                    thread: request.thread,
                    error,
                });
                Ok(())
            }
        }
    }

    async fn unwatch_git(
        &mut self,
        client: &Client,
        state: &mut LiveState,
    ) -> std::result::Result<(), Ended> {
        self.git = None;
        let Some(watched) = state.git.take() else {
            return Ok(());
        };
        match client
            .request(&UnwatchGit {
                thread: watched.request.thread,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(error @ Error::Closed(_)) => Err(Ended::Lost(error)),
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "could not release the checkout watch"
                );
                Ok(())
            }
        }
    }

    /// Releases a thread watch that is no longer current.
    async fn stop_watching(
        &self,
        client: &Client,
        thread: ThreadId,
    ) -> std::result::Result<(), Ended> {
        match client.request(&Unwatch { thread }).await {
            Ok(_) => Ok(()),
            Err(error @ Error::Closed(_)) => Err(Ended::Lost(error)),
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "could not release the previous thread watch"
                );
                Ok(())
            }
        }
    }

    /// Releases a checkout watch that is no longer current.
    async fn stop_watching_git(
        &self,
        client: &Client,
        thread: ThreadId,
    ) -> std::result::Result<(), Ended> {
        match client.request(&UnwatchGit { thread }).await {
            Ok(_) => Ok(()),
            Err(error @ Error::Closed(_)) => Err(Ended::Lost(error)),
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "could not release the previous checkout watch"
                );
                Ok(())
            }
        }
    }

    fn failed(&self, error: Error, was_connected: bool) {
        self.emit(SessionEvent::Disconnected {
            error,
            was_connected,
        });
    }

    fn publish(&self, live: Option<LiveConnection>) {
        self.live.send_replace(live);
    }

    fn signal(&mut self) {
        if let Some(first) = self.first.take()
            && let Err(error) = first.send(())
        {
            tracing::debug!(%error, "the session startup waiter was dropped");
        }
    }

    fn emit(&self, event: SessionEvent) {
        (self.on_event)(event);
    }
}

/// Fetches the environment, harness, workspace, and selected-thread baselines
/// for a new connection.
async fn establish(
    client: &Client,
    selected: Option<WatchRequest>,
    stream: &mut u64,
) -> Result<Established> {
    let (harness_list, environment_list) = tokio::try_join!(
        client.request(&ListHarnesses {}),
        client.request(&ListEnvironments {}),
    )?;
    let harnesses = harness_list.harnesses;
    let environments = environment_list.environments;
    let workspace = workspace_baseline(client).await?;
    let mut selection = selected;
    let thread = match selected {
        Some(request) => {
            let watch_stream = next_stream(stream);
            match watch_thread_baseline(client, request, watch_stream).await {
                Ok(baseline) => Some((request, baseline)),
                Err(error) if is_missing(&error) => {
                    selection = None;
                    None
                }
                Err(error) => return Err(error),
            }
        }
        None => None,
    };
    let state = LiveState {
        session: SessionId(0),
        workspace_stream: workspace.stream,
        workspace_seq: workspace.seq,
        thread: thread.as_ref().map(|(request, baseline)| WatchedThread {
            request: *request,
            cursor: WatchCursor::new(baseline.stream, baseline.seq),
        }),
        git: None,
    };
    Ok(Established {
        environments,
        harnesses,
        workspace,
        selected: selection,
        thread,
        state,
        stream: *stream,
    })
}

/// Requests one bounded thread baseline and hydrates its request and queue
/// pages. Older history stays behind `page.before` for on-demand paging.
async fn watch_thread_baseline(
    client: &Client,
    request: WatchRequest,
    stream: StreamId,
) -> Result<Baseline<ThreadSnapshot>> {
    match client
        .request(&Watch {
            thread: request.thread,
            stream,
            since: None,
        })
        .await?
    {
        WatchPage::Baseline {
            cursor,
            state,
            more: false,
        } => {
            let mut state = state;
            state
                .state
                .hydrate_thread_state(client, request.thread)
                .await?;
            Ok(Baseline {
                stream,
                seq: cursor.seq,
                state,
            })
        }
        WatchPage::Baseline { more: true, .. } => Err(Error::Closed(
            "the server returned a partial thread baseline".into(),
        )),
        WatchPage::Replay { .. } | WatchPage::Reset => Err(Error::Closed(
            "the server did not return a thread baseline".into(),
        )),
    }
}

/// Allocates the next client-side watch stream.
const fn next_stream(stream: &mut u64) -> StreamId {
    *stream = stream.wrapping_add(1);
    StreamId(*stream)
}

/// Reads a full workspace baseline, then opens the live subscription from its
/// cursor so no change between the first page and the subscription is lost.
async fn workspace_baseline(client: &Client) -> Result<Snapshot<WorkspaceSnapshot>> {
    let stream = StreamId(1);
    let mut replica = WorkspaceReplica::default();
    let mut next = false;
    let mut since = None;
    loop {
        match client
            .request(&WatchWorkspace {
                stream,
                since,
                next,
            })
            .await?
        {
            WatchPage::Baseline {
                cursor,
                state,
                more,
            } => {
                replica.apply_batch(cursor.seq, state);
                next = more;
                if !more {
                    since = Some(cursor);
                }
            }
            WatchPage::Replay {
                cursor,
                changes,
                more,
            } => {
                replica.apply_batch(cursor.seq, changes);
                if !more {
                    return Ok(Snapshot {
                        stream,
                        seq: cursor.seq,
                        state: replica.snapshot(),
                    });
                }
                since = Some(cursor);
            }
            WatchPage::Reset => {
                return Err(Error::Closed(
                    "the workspace watch was reset during setup".into(),
                ));
            }
        }
    }
}

/// Paging for thread state that arrives with only its first pages.
pub trait HydrateThreadState {
    /// Fills the remaining request and queue pages for `thread`.
    fn hydrate_thread_state<'a>(
        &'a mut self,
        client: &'a Client,
        thread: ThreadId,
    ) -> impl Future<Output = Result<()>> + Send + 'a;
}

impl HydrateThreadState for ThreadState {
    #[expect(
        clippy::manual_async_fn,
        reason = "an async trait method cannot promise a Send future"
    )]
    fn hydrate_thread_state<'a>(
        &'a mut self,
        client: &'a Client,
        thread: ThreadId,
    ) -> impl Future<Output = Result<()>> + Send + 'a {
        async move {
            if self.requests_next.is_none() && self.queue_next.is_none() {
                return Ok(());
            }
            let mut requests = self.requests.clone();
            let mut requests_next = self.requests_next;
            while let Some(after) = requests_next {
                let page = client
                    .request(&ListRequests {
                        thread,
                        after: Some(after),
                        limit: Some(limits::MAX_PAGE_LIMIT),
                    })
                    .await?;
                requests.extend(page.requests);
                requests_next = page.next;
            }
            let mut queue = self.queue.clone();
            let mut queue_next = self.queue_next;
            while let Some(after) = queue_next {
                let page = client
                    .request(&ListQueue {
                        thread,
                        after: Some(after),
                        limit: Some(limits::MAX_PAGE_LIMIT),
                    })
                    .await?;
                queue.extend(page.inputs);
                queue_next = page.next;
            }
            self.requests = requests;
            self.requests_next = requests_next;
            self.queue = queue;
            self.queue_next = queue_next;
            Ok(())
        }
    }
}

const fn is_missing(error: &Error) -> bool {
    matches!(
        error,
        Error::Rpc {
            code: ErrorCode::NOT_FOUND,
            ..
        }
    )
}

const fn is_closed(error: &Error) -> bool {
    matches!(error, Error::Closed(_))
}
