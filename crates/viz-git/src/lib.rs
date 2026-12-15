//! Git repository discovery, worktrees, status, diffs, and history.
//!
//! Operations read Git's machine-readable output and let Git own the rules for
//! worktrees, diffs, and refs. Dropping an operation's future kills its Git
//! process.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Output, Stdio},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Command,
};

mod branches;
mod changes;
mod files;
mod history;
mod repository;

pub use branches::{Branch, Worktree};
pub use changes::{ChangedFile, Diff, FileState, Status};
pub use history::Commit;
pub use repository::Repository;

const MAX_ERROR_BYTES: usize = 16 * 1024;
const MAX_ERROR_CHARS: usize = 4 * 1024;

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
    /// A blocking worker task failed.
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    /// Git printed output this crate could not parse.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// The repository has no working tree.
    #[error("repository has no working tree")]
    Bare,
    /// The path is not inside a Git repository.
    #[error("directory is outside a Git repository")]
    NotRepository,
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
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn output(command: &mut Command) -> Result<Output, Error> {
    Ok(command.output().await?)
}

async fn run(mut command: Command) -> Result<Vec<u8>, Error> {
    let output = output(&mut command).await?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure(&command, &output.stderr))
    }
}

struct Bounded {
    stdout: Vec<u8>,
    truncated: bool,
    stderr: Vec<u8>,
    status: ExitStatus,
}

/// Runs a command, retaining at most `limit` bytes of stdout and draining the
/// rest so the child never blocks on a full pipe.
async fn run_bounded(command: &mut Command, limit: usize) -> Result<Bounded, Error> {
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or(Error::Invalid("git stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(Error::Invalid("git stderr pipe"))?;
    let (stdout, stderr, status) = tokio::try_join!(
        read_bounded(stdout, limit),
        read_bounded(stderr, MAX_ERROR_BYTES),
        child.wait(),
    )?;
    Ok(Bounded {
        stdout: stdout.bytes,
        truncated: stdout.truncated,
        stderr: stderr.bytes,
        status,
    })
}

struct BoundedRead {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut pipe: R,
    limit: usize,
) -> std::io::Result<BoundedRead> {
    let mut bytes = Vec::new();
    let truncated = {
        let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
        let mut limited = (&mut pipe).take(cap);
        limited.read_to_end(&mut bytes).await?;
        bytes.len() > limit
    };
    bytes.truncate(limit);
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(BoundedRead { bytes, truncated })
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
