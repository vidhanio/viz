//! Repository operations for the workspace runtime.
//!
//! Reads use Git's machine-readable output; worktree changes use the commands
//! that own their rules (hooks, locks, branch validation). Cancelling a call
//! drops and kills the Git process.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Output, Stdio},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Command,
};
use tokio_util::sync::CancellationToken;

mod branches;
mod changes;
mod files;
mod history;
mod repository;
mod watch;

pub use branches::{Branch, Branches, Worktree, WorktreeRemoval};
pub use changes::{
    ChangePaths, ChangedFile, Changes, Diff, DiffContent, DiffLineKind, FileDiff, FileKind, Hunk,
    HunkHeader, LineStats,
};
pub use files::{FileMatch, PathKind, find_files};
pub use history::{Commit, DreamOutcome, Merge, RevertMode, Signature};
pub use repository::{Identity, Repository, fast_head_branch, head_path};
pub use watch::StatusWatch;

const MAX_ERROR_CHARS: usize = 4_096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("git {args} failed: {stderr}")]
    Git { args: String, stderr: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Watch(#[from] notify::Error),
    #[error("operation cancelled")]
    Cancelled,
    #[error("other threads are running in this checkout")]
    Busy,
    #[error("repository operation or unresolved conflicts in progress")]
    Conflicted,
    #[error("worktree has local changes")]
    Dirty,
    #[error("post-checkout hook failed: {0}")]
    Hook(String),
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("repository has no working tree")]
    Bare,
    #[error("cannot revert while tracked or staged changes are uncommitted")]
    UncommittedChanges,
    #[error("failed to abort the interrupted revert: {0}")]
    RevertAbort(#[source] Box<Self>),
    #[error("the commit succeeded but its metadata could not be read: {0}")]
    PostCommit(#[source] Box<Self>),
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

async fn run(mut command: Command, cancel: &CancellationToken) -> Result<Vec<u8>, Error> {
    let output = output(&mut command, cancel).await?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure(&command, &output.stderr))
    }
}

async fn output(command: &mut Command, cancel: &CancellationToken) -> Result<Output, Error> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::Cancelled),
        output = command.output() => Ok(output?),
    }
}

/// Runs a command, reading at most `limit` stdout bytes. The flag reports
/// whether more output was cut off.
async fn run_limited(
    mut command: Command,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, bool), Error> {
    let output = bounded(&mut command, limit, cancel).await?;
    if output.status.success() {
        Ok((output.stdout, output.truncated))
    } else {
        Err(failure(&command, &output.stderr))
    }
}

struct BoundedOutput {
    stdout: Vec<u8>,
    truncated: bool,
    stderr: Vec<u8>,
    status: ExitStatus,
}

async fn bounded(
    command: &mut Command,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<BoundedOutput, Error> {
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or(Error::Invalid("git stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(Error::Invalid("git stderr pipe"))?;
    let read = async {
        let (stdout, stderr) = tokio::try_join!(
            read_bounded(stdout, limit),
            read_bounded(stderr, MAX_ERROR_CHARS * 4),
        )?;
        Ok::<_, std::io::Error>((stdout, stderr))
    };
    let (read, status) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::Cancelled),
        result = async { tokio::join!(read, child.wait()) } => result,
    };
    let (stdout, stderr) = read?;
    Ok(BoundedOutput {
        stdout: stdout.bytes,
        truncated: stdout.truncated,
        stderr: stderr.bytes,
        status: status?,
    })
}

#[derive(Debug)]
pub(crate) struct BoundedRead {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

pub(crate) async fn read_bounded<R: AsyncRead + Unpin>(
    pipe: R,
    limit: usize,
) -> std::io::Result<BoundedRead> {
    let mut buffer = Vec::new();
    let mut pipe = pipe.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1));
    pipe.read_to_end(&mut buffer).await?;
    let truncated = buffer.len() > limit;
    buffer.truncate(limit);
    let mut rest = pipe.into_inner();
    tokio::io::copy(&mut rest, &mut tokio::io::sink()).await?;
    Ok(BoundedRead {
        bytes: buffer,
        truncated,
    })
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
