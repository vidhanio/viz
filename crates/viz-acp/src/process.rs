//! Spawns, scrubs, and supervises harness processes.

use std::{
    collections::BTreeMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::mpsc,
    task::JoinSet,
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
}

impl Harnesses {
    pub(crate) fn launch(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        connection: Arc<Connection>,
        lines: mpsc::Receiver<String>,
        updates: UpdateSink,
        stop: CancellationToken,
    ) -> Result<CancellationToken> {
        let actors = self.actors.lock().expect("ACP actor registry poisoned");
        if actors.is_closed() {
            return Err(Error::Closed("the workspace is shutting down".to_owned()));
        }
        let harness = spawn(config, cwd)?;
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

fn spawn(config: &HarnessConfig, cwd: &Path) -> Result<Harness> {
    let label = &config.command;
    let mut child = Command::new(&config.command)
        .args(&config.args)
        .current_dir(cwd)
        .env_clear()
        .envs(launch_env(config)?)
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
    let group = ProcessGroup::new(&child);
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

fn launch_env(config: &HarnessConfig) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    for (name, secret) in &config.env {
        let value = secret
            .resolve()
            .map_err(|_| Error::Environment(name.clone()))?;
        env.insert(
            name.clone(),
            viz_config::ExposeSecret::expose_secret(&value).to_owned(),
        );
    }
    let mut inherited: BTreeMap<_, _> = runtime_env().collect();
    inherited.extend(env);
    Ok(inherited)
}

pub fn runtime_env() -> impl Iterator<Item = (String, String)> {
    RUNTIME_ENV.iter().filter_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| ((*name).to_owned(), value))
    })
}

enum State {
    Running,
    Closing(String),
    Dead,
}

enum TaskExit {
    Pipe(String),
    Request,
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
        async move { TaskExit::Pipe(connection::read(stdout, reader, updates, jobs).await) },
    );
    tasks.spawn(async move { TaskExit::Pipe(connection::write(stdin, lines).await) });
    tasks.spawn(async move {
        log(stderr, &label).await;
        TaskExit::Pipe("the harness closed stderr".to_owned())
    });
    let exited = group.wait_for_exit();
    tokio::pin!(exited);
    let mut state = State::Running;
    loop {
        state = match state {
            State::Running => tokio::select! {
                () = stop.cancelled() => State::Closing("the client closed the harness".to_owned()),
                () = workspace.cancelled() => State::Closing("the workspace is shutting down".to_owned()),
                () = connection.failed.cancelled() => State::Closing(connection.reason()),
                result = &mut exited => State::Closing(match result {
                    Ok(()) => "the harness process exited".to_owned(),
                    Err(error) => format!("observing harness exit: {error}"),
                }),
                Some(job) = incoming.recv() => {
                    let connection = Arc::clone(&connection);
                    tasks.spawn(async move {
                        connection.answer(job).await;
                        TaskExit::Request
                    });
                    State::Running
                }
                Some(task) = tasks.join_next() => match task {
                    Ok(TaskExit::Request) => State::Running,
                    Ok(TaskExit::Pipe(reason)) => State::Closing(reason),
                    Err(error) => State::Closing(format!("ACP task failed: {error}")),
                },
            },
            State::Closing(reason) => {
                connection.close(reason);
                connection.incoming.host.shutdown();
                group.kill();
                incoming.close();
                tasks.abort_all();
                let cleanup = async {
                    let status = child.wait().await;
                    while tasks.join_next().await.is_some() {}
                    connection.incoming.host.wait().await;
                    tracing::debug!(?status, "ACP process exited");
                };
                if tokio::time::timeout(REAP_TIMEOUT, cleanup).await.is_err() {
                    tracing::warn!("ACP process cleanup timed out");
                }
                State::Dead
            }
            State::Dead => break,
        };
    }
}

/// Retains the group identity until its leader can safely be reaped.
pub struct ProcessGroup(Option<rustix::process::Pid>);

impl ProcessGroup {
    pub(crate) fn new(child: &Child) -> Self {
        Self(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
        )
    }

    pub(crate) fn wait_for_exit(&self) -> impl Future<Output = std::io::Result<()>> + use<> {
        Self::exited(self.0)
    }

    pub(crate) fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }

    /// Subscribes before checking for an exited leader to cover exits racing
    /// registration.
    async fn exited(pid: Option<rustix::process::Pid>) -> std::io::Result<()> {
        use rustix::process::{WaitId, WaitIdOptions as Options, waitid};

        let Some(pid) = pid else { return Ok(()) };
        let mut exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        loop {
            match waitid(
                WaitId::Pid(pid),
                Options::EXITED | Options::NOHANG | Options::NOWAIT,
            ) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => {
                    exits.recv().await;
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn log(stream: impl AsyncRead + Unpin, label: &str) {
    let mut stream = BufReader::new(stream);
    while let Ok(bytes) = stream.fill_buf().await {
        if bytes.is_empty() {
            break;
        }
        let len = bytes.len();
        for line in String::from_utf8_lossy(bytes)
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            tracing::info!("ACP {label}: {line}");
        }
        stream.consume(len);
    }
}
