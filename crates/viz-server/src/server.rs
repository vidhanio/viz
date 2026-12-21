//! Daemon lifecycle: configuration, listeners, and graceful shutdown.

mod settings;

use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::{self, ErrorKind},
    net::SocketAddr,
    ops::ControlFlow,
    os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{
    StreamExt as _,
    stream::{Repeat, Zip, repeat},
};
use settings::{EnvironmentId, ServerSettings};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{broadcast, mpsc},
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_stream::{
    StreamMap,
    wrappers::{BroadcastStream, errors::BroadcastStreamRecvError},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::ProcessTracker;
use viz_config::{Component, ConfigFile, SocketPath, StateRoot, default_socket};
use viz_protocol::{
    Event, Request, Response, RpcError, SubscriptionId, ThreadBaseline, ThreadId, methods,
};
use viz_rpc::{Connection, EventSender, IncomingRequest, Responder};

use crate::{
    agents::Agents,
    api::Rpc,
    bots::{self, Bots},
    catalog::{CatalogTiming, HarnessCatalog},
    store::{Store, StoreError},
    subscriptions::Subscriptions,
    threads::{
        DEFAULT_CANCEL_GRACE, Harnesses, Revisioned, Subscription, ThreadBus, Threads,
        ThreadsConfig, ThreadsError, WORKSPACE_CAPACITY,
    },
    worktrees::ManagedWorktrees,
};

const SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(100);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(5);
const MAX_IN_FLIGHT_REQUESTS: usize = 32;
/// Long waits get their own bound so they never occupy the request slots.
const MAX_IN_FLIGHT_WAITS: usize = 256;

/// Why the server could not start or keep running.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Bots(#[from] bots::Error),
    #[error(transparent)]
    Threads(#[from] ThreadsError),
    #[error("{0}")]
    Refused(String),
}

fn io_error(context: &'static str, path: &Path, source: &io::Error) -> ServeError {
    ServeError::Refused(format!("{context} {}: {source}", path.display()))
}

/// A running server with bound listeners and supervised connection tasks.
#[derive(Debug)]
pub struct Server {
    cancel: CancellationToken,
    tasks: TaskTracker,
    threads: Threads,
    _state_lock: File,
}

impl Server {
    /// Loads `config`, claims the state directory, and binds listeners.
    ///
    /// # Errors
    /// Returns [`ServeError`] on invalid configuration or startup failure.
    #[expect(
        clippy::too_many_lines,
        reason = "startup wiring reads in order from config to spawned tasks"
    )]
    pub async fn start(config: Option<&Path>) -> Result<Self, ServeError> {
        let mut file = ConfigFile::load(config)?;
        let mut settings: ServerSettings = file.section(Component::Server)?;
        settings.validate_harness_ids()?;
        let config_path = file
            .explicit_path()
            .map(|path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        let pinned_repos = file.pinned_repos()?;
        let environment = EnvironmentId::parse(
            settings
                .environment
                .take()
                .unwrap_or_else(|| "local".to_owned()),
        )?;
        let socket = settings.socket.map_or_else(default_socket, Ok)?;
        let state = StateRoot::new(settings.state_dir)?;
        let state_dir = state.environment(environment.as_str());
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)
            .map_err(|source| io_error("creating state directory", &state_dir, &source))?;
        let state_lock = lock_state_dir(&state_dir)?;
        let (unix, cleanup) = prepare_listener(&socket).await?;
        let tailnet = match settings.tailnet {
            Some(tailnet) => Some((
                TcpListener::bind(tailnet.listen).await.map_err(|source| {
                    ServeError::Refused(format!(
                        "binding tailnet listener at {}: {source}",
                        tailnet.listen
                    ))
                })?,
                tailnet.localapi,
            )),
            None => None,
        };
        let harnesses = std::mem::take(&mut settings.harnesses);
        let default_harness = settings.default_harness.take().or_else(|| {
            (harnesses.len() == 1)
                .then(|| harnesses.keys().next().cloned())
                .flatten()
        });
        let subscription_harnesses = harnesses.clone();
        let harnesses = Harnesses {
            configs: harnesses,
            default: default_harness,
        };
        let cancel = CancellationToken::new();
        let tasks = TaskTracker::new();
        let processes = ProcessTracker::new();
        let (workspace, _) = broadcast::channel(WORKSPACE_CAPACITY);
        let timing = CatalogTiming {
            boot_grace: Duration::from_millis(settings.boot_grace_ms),
            admission_wait: Duration::from_millis(settings.harness_wait_ms),
            probe_settle: Duration::from_millis(settings.probe_settle_ms),
        };
        let catalog = HarnessCatalog::new(
            harnesses.configs.clone(),
            harnesses.default.clone(),
            state.environment("probe"),
            workspace.clone(),
            processes.clone(),
            cancel.clone(),
            tasks.clone(),
            timing,
        );
        catalog.start_startup();
        let idle_timeout_secs = settings.idle_timeout_secs;
        let max_idle_harnesses = settings.max_idle_harnesses;
        let cleanup_cancel = cancel.clone();
        let cleanup_tasks = tasks.clone();
        let cleanup_processes = processes.clone();
        let started: Result<Self, ServeError> = async move {
            let startup_deadline = tokio::time::Instant::now() + timing.boot_grace;
            catalog.wait_for_startup(timing.boot_grace).await;
            let store = Store::open(state_dir.join("viz.sqlite")).await?;
            let interrupted = store.mark_running_interrupted().await?;
            if interrupted > 0 {
                tracing::info!(interrupted, "marked running turns interrupted");
            }
            let worktrees_dir = state.environment("worktrees");
            let worktrees = ManagedWorktrees::open(worktrees_dir.clone())
                .await
                .map_err(|source| {
                    io_error("creating worktrees directory", &worktrees_dir, &source)
                })?;
            worktrees.sweep(&store.list_threads().await?).await;
            let (bus, lifecycle) = ThreadBus::new();
            let (bots, discord_replies) =
                Bots::open(config, &state, store.clone(), &catalog, startup_deadline).await?;
            let threads = Threads::new(
                store.clone(),
                ThreadsConfig {
                    harnesses,
                    idle_timeout: Duration::from_secs(idle_timeout_secs),
                    max_idle_harnesses,
                    cancel_grace: DEFAULT_CANCEL_GRACE,
                    worktrees: worktrees.clone(),
                    config_path,
                    bot_homes: Some(bots.homes()),
                    catalog: catalog.clone(),
                },
                bus.clone(),
                cancel.clone(),
                tasks.clone(),
                workspace.clone(),
                processes.clone(),
            );
            let agents = Agents::new(
                store.clone(),
                threads.clone(),
                &environment.0,
                config,
                cancel.clone(),
                tasks.clone(),
            )
            .map_err(ServeError::Refused)?;
            let subscriptions = Subscriptions::spawn(
                &subscription_harnesses,
                threads.workspace_sender(),
                cancel.clone(),
                &tasks,
            );
            let rpc = Arc::new(Rpc::new(
                store,
                environment.0,
                uuid::Uuid::now_v7().to_string(),
                pinned_repos,
                threads.clone(),
                catalog.clone(),
                bots.clone(),
                agents,
                worktrees,
                subscriptions,
            ));
            let server = Self {
                cancel,
                tasks,
                threads: threads.clone(),
                _state_lock: state_lock,
            };
            server.tasks.spawn(bots.run(
                threads,
                discord_replies,
                lifecycle,
                server.cancel.clone(),
                server.tasks.clone(),
            ));
            server.spawn_listeners(
                Listeners {
                    unix,
                    cleanup,
                    tailnet,
                },
                rpc,
            );
            if let Err(error) = sd_notify::notify(&[sd_notify::NotifyState::Ready]) {
                tracing::warn!(%error, "notifying service manager of readiness");
            }
            Ok(server)
        }
        .await;
        match started {
            Ok(server) => Ok(server),
            Err(error) => {
                cleanup_cancel.cancel();
                cleanup_tasks.close();
                cleanup_tasks.wait().await;
                cleanup_processes.shutdown(Duration::from_secs(3)).await;
                Err(error)
            }
        }
    }

    /// Stops accepting connections, drains tasks, and removes any owned socket.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;
        self.threads.shutdown().await;
    }

    fn spawn_listeners(&self, listeners: Listeners, rpc: Arc<Rpc>) {
        let cancel = self.cancel.clone();
        let tasks = self.tasks.clone();
        let _accept = tasks.clone().spawn(async move {
            let Listeners {
                unix,
                cleanup,
                tailnet,
            } = listeners;
            let _cleanup = cleanup;
            let mut backoff = ACCEPT_BACKOFF_MIN;
            loop {
                let accepted = tokio::select! {
                    () = cancel.cancelled() => break,
                    accepted = accept_next(&unix, tailnet.as_ref()) => accepted,
                };
                let accepted = match accepted {
                    Ok(accepted) => {
                        backoff = ACCEPT_BACKOFF_MIN;
                        accepted
                    }
                    Err(error) => {
                        tracing::warn!(%error, "accepting RPC connection");
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            () = sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                        continue;
                    }
                };
                let _connection = match accepted {
                    Accepted::Local(stream) => {
                        tasks.spawn(serve_connection(stream, Arc::clone(&rpc), cancel.clone()))
                    }
                    Accepted::Tailnet(stream, peer, localapi) => {
                        tasks.spawn(serve_tailnet_connection(
                            stream,
                            peer,
                            localapi,
                            Arc::clone(&rpc),
                            cancel.clone(),
                        ))
                    }
                };
            }
        });
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Runs the server in the foreground until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`ServeError`] if startup fails or signal handlers cannot be
/// installed.
pub fn serve(config: Option<&Path>) -> Result<(), ServeError> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| ServeError::Refused(format!("starting Tokio runtime: {error}")))?;
    runtime.block_on(async move {
        let mut interrupt = signal(SignalKind::interrupt())
            .map_err(|error| ServeError::Refused(format!("installing signal handler: {error}")))?;
        let mut terminate = signal(SignalKind::terminate())
            .map_err(|error| ServeError::Refused(format!("installing signal handler: {error}")))?;
        let server = Server::start(config).await?;
        tokio::select! {
            _signal = interrupt.recv() => {}
            _signal = terminate.recv() => {}
        }
        server.shutdown().await;
        Ok(())
    })
}

struct Listeners {
    unix: UnixListener,
    cleanup: Option<SocketCleanup>,
    tailnet: Option<(TcpListener, SocketPath)>,
}

enum Accepted {
    Local(UnixStream),
    Tailnet(TcpStream, SocketAddr, SocketPath),
}

async fn accept_next(
    unix: &UnixListener,
    tailnet: Option<&(TcpListener, SocketPath)>,
) -> io::Result<Accepted> {
    if let Some((listener, localapi)) = tailnet {
        tokio::select! {
            accepted = unix.accept() => accepted.map(|(stream, _)| Accepted::Local(stream)),
            accepted = listener.accept() => accepted.map(|(stream, peer)| {
                Accepted::Tailnet(stream, peer, localapi.clone())
            }),
        }
    } else {
        unix.accept()
            .await
            .map(|(stream, _)| Accepted::Local(stream))
    }
}

async fn serve_tailnet_connection(
    stream: TcpStream,
    peer: SocketAddr,
    localapi: SocketPath,
    rpc: Arc<Rpc>,
    cancel: CancellationToken,
) {
    let admitted = tokio::select! {
        () = cancel.cancelled() => return,
        admitted = viz_rpc::tailnet::accept(stream, &localapi) => admitted,
    };
    match admitted {
        Ok(stream) => serve_connection(stream, rpc, cancel).await,
        Err(error) => tracing::debug!(%error, %peer, "tailnet connection refused"),
    }
}

async fn serve_connection<S>(stream: S, rpc: Arc<Rpc>, cancel: CancellationToken)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (connection, driver) = Connection::split(stream);
    let (requests, responder, events) = connection.into_parts();
    let owner = ConnectionOwner {
        requests,
        responder,
        events,
        workspace: BroadcastStream::new(rpc.workspace_events()),
        threads: ThreadFeeds::default(),
        inflight: JoinSet::new(),
        waits: JoinSet::new(),
    };
    let owner_cancel = cancel.child_token();
    tokio::pin!(driver);
    tokio::select! {
        () = cancel.cancelled() => {}
        () = &mut driver => {}
        () = owner.run(rpc, owner_cancel) => {}
    }
}

enum Admission {
    Ordinary,
    Wait,
}

/// One subscription's actor events, each paired with the subscription id it
/// is forwarded under. The id lives and dies with its stream.
type Feed = Zip<Repeat<SubscriptionId>, BroadcastStream<Revisioned>>;

/// This connection's thread subscriptions, at most one per thread.
#[derive(Default)]
struct ThreadFeeds {
    streams: StreamMap<ThreadId, Feed>,
}

impl ThreadFeeds {
    /// Subscribes to `events` under `id`, replacing any earlier subscription
    /// to the same thread.
    fn insert(
        &mut self,
        thread_id: ThreadId,
        id: SubscriptionId,
        events: BroadcastStream<Revisioned>,
    ) {
        self.streams.insert(thread_id, repeat(id).zip(events));
    }

    fn remove(&mut self, thread_id: &ThreadId) {
        self.streams.remove(thread_id);
    }

    fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// The next subscribed thread event tagged with its subscription. A lagged
    /// receiver resumes at the oldest event still buffered, so the very next
    /// event carries the revision gap and the client resubscribes that thread.
    async fn next(&mut self) -> Option<Event> {
        loop {
            let (thread_id, (subscription_id, received)) = self.streams.next().await?;
            match received {
                Ok(Revisioned { revision, change }) => {
                    return Some(Event::Thread {
                        subscription_id,
                        revision,
                        thread_id,
                        change,
                    });
                }
                Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, %thread_id, "thread subscriber lagged");
                }
            }
        }
    }
}

struct ConnectionOwner {
    requests: mpsc::Receiver<IncomingRequest>,
    responder: Responder,
    events: EventSender,
    workspace: BroadcastStream<Event>,
    threads: ThreadFeeds,
    inflight: JoinSet<()>,
    waits: JoinSet<()>,
}

impl ConnectionOwner {
    async fn run(mut self, rpc: Arc<Rpc>, cancel: CancellationToken) {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                incoming = self.requests.recv() => {
                    let Some(incoming) = incoming else { return };
                    if self.handle(incoming, Arc::clone(&rpc)).await.is_break() {
                        return;
                    }
                }
                Some(event) = self.threads.next(), if !self.threads.is_empty() => {
                    if self.events.send(event).await.is_err() {
                        return;
                    }
                }
                received = self.workspace.next() => {
                    let event = match received {
                        Some(Ok(event)) => event,
                        Some(Err(_lagged)) => Event::WorkspaceInvalidated,
                        None => return,
                    };
                    if self.events.send(event).await.is_err() {
                        return;
                    }
                }
                Some(result) = self.inflight.join_next(), if !self.inflight.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("ordinary RPC task failed");
                    }
                }
                Some(result) = self.waits.join_next(), if !self.waits.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("wait RPC task failed");
                    }
                }
            }
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "subscription requests are intercepted; every other request shares admission"
    )]
    async fn handle(&mut self, incoming: IncomingRequest, rpc: Arc<Rpc>) -> ControlFlow<()> {
        let IncomingRequest { id, request } = incoming;
        match request {
            Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread_id }) => {
                if self.subscribe(id, thread_id, &rpc).await.is_err() {
                    return ControlFlow::Break(());
                }
            }
            Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id: thread_id }) => {
                self.threads.remove(&thread_id);
                if self.responder.reply(id, Ok(Response::Ok)).await.is_err() {
                    return ControlFlow::Break(());
                }
            }
            request => {
                let budget = if matches!(
                    &request,
                    Request::ThreadWait(_) | Request::ThreadWaitTurn(_) | Request::AgentWait(_)
                ) {
                    Admission::Wait
                } else {
                    Admission::Ordinary
                };
                let responder = self.responder.clone();
                return self.admit(budget, id, request, rpc, responder).await;
            }
        }
        ControlFlow::Continue(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "admission carries the request identity, payload, handler, and response channel"
    )]
    async fn admit(
        &mut self,
        admission: Admission,
        id: u64,
        request: Request,
        rpc: Arc<Rpc>,
        responder: Responder,
    ) -> ControlFlow<()> {
        let (inflight, limit, message) = match admission {
            Admission::Ordinary => (
                &mut self.inflight,
                MAX_IN_FLIGHT_REQUESTS,
                "too many concurrent requests",
            ),
            Admission::Wait => (
                &mut self.waits,
                MAX_IN_FLIGHT_WAITS,
                "too many concurrent waits",
            ),
        };
        while inflight.try_join_next().is_some() {}
        if inflight.len() < limit {
            inflight.spawn(async move {
                rpc.handle(IncomingRequest { id, request }, &responder)
                    .await;
            });
            return ControlFlow::Continue(());
        }
        let error = RpcError::unavailable(message);
        if self.responder.reply(id, Err(error)).await.is_err() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    async fn subscribe(
        &mut self,
        request_id: u64,
        thread_id: ThreadId,
        rpc: &Rpc,
    ) -> Result<(), ()> {
        self.threads.remove(&thread_id);
        let subscription = match rpc.subscription(thread_id.clone()).await {
            Ok(subscription) => subscription,
            Err(error) => {
                return self
                    .responder
                    .reply(request_id, Err(error))
                    .await
                    .map_err(|_closed| ());
            }
        };
        let Subscription {
            detail,
            page,
            overlay,
            revision,
            events,
        } = subscription;
        let subscription_id = SubscriptionId::new();
        let baseline = Response::ThreadSubscribed(ThreadBaseline {
            subscription_id: subscription_id.clone(),
            revision,
            detail: Box::new(detail),
            entries: page.entries,
            turns: page.turns,
            overlay,
            has_more: page.has_more,
        });
        let sent = self
            .responder
            .reply_checked(request_id, Ok(baseline))
            .await
            .map_err(|_closed| ())?;
        if sent {
            self.threads
                .insert(thread_id, subscription_id, BroadcastStream::new(events));
        }
        Ok(())
    }
}

fn lock_state_dir(path: &Path) -> Result<File, ServeError> {
    let handle =
        File::open(path).map_err(|source| io_error("opening state directory", path, &source))?;
    match rustix::fs::flock(
        &handle,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    ) {
        Ok(()) => Ok(handle),
        Err(error) if error == rustix::io::Errno::WOULDBLOCK => Err(ServeError::Refused(format!(
            "state directory {} is already owned by another viz server",
            path.display()
        ))),
        Err(error) => Err(io_error("locking state directory", path, &error.into())),
    }
}

async fn prepare_listener(
    socket: &SocketPath,
) -> Result<(UnixListener, Option<SocketCleanup>), ServeError> {
    let mut fds = listenfd::ListenFd::from_env();
    if fds.len() > 1 {
        return Err(ServeError::Refused(format!(
            "viz accepts at most one activated socket, not {}",
            fds.len()
        )));
    }
    let adopt = |error| ServeError::Refused(format!("adopting activated socket: {error}"));
    if let Some(listener) = fds.take_unix_listener(0).map_err(adopt)? {
        listener.set_nonblocking(true).map_err(adopt)?;
        let listener = UnixListener::from_std(listener).map_err(adopt)?;
        return Ok((listener, None));
    }
    let (listener, cleanup) = bind_unix(socket).await?;
    Ok((listener, Some(cleanup)))
}

async fn bind_unix(socket: &SocketPath) -> Result<(UnixListener, SocketCleanup), ServeError> {
    let path = socket.as_path();
    let directory = socket.directory();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(|source| io_error("creating socket directory", &directory, &source))?;
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|source| io_error("inspecting socket directory", &directory, &source))?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(ServeError::Refused(format!(
            "socket directory {} must be a private directory owned by the server user",
            directory.display()
        )));
    }
    clear_stale_socket(path).await?;
    let listener = UnixListener::bind(path)
        .map_err(|source| io_error("binding Unix socket", path, &source))?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| io_error("inspecting Unix socket", path, &source))?;
    let cleanup = SocketCleanup {
        path: path.to_owned(),
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    fs::set_permissions(path, Permissions::from_mode(0o600))
        .map_err(|source| io_error("setting permissions on Unix socket", path, &source))?;
    Ok((listener, cleanup))
}

async fn clear_stale_socket(path: &Path) -> Result<(), ServeError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_error("inspecting socket path", path, &source)),
    };
    if !metadata.file_type().is_socket() {
        return Err(ServeError::Refused(format!(
            "refusing non-socket path {}",
            path.display()
        )));
    }
    match timeout(SOCKET_PROBE_TIMEOUT, UnixStream::connect(path)).await {
        Ok(Ok(_)) | Err(_) => Err(ServeError::Refused(format!(
            "Unix socket {} is already active",
            path.display()
        ))),
        Ok(Err(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            fs::remove_file(path)
                .map_err(|source| io_error("removing stale Unix socket", path, &source))
        }
        Ok(Err(source)) => Err(io_error("probing existing Unix socket", path, &source)),
    }
}

struct SocketCleanup {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let same = fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.dev() == self.dev && metadata.ino() == self.ino);
        if same
            && let Err(error) = fs::remove_file(&self.path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %error, "removing Unix socket failed");
        }
    }
}
