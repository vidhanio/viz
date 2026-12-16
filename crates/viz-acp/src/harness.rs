//! Harness launch configuration and the supervised subprocess it starts.

use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    process::Stdio,
    time::Duration,
};

use process_wrap::tokio::{ChildWrapper, CommandWrap, ProcessGroup};
use serde::Deserialize;
use tokio::{
    io::AsyncReadExt as _,
    process::{ChildStderr, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
};
use viz_config::{ExposeSecret as _, Secret};

use crate::Error;

/// Variables a harness inherits from viz's own environment. Everything else
/// is scrubbed: a harness sees only these, its own configured `env`, and what
/// it reads from its own config files.
const INHERITED_ENV: &[&str] = &[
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

/// How many trailing stderr bytes an exit report keeps.
const STDERR_TAIL_BYTES: usize = 4096;

/// How long a killed harness gets to be reaped before its report is written.
const REAP_TIMEOUT: Duration = Duration::from_secs(3);

/// One `[server.harnesses.<id>]` table: an ACP agent executable viz runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    /// Display name for selectors; the table key is shown when absent.
    pub name: Option<String>,
    /// Executable on `PATH` or an absolute path.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment, resolved from secrets at every launch.
    #[serde(default)]
    pub env: BTreeMap<String, Secret>,
    /// Default model, applied to the harness's model option unless the
    /// session asks for another.
    pub model: Option<String>,
    /// Default reasoning effort, applied to the harness's thought-level
    /// option unless the session sets that option itself.
    pub effort: Option<String>,
}

/// A running harness process group and the task collecting its stderr.
///
/// Dropping it kills the whole group, so no exit path (a dropped session, an
/// aborted task, or a runtime shutting down) leaves the harness or its
/// descendants behind.
///
/// Only [`Session`](crate::Session) starts one: this module is private.
#[derive(Debug)]
pub struct Process {
    /// The group leader, until it has been reaped.
    child: Option<Box<dyn ChildWrapper>>,
    stderr: JoinHandle<String>,
}

impl Process {
    /// Starts `harness` in `cwd` as the leader of its own process group, with
    /// scrubbed environment and piped stdio. Returns the process and the
    /// harness's stdin and stdout, which carry ACP.
    pub fn spawn(
        harness: &HarnessConfig,
        cwd: &Path,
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
        for (name, secret) in &harness.env {
            let value = secret.resolve().map_err(|source| Error::Secret {
                name: name.clone(),
                source,
            })?;
            command.env(name, value.expose_secret());
        }
        let spawn_error = |source| Error::Spawn {
            command: harness.command.clone(),
            source,
        };
        let mut child = CommandWrap::from(command)
            .wrap(ProcessGroup::leader())
            .spawn()
            .map_err(spawn_error)?;
        let missing = || spawn_error(std::io::Error::other("stdio was not piped"));
        let stdin = child.stdin().take().ok_or_else(missing);
        let stdout = child.stdout().take().ok_or_else(missing);
        let stderr = child.stderr().take().ok_or_else(missing);
        let process = Self {
            child: Some(child),
            stderr: tokio::spawn(Self::stderr_tail(stderr?)),
        };
        Ok((process, stdin?, stdout?))
    }

    /// Logs the harness's stderr and keeps its last [`STDERR_TAIL_BYTES`]
    /// for the exit report, whatever its encoding or line lengths.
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

    /// Kills the whole process group, reaps it, and describes how it ended.
    pub async fn finish(mut self) -> String {
        let Some(child) = self.child.as_mut() else {
            return "harness already reaped".to_owned();
        };
        if let Err(error) = child.start_kill() {
            tracing::debug!(%error, "harness process group was already gone");
        }
        let status = match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => {
                // Reaped: its group id may be reused, so never signal it again.
                self.child = None;
                format!("harness exited ({status})")
            }
            Ok(Err(error)) => format!("harness could not be reaped: {error}"),
            Err(_elapsed) => "harness did not exit after being killed".to_owned(),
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
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child
            && let Err(error) = child.start_kill()
        {
            tracing::debug!(%error, "harness process group was already gone");
        }
    }
}
