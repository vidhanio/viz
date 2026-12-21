//! Harness launch configuration and the supervised subprocess it starts.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    path::Path,
    process::Stdio,
    time::Duration,
};

#[cfg(unix)]
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::Deserialize;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::{
    io::AsyncReadExt as _,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
};
use tokio_util::task::TaskTracker;
use viz_config::{DEV_SANDBOX_ENV, ExposeSecret as _, Secret};
use viz_protocol::ThreadSettings;

use crate::Error;

/// Environment variables inherited by harness and usage-probe subprocesses.
pub const INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "SSH_AUTH_SOCK",
    "TMPDIR",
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
    "NIX_SSL_CERT_FILE",
];
const STDERR_TAIL_BYTES: usize = 4096;
const REAP_TIMEOUT: Duration = Duration::from_secs(3);
const TERM_GRACE: Duration = Duration::from_secs(1);

/// Tracks ACP harness driver/teardown tasks so daemon shutdown can await
/// process-group reaping before returning.
#[derive(Debug, Clone, Default)]
pub struct ProcessTracker {
    tasks: TaskTracker,
}

impl ProcessTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.tasks.spawn(future)
    }

    /// Closes this tracker so pending waits can complete.
    ///
    /// Callers must cancel and drain all producers (for example thread
    /// actors) before closing and awaiting the tracker, so no new harness
    /// driver task can be spawned after close.
    pub fn close(&self) {
        self.tasks.close();
    }

    /// Closes the tracker (if still open) and awaits every tracked teardown
    /// task, bounded by `timeout`.
    pub async fn shutdown(&self, timeout: Duration) {
        self.close();
        if tokio::time::timeout(timeout, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                ?timeout,
                "ACP harness teardown did not finish before shutdown"
            );
        }
    }
}

/// One `[server.harnesses.<id>]` table: an ACP agent executable viz runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    pub name: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, Secret>,
    /// How long an idle session of this harness stays warm, overriding
    /// `[server].idle_timeout_secs`. `0` releases immediately on idle.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Defaults for the settings of threads using this harness.
    #[serde(default)]
    pub settings: ThreadSettings,
}

/// Signals the harness process group while the leader is still unreaped, and
/// disarms once the leader has been reaped so a recycled group id is never
/// signalled.
#[cfg(unix)]
#[derive(Debug)]
struct GroupKill(Option<Pid>);

#[cfg(unix)]
impl GroupKill {
    fn new(pgid: u32) -> Self {
        Self(i32::try_from(pgid).ok().and_then(Pid::from_raw))
    }

    const fn pid(&self) -> Option<Pid> {
        self.0
    }

    fn terminate(&self) {
        if let Some(group) = self.0
            && let Err(error) = kill_process_group(group, Signal::TERM)
        {
            tracing::debug!(%error, "harness process group was already gone");
        }
    }

    fn kill(&self) {
        if let Some(group) = self.0
            && let Err(error) = kill_process_group(group, Signal::KILL)
        {
            tracing::debug!(%error, "harness process group was already gone");
        }
    }

    const fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
        self.disarm();
    }
}

/// A running harness process group and the task collecting its stderr.
/// Dropping it kills the whole group; only [`Session`](crate::Session) starts
/// one.
#[derive(Debug)]
pub struct Process {
    #[cfg(unix)]
    group: GroupKill,
    child: Option<Child>,
    stderr: JoinHandle<String>,
}

impl Process {
    /// Starts `harness` in `cwd` as its own process-group leader with piped
    /// stdio, returning the process and its stdin/stdout for ACP. `env` is
    /// set last, over the harness's configured environment.
    pub fn spawn(
        harness: &HarnessConfig,
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<(Self, ChildStdin, ChildStdout), Error> {
        let mut command = Command::new(&harness.command);
        command
            .args(&harness.args)
            .current_dir(cwd)
            .env_clear()
            .envs(
                INHERITED_ENV
                    .iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        for (name, secret) in &harness.env {
            let value = secret.resolve().map_err(|source| Error::Secret {
                name: name.clone(),
                source,
            })?;
            command.env(name, value.expose_secret());
        }
        command.envs(env);
        if std::env::var_os(DEV_SANDBOX_ENV).is_some_and(|value| value == "1") {
            command.env(DEV_SANDBOX_ENV, "1");
        }
        let spawn_error = |source| Error::Spawn {
            command: harness.command.clone(),
            source,
        };
        let mut child = command.spawn().map_err(spawn_error)?;
        let missing = || spawn_error(std::io::Error::other("stdio was not piped"));
        #[cfg(unix)]
        let group = GroupKill::new(child.id().unwrap_or_default());
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let process = Self {
            #[cfg(unix)]
            group,
            child: Some(child),
            stderr: tokio::spawn(Self::stderr_tail(stderr)),
        };
        Ok((process, stdin, stdout))
    }

    async fn stderr_tail(mut stderr: ChildStderr) -> String {
        let mut tail = VecDeque::with_capacity(STDERR_TAIL_BYTES);
        let mut chunk = [0; 4096];
        loop {
            let read = match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let bytes = &chunk[..read];
            tracing::debug!(target: "viz_acp::stderr", "{}", String::from_utf8_lossy(bytes).trim_end());
            tail.extend(bytes);
            let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
            tail.drain(..excess);
        }
        let tail = Vec::from(tail);
        String::from_utf8_lossy(&tail).trim().to_owned()
    }

    #[cfg(unix)]
    fn leader_has_exited(pid: Pid) -> std::io::Result<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let status = waitid(WaitId::Pid(pid), options).map_err(std::io::Error::from)?;
        Ok(status.is_some())
    }

    #[cfg(unix)]
    async fn wait_for_leader_exit_observed(&self) -> std::io::Result<()> {
        let pid = self
            .group
            .pid()
            .ok_or_else(|| std::io::Error::other("harness has no pid"))?;
        let mut child_signals = signal(SignalKind::child())?;
        loop {
            if Self::leader_has_exited(pid)? {
                return Ok(());
            }
            if child_signals.recv().await.is_none() {
                return Err(std::io::Error::other("child signal stream closed"));
            }
        }
    }

    /// Waits for the group leader to exit without reaping it, so its zombie
    /// keeps the process group id pinned until teardown signals the group.
    #[cfg(unix)]
    pub async fn wait_leader(&self) -> std::io::Result<()> {
        self.wait_for_leader_exit_observed().await
    }

    /// Waits for the group leader, reaping it on platforms without `waitid`.
    #[cfg(not(unix))]
    pub async fn wait_leader(&mut self) -> std::io::Result<()> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| std::io::Error::other("harness already reaped"))?;
        child.wait().await.map(|_status| ())
    }

    /// Terminates the whole group (`SIGTERM`, then `SIGKILL` after a bounded
    /// grace) while keeping the leader unreaped until every group signal has
    /// been sent, then reaps the leader and describes how it ended.
    pub async fn finish(mut self) -> String {
        if self.child.is_none() {
            #[cfg(unix)]
            self.group.disarm();
            return "harness already reaped".to_owned();
        }
        let status = {
            #[cfg(unix)]
            {
                self.group.terminate();
                let observed =
                    tokio::time::timeout(TERM_GRACE, self.wait_for_leader_exit_observed()).await;
                match observed {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "could not observe the harness leader's exit");
                    }
                    Err(_elapsed) => {}
                }
                self.group.kill();
                self.group.disarm();
                let Some(child) = self.child.as_mut() else {
                    return "harness already reaped".to_owned();
                };
                let reaped = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await;
                match reaped {
                    Ok(Ok(status)) => format!("harness exited ({status})"),
                    Ok(Err(error)) => format!("harness could not be reaped: {error}"),
                    Err(_elapsed) => "harness did not exit after being killed".to_owned(),
                }
            }
            #[cfg(not(unix))]
            {
                if let Some(child) = self.child.as_mut()
                    && let Err(error) = child.start_kill()
                {
                    tracing::debug!(%error, "harness process was already gone");
                }
                let Some(child) = self.child.as_mut() else {
                    return "harness already reaped".to_owned();
                };
                match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
                    Ok(Ok(status)) => format!("harness exited ({status})"),
                    Ok(Err(error)) => format!("harness could not be reaped: {error}"),
                    Err(_elapsed) => "harness did not exit after being killed".to_owned(),
                }
            }
        };
        let stderr = tokio::time::timeout(REAP_TIMEOUT, &mut self.stderr)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if stderr.is_empty() {
            status
        } else {
            format!("{status}:\n{stderr}")
        }
    }

    #[cfg(unix)]
    pub fn start_kill(&self) {
        self.group.kill();
    }

    #[cfg(not(unix))]
    pub fn start_kill(&mut self) {
        if let Some(child) = self.child.as_mut()
            && let Err(error) = child.start_kill()
        {
            tracing::debug!(%error, "harness process was already gone");
        }
    }
}

#[cfg(not(unix))]
impl Drop for Process {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.start_kill();
        }
    }
}
