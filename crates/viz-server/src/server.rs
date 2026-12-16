//! Daemon lifecycle: configuration, listeners, and graceful shutdown.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, Permissions},
    io::{self, ErrorKind},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{broadcast, mpsc},
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::HarnessConfig;
use viz_config::{Component, ConfigFile, SocketPath, StateRoot, Tailnet, default_socket};
use viz_protocol::{Event, HarnessInfo, Request};
use viz_rpc::{Connection, EventSender, IncomingRequest};

use crate::{
    bots::{self, Bots},
    rpc::{Caller, Rpc},
    store::{Store, StoreError},
    threads::{
        BotSeed, DEFAULT_CANCEL_GRACE, DEFAULT_IDLE_TIMEOUT, Threads, ThreadsConfig, ThreadsError,
        TurnTyping,
    },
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

/// A validated environment identifier safe to use as one component of the
/// state directory path. Only ASCII letters, digits, `-`, and `_` are allowed,
/// rejecting absolute paths, `..`, and path separators.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EnvironmentId(String);

impl EnvironmentId {
    fn parse(value: String) -> Result<Self, ServeError> {
        let valid = !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if valid {
            Ok(Self(value))
        } else {
            Err(ServeError::Refused(format!(
                "invalid environment ID {value:?}: expected an identifier"
            )))
        }
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// A running server with bound listeners and supervised connection tasks.
#[derive(Debug)]
pub struct Server {
    cancel: CancellationToken,
    tasks: TaskTracker,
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
        let harness_catalog = harnesses
            .iter()
            .map(|(id, config)| HarnessInfo {
                id: id.clone(),
                name: config.name.clone().unwrap_or_else(|| id.clone()),
                default: default_harness.as_deref() == Some(id.as_str()),
                options: Vec::new(),
                commands: Vec::new(),
            })
            .collect();
        let bot_permissions = bots::permissions(config)?;
        let store = Store::open(state_dir.join("viz.sqlite")).await?;
        let interrupted = store.mark_running_interrupted().await?;
        if interrupted > 0 {
            tracing::info!(interrupted, "marked running turns interrupted");
        }
        let (finished, finished_events) = mpsc::unbounded_channel();
        let threads = Threads::new(
            store.clone(),
            ThreadsConfig {
                harnesses,
                default_harness,
                bot_permissions,
                finished: Some(finished),
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
                cancel_grace: DEFAULT_CANCEL_GRACE,
            },
        );
        let bots = Bots::open(config, &state, store.clone(), &threads).await?;
        let hooks = Arc::new(bots.clone());
        let typing = Arc::clone(&hooks) as Arc<dyn TurnTyping>;
        let seed: Arc<dyn BotSeed> = hooks;
        threads.set_hooks(Some(typing), Some(seed));
        threads.drain_all().await?;
        let rpc = Arc::new(Rpc::new(
            store,
            environment.0,
            pinned_repos,
            threads.clone(),
            harness_catalog,
            bots.clone(),
        ));
        let server = Self {
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            _state_lock: state_lock,
        };
        server
            .tasks
            .spawn(bots.run(threads, finished_events, server.cancel.clone()));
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

    /// Stops accepting connections, drains tasks, and removes any owned socket.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;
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
    let (mut requests, responder, events) = connection.into_parts();
    let connection_cancel = cancel.child_token();
    let caller = Caller::new(responder, events.clone(), connection_cancel.clone());
    spawn_workspace_events(rpc.workspace_events(), events, connection_cancel.clone());
    tokio::pin!(driver);
    tokio::select! {
        () = cancel.cancelled() => {}
        () = &mut driver => {}
        () = dispatch_requests(&mut requests, rpc, caller) => {}
    }
    connection_cancel.cancel();
}

fn spawn_workspace_events(
    mut events: broadcast::Receiver<Event>,
    sender: EventSender,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                received = events.recv() => match received {
                    Ok(event) => if sender.send(event).await.is_err() {
                        break;
                    },
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "workspace event stream lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
}

async fn dispatch_requests(
    requests: &mut mpsc::Receiver<IncomingRequest>,
    rpc: Arc<Rpc>,
    caller: Caller,
) {
    let mut inflight = JoinSet::new();
    let mut waits = JoinSet::new();
    while let Some(incoming) = requests.recv().await {
        let rpc = Arc::clone(&rpc);
        let caller = caller.clone();
        if matches!(
            &incoming.request,
            Request::ThreadWait { .. } | Request::AgentWait { .. }
        ) {
            waits.spawn(async move { rpc.handle(incoming, &caller).await });
            while waits.len() >= MAX_IN_FLIGHT_WAITS {
                let _finished = waits.join_next().await;
            }
        } else {
            inflight.spawn(async move { rpc.handle(incoming, &caller).await });
            while inflight.len() >= MAX_IN_FLIGHT_REQUESTS {
                let _finished = inflight.join_next().await;
            }
        }
        while waits.try_join_next().is_some() {}
        while inflight.try_join_next().is_some() {}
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

#[derive(Debug, Default, Deserialize)]
struct ServerSettings {
    environment: Option<String>,
    socket: Option<SocketPath>,
    state_dir: Option<PathBuf>,
    tailnet: Option<Tailnet>,
    #[serde(default)]
    harnesses: BTreeMap<String, HarnessConfig>,
    default_harness: Option<String>,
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
