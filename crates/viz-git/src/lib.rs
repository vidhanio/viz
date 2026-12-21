//! Git repository discovery, branches, worktrees, and bot-home commits.
//!
//! Operations read Git's machine-readable output and let Git own the rules for
//! worktrees and refs. Dropping an operation's future terminates its Git
//! process gracefully.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{Child, ChildStderr, ChildStdout, Command},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

mod branches;
mod history;
mod repository;

pub use branches::{Branch, Worktree};
pub use repository::Repository;

const MAX_ERROR_CHARS: usize = 4 * 1024;
const MAX_STDERR_BYTES: usize = MAX_ERROR_CHARS * 4;
const TERMINATE_GRACE: Duration = Duration::from_millis(500);

/// Errors from Git repository operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A Git command exited unsuccessfully.
    #[error("git {args} failed: {stderr}")]
    Git {
        /// The arguments passed to Git.
        args: String,
        /// Git's error output.
        stderr: String,
    },
    /// A filesystem operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Git printed output this crate could not parse.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// The branch is already checked out in a worktree.
    #[error("branch {0} is already checked out")]
    BranchCheckedOut(String),
    /// A file or directory already exists at the worktree path.
    #[error("worktree path already exists")]
    WorktreeExists,
    /// The repository has no working tree.
    #[error("repository has no working tree")]
    Bare,
    /// The path is not inside a Git repository.
    #[error("directory is outside a Git repository")]
    NotRepository,
    /// A Git command was cancelled before completing.
    #[error("git command cancelled")]
    Cancelled,
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.process_group(0);
    command
}

#[derive(Debug, Clone, Copy, Default)]
struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn new(pid: u32) -> Self {
        Self(i32::try_from(pid).ok().and_then(Pid::from_raw))
    }

    fn terminate(self) {
        if let Some(group) = self.0
            && let Err(_error) = kill_process_group(group, Signal::TERM)
        {
            // The process group already exited; there is nothing left to
            // signal.
        }
    }

    fn kill(self) {
        if let Some(group) = self.0
            && let Err(_error) = kill_process_group(group, Signal::KILL)
        {
            // The process group already exited; there is nothing left to
            // signal.
        }
    }

    const fn disarm(&mut self) {
        self.0 = None;
    }
}

struct GracefulChild {
    child: Option<Child>,
    group: ProcessGroup,
}

impl GracefulChild {
    fn spawn(command: &mut Command) -> Result<Self, Error> {
        let child = command.spawn()?;
        let group = ProcessGroup::new(child.id().unwrap_or_default());
        Ok(Self {
            child: Some(child),
            group,
        })
    }

    fn take_pipes(&mut self) -> Result<(ChildStdout, ChildStderr), Error> {
        let Some(child) = self.child.as_mut() else {
            return Err(Error::Invalid("git process"));
        };
        let stdout = child
            .stdout
            .take()
            .ok_or(Error::Invalid("git stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(Error::Invalid("git stderr pipe"))?;
        Ok((stdout, stderr))
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = {
            let Some(child) = self.child.as_mut() else {
                return Err(std::io::Error::other("git process missing"));
            };
            child.wait().await?
        };
        self.child = None;
        self.group.disarm();
        Ok(status)
    }

    async fn terminate(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let group = std::mem::take(&mut self.group);
        group.terminate();
        reap(child, group).await;
    }
}

impl Drop for GracefulChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let group = std::mem::take(&mut self.group);
        group.terminate();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            group.kill();
            drop(child.start_kill());
            return;
        };
        drop(handle.spawn(reap(child, group)));
    }
}

fn leader_exited(pid: Option<u32>) -> bool {
    let Some(pid) = pid
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
    else {
        return true;
    };
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    matches!(waitid(WaitId::Pid(pid), options), Ok(Some(_)))
}

async fn reap(mut child: Child, mut group: ProcessGroup) {
    let deadline = Instant::now() + TERMINATE_GRACE;
    while !leader_exited(child.id()) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Escalate while the leader is unreaped (or still running) so its zombie
    // pins the process group id until the group-wide SIGKILL is sent.
    group.kill();
    if timeout(TERMINATE_GRACE, child.wait()).await.is_err() {
        drop(child.start_kill());
        drop(child.wait().await);
    }
    group.disarm();
}

async fn read_all<R: AsyncRead + Unpin>(mut pipe: R) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).await?;
    Ok(bytes)
}

struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedBytes {
    const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let remaining = self.limit.saturating_sub(self.bytes.len());
        let take = remaining.min(chunk.len());
        self.bytes.extend_from_slice(&chunk[..take]);
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

async fn read_stderr<R: AsyncRead + Unpin>(mut pipe: R) -> std::io::Result<Vec<u8>> {
    let mut buffer = BoundedBytes::new(MAX_STDERR_BYTES);
    let mut chunk = [0_u8; 4096];
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.push(&chunk[..read]);
    }
    Ok(buffer.into_bytes())
}

async fn output_until(
    command: &mut Command,
    cancel: Option<&CancellationToken>,
) -> Result<Output, Error> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    let mut child = GracefulChild::spawn(command)?;
    let (stdout, stderr) = child.take_pipes()?;
    let result = {
        let mut operation = Box::pin(async {
            let (stdout, stderr, status) =
                tokio::try_join!(read_all(stdout), read_stderr(stderr), child.wait())?;
            Ok::<Output, Error>(Output {
                status,
                stdout,
                stderr,
            })
        });
        match cancel {
            Some(cancel) => tokio::select! {
                biased;
                result = &mut operation => Some(result),
                () = cancel.cancelled() => None,
            },
            None => Some(operation.await),
        }
    };
    if let Some(result) = result {
        result
    } else {
        child.terminate().await;
        Err(Error::Cancelled)
    }
}

async fn output(command: &mut Command) -> Result<Output, Error> {
    output_until(command, None).await
}

async fn run_until(
    mut command: Command,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, Error> {
    let output = output_until(&mut command, cancel).await?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure(&command, &output.stderr))
    }
}

async fn run(command: Command) -> Result<Vec<u8>, Error> {
    run_until(command, None).await
}

fn failure(command: &Command, stderr: &[u8]) -> Error {
    let args = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim().chars().take(MAX_ERROR_CHARS).collect();
    Error::Git { args, stderr }
}

fn bytes_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;
    OsString::from_vec(bytes.to_vec()).into()
}

fn trim_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

#[cfg(test)]
mod tests {
    use super::{BoundedBytes, MAX_STDERR_BYTES};

    #[test]
    fn bounded_bytes_keeps_only_the_configured_prefix() {
        let mut buffer = BoundedBytes::new(8);
        buffer.push(b"1234");
        buffer.push(b"567890");
        buffer.push(b"more");
        assert_eq!(buffer.into_bytes(), b"12345678");
    }

    #[test]
    fn stderr_buffer_cap_is_bounded() {
        let mut buffer = BoundedBytes::new(MAX_STDERR_BYTES);
        let chunk = vec![b'x'; 4096];
        for _ in 0..16 {
            buffer.push(&chunk);
        }
        assert_eq!(buffer.into_bytes().len(), MAX_STDERR_BYTES);
    }
}
