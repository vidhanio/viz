//! Harness launch configuration and the supervised subprocess it starts.

use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    process::Stdio,
    time::Duration,
};

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop, ProcessGroup};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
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

/// How many trailing stderr lines an exit report keeps.
const STDERR_TAIL_LINES: usize = 20;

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

impl HarnessConfig {
    /// Starts the harness in `cwd` as the leader of its own process group,
    /// with scrubbed environment and piped stdio. Returns the process and the
    /// harness's stdin and stdout, which carry ACP.
    ///
    /// # Errors
    ///
    /// Returns an error if a secret cannot be read or the executable cannot
    /// be started.
    pub fn spawn(&self, cwd: &Path) -> Result<(Process, ChildStdin, ChildStdout), Error> {
        let mut command = Command::new(&self.command);
        command
            .args(&self.args)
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
        for (name, secret) in &self.env {
            let value = secret.resolve().map_err(|source| Error::Secret {
                name: name.clone(),
                source,
            })?;
            command.env(name, value.expose_secret());
        }
        let spawn_error = |source| Error::Spawn {
            command: self.command.clone(),
            source,
        };
        let mut child = CommandWrap::from(command)
            .wrap(ProcessGroup::leader())
            .wrap(KillOnDrop)
            .spawn()
            .map_err(spawn_error)?;
        let missing = || spawn_error(std::io::Error::other("stdio was not piped"));
        let stdin = child.stdin().take().ok_or_else(missing)?;
        let stdout = child.stdout().take().ok_or_else(missing)?;
        let stderr = child.stderr().take().ok_or_else(missing)?;
        let process = Process {
            child,
            stderr: tokio::spawn(Process::stderr_tail(stderr)),
        };
        Ok((process, stdin, stdout))
    }
}

/// A running harness process group and the task collecting its stderr.
#[derive(Debug)]
pub struct Process {
    child: Box<dyn ChildWrapper>,
    stderr: JoinHandle<String>,
}

impl Process {
    /// Logs the harness's stderr and keeps its last lines for the exit report.
    async fn stderr_tail(stderr: ChildStderr) -> String {
        let mut lines = BufReader::new(stderr).lines();
        let mut tail = VecDeque::with_capacity(STDERR_TAIL_LINES);
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(target: "viz_acp::stderr", "{line}");
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        Vec::from(tail).join("\n")
    }

    /// Kills the whole process group, reaps it, and describes how it ended.
    pub async fn finish(mut self) -> String {
        if let Err(error) = self.child.start_kill() {
            tracing::debug!(%error, "harness process group was already gone");
        }
        let status = match tokio::time::timeout(REAP_TIMEOUT, self.child.wait()).await {
            Ok(Ok(status)) => format!("harness exited ({status})"),
            Ok(Err(error)) => format!("harness could not be reaped: {error}"),
            Err(_elapsed) => "harness did not exit after being killed".to_owned(),
        };
        let stderr = tokio::time::timeout(REAP_TIMEOUT, self.stderr)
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
