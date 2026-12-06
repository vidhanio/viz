//! Spawns, scrubs, and supervises harness processes.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

use crate::{
    Error, HarnessConfig,
    connection::{self, Actor},
    error::Result,
};

/// Maximum time to wait for a killed process and its host resources.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(3);

/// Handle to the workspace task that admits launches and waits for cleanup.
#[derive(Debug)]
pub struct Harnesses {
    launches: mpsc::Sender<Launch>,
    closing: CancellationToken,
    closed: CancellationToken,
    exits: ExitWatcher,
    _shutdown: DropGuard,
}

impl Default for Harnesses {
    fn default() -> Self {
        let (launches, mailbox) = mpsc::channel(32);
        let closing = CancellationToken::new();
        let closed = CancellationToken::new();
        let (exits, registrations) = mpsc::unbounded_channel();
        let exits = ExitWatcher(exits);
        tokio::spawn(supervisor(
            mailbox,
            exits.clone(),
            registrations,
            closing.clone(),
            closed.clone(),
        ));
        Self {
            launches,
            exits,
            closed,
            _shutdown: closing.clone().drop_guard(),
            closing,
        }
    }
}

struct Launch {
    config: HarnessConfig,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    secrets: BTreeMap<String, viz_config::SecretString>,
    actor: Actor,
    lines: mpsc::Receiver<String>,
    stop: CancellationToken,
    reply: oneshot::Sender<Result<CancellationToken>>,
}

fn workspace_closed() -> Error {
    Error::Closed("the workspace is shutting down".to_owned())
}

impl Harnesses {
    pub(crate) fn exits(&self) -> ExitWatcher {
        self.exits.clone()
    }

    pub(crate) async fn launch(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        env: &[(String, String)],
        actor: Actor,
        lines: mpsc::Receiver<String>,
        stop: CancellationToken,
    ) -> Result<CancellationToken> {
        let env_specs = config.env.clone();
        let secrets = tokio::task::spawn_blocking(move || resolve_secrets(&env_specs))
            .await
            .map_err(|source| Error::Spawn {
                command: config.command.clone(),
                source: std::io::Error::other(source),
            })??;
        let (reply, result) = oneshot::channel();
        self.launches
            .send(Launch {
                config: config.clone(),
                cwd: cwd.to_owned(),
                env: env.to_vec(),
                secrets,
                actor,
                lines,
                stop,
                reply,
            })
            .await
            .map_err(|_| workspace_closed())?;
        result.await.map_err(|_| workspace_closed())?
    }

    /// Requests shutdown for every harness and waits for bounded cleanup.
    pub async fn shutdown(&self) {
        self.closing.cancel();
        self.closed.cancelled().await;
    }
}

async fn supervisor(
    mut launches: mpsc::Receiver<Launch>,
    exits: ExitWatcher,
    registrations: mpsc::UnboundedReceiver<Registration>,
    closing: CancellationToken,
    closed: CancellationToken,
) {
    let _closed = closed.drop_guard();
    let driver = tokio::spawn(watch_exits(registrations));
    let actors = TaskTracker::new();
    loop {
        let launch = tokio::select! {
            biased;
            () = closing.cancelled() => break,
            launch = launches.recv() => {
                let Some(launch) = launch else { break };
                launch
            },
        };
        let Launch {
            config,
            cwd,
            env,
            secrets,
            actor,
            lines,
            stop,
            reply,
        } = launch;
        if reply.is_closed() {
            continue;
        }
        let result = spawn(&config, &cwd, &env, &secrets, exits.clone()).map(|harness| {
            let dead = CancellationToken::new();
            let live = actors.token();
            let workspace = closing.clone();
            let stopped = dead.clone().drop_guard();
            tokio::spawn(async move {
                let actor = supervise(harness, actor, lines, stop, workspace, config.command).await;
                drop(stopped);
                drop(live);
                actor.settle().await;
            });
            dead
        });
        let _ = reply.send(result);
    }
    closing.cancel();
    drop(launches);
    actors.close();
    if tokio::time::timeout(REAP_TIMEOUT + Duration::from_secs(1), actors.wait())
        .await
        .is_err()
    {
        tracing::warn!("ACP actors did not all exit during shutdown");
    }
    driver.abort();
    let _ = driver.await;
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

/// Drains buffered final replies or updates after the child exits.
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(250);

async fn supervise(
    harness: Harness,
    mut actor: Actor,
    lines: mpsc::Receiver<String>,
    stop: CancellationToken,
    workspace: CancellationToken,
    label: String,
) -> Actor {
    let Harness {
        mut child,
        mut group,
        stdin,
        stdout,
        stderr,
    } = harness;
    let mut pipes = JoinSet::new();
    pipes.spawn(async move { Some(connection::write(stdin, lines).await) });
    pipes.spawn(async move {
        log(stderr, &label).await;
        None
    });
    let mut reaped = None;
    let reason = {
        let served = actor.serve(stdout);
        let exited = group.wait_for_exit();
        tokio::pin!(served, exited);
        let mut direct_wait = false;
        let reason = loop {
            tokio::select! {
                () = stop.cancelled() => break Some("the client closed the harness".to_owned()),
                () = workspace.cancelled() => break Some("the workspace is shutting down".to_owned()),
                reason = &mut served => break Some(reason),
                result = &mut exited, if !direct_wait => match result {
                    Ok(()) => break None,
                    Err(error) => {
                        tracing::debug!(error = &error as &dyn std::error::Error, "falling back to direct harness wait");
                        direct_wait = true;
                    }
                },
                status = child.wait(), if direct_wait => {
                    group.disarm();
                    reaped = Some(status);
                    break None;
                }
                Some(pipe) = pipes.join_next() => match pipe {
                    Ok(None) => {}
                    Ok(Some(reason)) => break Some(reason),
                    Err(error) => break Some(format!("ACP pipe task failed: {error}")),
                },
            }
        };
        if let Some(reason) = reason {
            reason
        } else {
            if reaped.is_none() {
                group.kill();
            }
            tokio::time::timeout(EXIT_DRAIN_GRACE, served)
                .await
                .unwrap_or_else(|_| "the harness process exited".to_owned())
        }
    };
    actor.close(reason);
    if reaped.is_none() {
        group.kill();
    }
    pipes.abort_all();
    let cleanup = async {
        let process = async {
            let status = match reaped {
                Some(status) => status,
                None => child.wait().await,
            };
            while pipes.join_next().await.is_some() {}
            tracing::debug!(?status, "ACP process exited");
        };
        tokio::join!(process, actor.stop_terminals());
    };
    if tokio::time::timeout(REAP_TIMEOUT, cleanup).await.is_err() {
        actor.abandon_terminal_events();
        tracing::warn!("ACP process cleanup timed out");
    }
    actor
}

#[derive(Debug, Clone)]
pub struct ExitWatcher(mpsc::UnboundedSender<Registration>);

type ExitReply = oneshot::Sender<std::io::Result<()>>;

enum Registration {
    Wait(rustix::process::Pid, ExitReply),
    Remove(rustix::process::Pid),
}

impl ExitWatcher {
    fn remove(&self, pid: rustix::process::Pid) {
        let _ = self.0.send(Registration::Remove(pid));
    }

    /// Registers `SIGCHLD` before checking for an exited leader to cover exits
    /// racing registration.
    fn wait(&self, pid: rustix::process::Pid) -> impl Future<Output = std::io::Result<()>> + use<> {
        let watcher = self.clone();
        async move {
            let (reply, result) = oneshot::channel();
            let stopped = || std::io::Error::other("SIGCHLD watcher stopped");
            watcher
                .0
                .send(Registration::Wait(pid, reply))
                .map_err(|_| stopped())?;
            result.await.map_err(|_| stopped())?
        }
    }
}

async fn watch_exits(mut registrations: mpsc::UnboundedReceiver<Registration>) {
    let mut signals = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()) {
        Ok(signals) => signals,
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "could not watch ACP child exits"
            );
            return;
        }
    };
    let mut waiters = HashMap::<_, ExitReply>::new();
    loop {
        tokio::select! {
            registration = registrations.recv() => match registration {
                Some(Registration::Wait(pid, reply)) => {
                    if let Some(outcome) = exit_outcome(pid) {
                        let _ = reply.send(outcome);
                    } else {
                        waiters.insert(pid, reply);
                    }
                }
                Some(Registration::Remove(pid)) => { waiters.remove(&pid); }
                None => break,
            },
            _ = signals.recv() => {
                let settled: Vec<_> = waiters.keys()
                    .filter_map(|&pid| exit_outcome(pid).map(|outcome| (pid, outcome)))
                    .collect();
                for (pid, outcome) in settled {
                    let reply = waiters.remove(&pid).expect("settled exit was registered");
                    let _ = reply.send(outcome);
                }
            }
        }
    }
}

fn exit_outcome(pid: rustix::process::Pid) -> Option<std::io::Result<()>> {
    match waitid_exited(pid) {
        Ok(false) => None,
        outcome => Some(outcome.map(|_| ())),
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
