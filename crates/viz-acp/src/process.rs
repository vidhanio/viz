//! Spawns, scrubs, and supervises harness processes.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinSet},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    Error, HarnessConfig,
    connection::{self, Connection, UpdateSink},
    error::Result,
};

/// Maximum time to wait for a killed process and its host resources.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(3);

/// Owns harness shutdown for one workspace.
#[derive(Debug, Default)]
pub struct Harnesses {
    closing: CancellationToken,
    actors: Mutex<TaskTracker>,
    exits: ExitWatcher,
}

impl Harnesses {
    pub(crate) fn exits(&self) -> ExitWatcher {
        self.exits.clone()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a launch takes the harness, its place, and its transport ends"
    )]
    pub(crate) async fn launch(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        env: &[(String, String)],
        connection: Arc<Connection>,
        lines: mpsc::Receiver<String>,
        updates: UpdateSink,
        stop: CancellationToken,
    ) -> Result<CancellationToken> {
        let env_specs = config.env.clone();
        let secrets = tokio::task::spawn_blocking(move || resolve_secrets(&env_specs))
            .await
            .map_err(|source| Error::Spawn {
                command: config.command.clone(),
                source: std::io::Error::other(source),
            })??;
        let actors = self.actors.lock().expect("ACP actor registry poisoned");
        if actors.is_closed() {
            return Err(Error::Closed("the workspace is shutting down".to_owned()));
        }
        let harness = spawn(config, cwd, env, &secrets, self.exits.clone())?;
        drop(secrets);
        let dead = CancellationToken::new();
        actors.spawn(supervise(
            harness,
            connection,
            lines,
            updates,
            stop,
            self.closing.clone(),
            dead.clone(),
            config.command.clone(),
        ));
        drop(actors);
        Ok(dead)
    }

    /// Requests shutdown for every harness and waits for bounded cleanup.
    ///
    /// # Panics
    /// Panics if the actor registry lock is poisoned.
    pub async fn shutdown(&self) {
        let tracker = {
            let actors = self.actors.lock().expect("ACP actor registry poisoned");
            actors.close();
            self.closing.cancel();
            actors.clone()
        };
        if tokio::time::timeout(REAP_TIMEOUT + Duration::from_secs(1), tracker.wait())
            .await
            .is_err()
        {
            tracing::warn!("ACP actors did not all exit during shutdown");
        }
        self.exits.shutdown();
    }
}

/// Keeps the harness usable without inheriting provider tokens, viz config
/// overrides, or other server secrets.
const RUNTIME_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "SSH_AUTH_SOCK",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    "TERM",
    "COLORTERM",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

struct Harness {
    pub child: Child,
    pub group: ProcessGroup,
    pub stdin: tokio::process::ChildStdin,
    pub stdout: tokio::process::ChildStdout,
    pub stderr: tokio::process::ChildStderr,
}

/// Starts the harness with the runtime environment, `env` (viz's own
/// variables, which win over the runtime's), and its configured secrets.
fn spawn(
    config: &HarnessConfig,
    cwd: &Path,
    env: &[(String, String)],
    secrets: &BTreeMap<String, viz_config::SecretString>,
    exits: ExitWatcher,
) -> Result<Harness> {
    let label = &config.command;
    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .current_dir(cwd)
        .env_clear()
        .envs(runtime_env())
        .envs(env.iter().map(|(name, value)| (name, value)));
    for (name, value) in secrets {
        command.env(name, viz_config::ExposeSecret::expose_secret(value));
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| Error::Spawn {
            command: label.clone(),
            source,
        })?;
    let group = ProcessGroup::new(&child, exits);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::MissingPipe(label.clone()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::MissingPipe(label.clone()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::MissingPipe(label.clone()))?;
    Ok(Harness {
        child,
        group,
        stdin,
        stdout,
        stderr,
    })
}

fn resolve_secrets(
    specs: &BTreeMap<String, viz_config::Secret>,
) -> Result<BTreeMap<String, viz_config::SecretString>> {
    let mut env = BTreeMap::new();
    for (name, secret) in specs {
        let value = secret
            .resolve()
            .map_err(|_| Error::Environment(name.clone()))?;
        env.insert(name.clone(), value);
    }
    Ok(env)
}

pub fn runtime_env() -> impl Iterator<Item = (String, String)> {
    RUNTIME_ENV.iter().filter_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| ((*name).to_owned(), value))
    })
}

enum TaskExit {
    Reader(String),
    Pipe(String),
    Stderr,
    Request,
}

/// Grace period for `connection::read` to drain buffered stdout frames after
/// `SIGCHLD` arrives (a harness often writes a final JSON-RPC error or chunk
/// immediately before exiting).
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(250);

async fn drain_reader(tasks: &mut JoinSet<TaskExit>) {
    let drain = async {
        while let Some(task) = tasks.join_next().await {
            if matches!(task, Ok(TaskExit::Reader(_))) {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(EXIT_DRAIN_GRACE, drain).await;
}

#[expect(
    clippy::too_many_arguments,
    reason = "the actor owns its process and channels"
)]
async fn supervise(
    harness: Harness,
    connection: Arc<Connection>,
    lines: mpsc::Receiver<String>,
    updates: UpdateSink,
    stop: CancellationToken,
    workspace: CancellationToken,
    dead: CancellationToken,
    label: String,
) {
    let Harness {
        mut child,
        mut group,
        stdin,
        stdout,
        stderr,
    } = harness;
    let _dead = dead.drop_guard();
    let (jobs, mut incoming) = mpsc::channel(connection::MAX_INCOMING_REQUESTS);
    let mut tasks = JoinSet::new();
    let reader = Arc::clone(&connection);
    tasks.spawn(
        async move { TaskExit::Reader(connection::read(stdout, reader, updates, jobs).await) },
    );
    tasks.spawn(async move { TaskExit::Pipe(connection::write(stdin, lines).await) });
    tasks.spawn(async move {
        log(stderr, &label).await;
        TaskExit::Stderr
    });
    let mut reaped = None;
    let mut reader_done = false;
    let mut child_exited = false;
    let reason = {
        let exited = group.wait_for_exit();
        tokio::pin!(exited);
        let mut fallback_wait = false;
        loop {
            tokio::select! {
                () = stop.cancelled() => break "the client closed the harness".to_owned(),
                () = workspace.cancelled() => break "the workspace is shutting down".to_owned(),
                () = connection.failed.cancelled() => break connection.reason(),
                result = &mut exited, if !fallback_wait => match result {
                    Ok(()) => {
                        child_exited = true;
                        break "the harness process exited".to_owned();
                    }
                    Err(error) => {
                        tracing::debug!(error = &error as &dyn std::error::Error, "falling back to direct harness wait");
                        fallback_wait = true;
                    }
                },
                status = child.wait(), if fallback_wait => {
                    group.disarm();
                    reaped = Some(status);
                    child_exited = true;
                    break "the harness process exited".to_owned();
                }
                Some(job) = incoming.recv() => {
                    let connection = Arc::clone(&connection);
                    tasks.spawn(async move {
                        connection.answer(job).await;
                        TaskExit::Request
                    });
                }
                Some(task) = tasks.join_next() => match task {
                    Ok(TaskExit::Request | TaskExit::Stderr) => {}
                    Ok(TaskExit::Reader(reason)) => {
                        reader_done = true;
                        break reason;
                    }
                    Ok(TaskExit::Pipe(reason)) => break reason,
                    Err(error) => break format!("ACP task failed: {error}"),
                },
            }
        }
    };
    if child_exited && !reader_done {
        if reaped.is_none() {
            group.kill();
        }
        drain_reader(&mut tasks).await;
    }
    connection.close(reason);
    connection.incoming.host.shutdown();
    if reaped.is_none() {
        group.kill();
    }
    incoming.close();
    tasks.abort_all();
    let cleanup = async {
        let status = match reaped {
            Some(status) => status,
            None => child.wait().await,
        };
        while tasks.join_next().await.is_some() {}
        connection.incoming.host.wait().await;
        tracing::debug!(?status, "ACP process exited");
    };
    if tokio::time::timeout(REAP_TIMEOUT, cleanup).await.is_err() {
        tracing::warn!("ACP process cleanup timed out");
    }
}

/// Shared `SIGCHLD` dispatcher for one workspace so child exits wake only the
/// matching waiter instead of one signal stream per process.
#[derive(Default, Clone)]
pub struct ExitWatcher {
    inner: Arc<ExitWatcherInner>,
}

impl fmt::Debug for ExitWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExitWatcher").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct ExitWatcherInner {
    waiters: Mutex<HashMap<rustix::process::Pid, oneshot::Sender<std::io::Result<()>>>>,
    driver: Mutex<Option<AbortHandle>>,
}

impl Drop for ExitWatcherInner {
    fn drop(&mut self) {
        if let Some(driver) = self
            .driver
            .get_mut()
            .expect("SIGCHLD driver lock poisoned")
            .take()
        {
            driver.abort();
        }
    }
}

impl ExitWatcherInner {
    fn poll_waiters(&self) {
        let mut waiters = self.waiters.lock().expect("SIGCHLD waiters lock poisoned");
        let mut done = Vec::new();
        for (&pid, sender) in &*waiters {
            if sender.is_closed() {
                done.push((pid, None));
                continue;
            }
            match waitid_exited(pid) {
                Ok(true) => done.push((pid, Some(Ok(())))),
                Ok(false) => {}
                Err(error) => done.push((pid, Some(Err(error)))),
            }
        }
        for (pid, outcome) in done {
            if let Some(sender) = waiters.remove(&pid)
                && let Some(outcome) = outcome
            {
                let _ = sender.send(outcome);
            }
        }
    }
}

impl ExitWatcher {
    fn ensure_started(&self) -> std::io::Result<()> {
        let mut driver = self
            .inner
            .driver
            .lock()
            .expect("SIGCHLD driver lock poisoned");
        if driver.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(());
        }
        let mut signals = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let weak = Arc::downgrade(&self.inner);
        let task = tokio::spawn(async move {
            while signals.recv().await.is_some() {
                let Some(inner) = weak.upgrade() else { break };
                inner.poll_waiters();
            }
        });
        *driver = Some(task.abort_handle());
        drop(driver);
        Ok(())
    }

    fn remove(&self, pid: rustix::process::Pid) {
        self.inner
            .waiters
            .lock()
            .expect("SIGCHLD waiters lock poisoned")
            .remove(&pid);
    }

    fn shutdown(&self) {
        let driver = self
            .inner
            .driver
            .lock()
            .expect("SIGCHLD driver lock poisoned")
            .take();
        if let Some(driver) = driver {
            driver.abort();
        }
        self.inner
            .waiters
            .lock()
            .expect("SIGCHLD waiters lock poisoned")
            .clear();
    }

    /// Registers `SIGCHLD` before checking for an exited leader to cover exits
    /// racing registration.
    fn wait(&self, pid: rustix::process::Pid) -> impl Future<Output = std::io::Result<()>> + use<> {
        let watcher = self.clone();
        async move {
            watcher.ensure_started()?;
            let rx = {
                let mut waiters = watcher
                    .inner
                    .waiters
                    .lock()
                    .expect("SIGCHLD waiters lock poisoned");
                let (tx, rx) = oneshot::channel();
                waiters.insert(pid, tx);
                let exited = waitid_exited(pid);
                if !matches!(exited, Ok(false)) {
                    waiters.remove(&pid);
                    drop(waiters);
                    return exited.map(|_| ());
                }
                drop(waiters);
                rx
            };
            let _guard = WaitGuard { watcher, pid };
            rx.await
                .unwrap_or_else(|_| Err(std::io::Error::other("SIGCHLD watcher stopped")))
        }
    }
}

struct WaitGuard {
    watcher: ExitWatcher,
    pid: rustix::process::Pid,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.watcher.remove(self.pid);
    }
}

/// Peeks at exit status without reaping the leader, so group cleanup can
/// still signal its original PID. ECHILD takes the direct child-wait path
/// because the leader is no longer available to peek at.
fn waitid_exited(pid: rustix::process::Pid) -> std::io::Result<bool> {
    use rustix::process::{WaitId, WaitIdOptions as Options, waitid};

    loop {
        match waitid(
            WaitId::Pid(pid),
            Options::EXITED | Options::NOHANG | Options::NOWAIT,
        ) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => return Ok(false),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Retains the group identity until its leader can safely be reaped.
pub struct ProcessGroup {
    pid: Option<rustix::process::Pid>,
    exits: ExitWatcher,
}

impl ProcessGroup {
    pub(crate) fn new(child: &Child, exits: ExitWatcher) -> Self {
        Self {
            pid: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
            exits,
        }
    }

    pub(crate) fn wait_for_exit(&self) -> impl Future<Output = std::io::Result<()>> + use<> {
        let pid = self.pid;
        let exits = self.exits.clone();
        async move {
            let Some(pid) = pid else { return Ok(()) };
            exits.wait(pid).await
        }
    }

    pub(crate) fn kill(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.exits.remove(pid);
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }

    /// Releases the group identity after the leader was already reaped so
    /// dropping the handle cannot signal a recycled PID.
    pub(crate) fn disarm(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.exits.remove(pid);
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Buffer complete lines so a token spanning stderr reads cannot leak in
/// fragments. Discard overlong lines with the same rule.
async fn log(stream: impl AsyncRead + Unpin, label: &str) {
    const MAX_LINE: usize = 16 * 1024;
    let mut stream = BufReader::new(stream);
    let home = std::env::var("HOME").ok().filter(|home| home.len() > 1);
    let mut line = Vec::new();
    let mut overflow = false;
    loop {
        let bytes = match stream.fill_buf().await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "reading ACP stderr"
                );
                break;
            }
        };
        if bytes.is_empty() {
            if !overflow {
                log_line(label, &line, home.as_deref());
            }
            break;
        }
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let end = newline.unwrap_or(bytes.len());
        overflow |= line.len() + end > MAX_LINE;
        if !overflow {
            line.extend_from_slice(&bytes[..end]);
        }
        if newline.is_some() {
            if overflow {
                tracing::info!("ACP {label}: [overlong diagnostic omitted]");
            } else {
                log_line(label, &line, home.as_deref());
            }
            line.clear();
            overflow = false;
        }
        stream.consume(end + usize::from(newline.is_some()));
    }
}

fn log_line(label: &str, bytes: &[u8], home: Option<&str>) {
    let line = String::from_utf8_lossy(bytes).replace('\0', "");
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let lower = line.to_ascii_lowercase();
    let secret = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
        .any(|part| {
            matches!(part, "bearer" | "basic" | "x-api-key")
                || ["sk-", "ghp_", "xox"]
                    .iter()
                    .any(|prefix| part.starts_with(prefix))
        });
    let line = if secret || lower.contains("https://") || lower.contains("http://") {
        std::borrow::Cow::Borrowed("[credential or sign-in diagnostic redacted]")
    } else if let Some(home) = home {
        std::borrow::Cow::Owned(line.replace(home, "~"))
    } else {
        std::borrow::Cow::Borrowed(line)
    };
    tracing::info!("ACP {label}: {line}");
}
