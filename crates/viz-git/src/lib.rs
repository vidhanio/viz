//! Git repository discovery, branches, worktrees, and bot-home commits.
//!
//! Operations read Git's machine-readable output and let Git own the rules for
//! worktrees and refs. Dropping an operation's future terminates its Git
//! process gracefully.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Output, Stdio},
    time::Duration,
};

use rustix::process::{Pid, Signal, kill_process};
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
pub use history::Commit;
pub use repository::Repository;

const MAX_ERROR_CHARS: usize = 4 * 1024;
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
    command
}

struct GracefulChild {
    child: Option<Child>,
}

impl GracefulChild {
    fn spawn(command: &mut Command) -> Result<Self, Error> {
        Ok(Self {
            child: Some(command.spawn()?),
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
        Ok(status)
    }

    async fn terminate(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        if let Some(pid) = child.id() {
            signal_term(pid);
        }
        reap(child).await;
    }
}

impl Drop for GracefulChild {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let Some(pid) = child.id() else {
            return;
        };
        signal_term(pid);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            drop(child.start_kill());
            return;
        };
        drop(handle.spawn(reap(child)));
    }
}

fn signal_term(pid: u32) {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    if let Err(_error) = kill_process(pid, Signal::TERM) {
        // The process already exited; there is nothing left to signal.
    }
}

async fn reap(mut child: Child) {
    if timeout(TERMINATE_GRACE, child.wait()).await.is_err() {
        drop(child.start_kill());
        drop(child.wait().await);
    }
}

async fn read_all<R: AsyncRead + Unpin>(mut pipe: R) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).await?;
    Ok(bytes)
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
                tokio::try_join!(read_all(stdout), read_all(stderr), child.wait())?;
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
