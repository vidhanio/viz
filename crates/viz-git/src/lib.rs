//! Repository operations for the workspace runtime.
//!
//! Reads use Git's machine-readable output; worktree changes use the commands
//! that own their rules (hooks, locks, branch validation). Cancelling a call
//! drops and kills the Git process.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::{io::AsyncReadExt as _, process::Command};
use tokio_util::sync::CancellationToken;

mod branches;
mod changes;
mod files;
mod repository;
mod watch;

pub use branches::{Branch, Branches, Worktree, WorktreeRemoval};
pub use changes::{
    ChangedFile, Changes, Diff, DiffContent, DiffLineKind, FileDiff, FileKind, Hunk, HunkHeader,
    LineStats,
};
pub use files::{FileMatch, PathKind, find_files};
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
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("repository has no working tree")]
    Bare,
    #[error("directory is outside a Git repository")]
    NotRepository,
}

impl Repository {
    /// Resolve the repository containing `path` through `git rev-parse`.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be discovered.
    pub async fn discover(path: &Path, cancel: &CancellationToken) -> Result<Self, Error> {
        repository::discover(path, cancel).await
    }

    #[must_use]
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The current branch, if `HEAD` is attached.
    ///
    /// # Errors
    /// Returns an error if `HEAD` cannot be read.
    pub async fn branch(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        repository::branch(self, cancel).await
    }

    /// Staged and unstaged changes within shared file and path budgets.
    ///
    /// # Errors
    /// Returns an error when Git cannot report status or diffs.
    pub async fn changes(&self, cancel: &CancellationToken) -> Result<Changes, Error> {
        changes::changes(self, cancel).await
    }

    /// Staged and unstaged patches within a shared byte budget.
    ///
    /// # Errors
    /// Returns an error when Git cannot report status or diffs.
    pub async fn diff(&self, max_bytes: usize, cancel: &CancellationToken) -> Result<Diff, Error> {
        changes::diff(self, max_bytes, cancel).await
    }

    /// Local and remote-tracking branches with checkout information.
    ///
    /// # Errors
    /// Returns an error when references or worktrees cannot be listed.
    pub async fn branches(&self, cancel: &CancellationToken) -> Result<Branches, Error> {
        branches::branches(self, cancel).await
    }

    /// The main checkout first, then each linked worktree.
    ///
    /// # Errors
    /// Returns an error when Git cannot list worktrees.
    pub async fn worktrees(&self, cancel: &CancellationToken) -> Result<Vec<Worktree>, Error> {
        branches::worktrees(self, cancel).await
    }

    /// Create a branch at `base` and check it out at `path`, running Git's
    /// `post-checkout` hook. A failed add removes the worktree and branch.
    ///
    /// # Errors
    /// Returns an error when the branch or path is invalid or Git fails.
    pub async fn add_worktree_from(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        branches::add_worktree_from(self, path, branch, base, cancel).await
    }

    /// Delete a local branch that is not checked out in any worktree.
    ///
    /// # Errors
    /// Returns an error when the branch is checked out or deletion fails.
    pub async fn discard_branch(
        &self,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        branches::discard_branch(self, branch, cancel).await
    }

    /// Remove another worktree of this repository, refusing local changes
    /// unless `mode` discards them.
    ///
    /// # Errors
    /// Returns an error when `path` is not a linked worktree of this
    /// repository, has changes, or cannot be removed.
    pub async fn remove_worktree_with(
        &self,
        path: impl AsRef<Path>,
        mode: WorktreeRemoval,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        branches::remove_worktree_with(self, path.as_ref(), mode, cancel).await
    }

    /// Fails on staged, unstaged, or untracked changes, unresolved conflicts,
    /// or an in-progress merge, rebase, cherry-pick, revert, or bisect.
    ///
    /// # Errors
    /// Returns an error when the checkout is not clean.
    pub async fn require_clean(&self, cancel: &CancellationToken) -> Result<(), Error> {
        require_clean(self, cancel).await
    }

    /// Watch the checkout and Git metadata, coalescing events for `debounce`.
    ///
    /// # Errors
    /// Returns an error if the filesystem watcher cannot be created.
    pub async fn watch(
        &self,
        debounce: std::time::Duration,
        cancel: &CancellationToken,
    ) -> Result<StatusWatch, Error> {
        watch::watch(self, debounce, cancel).await
    }

    fn open_path(&self) -> &Path {
        self.identity
            .checkout
            .as_deref()
            .unwrap_or(&self.identity.git_dir)
    }

    fn checkout_path(&self) -> Result<&Path, Error> {
        self.identity.checkout.as_deref().ok_or(Error::Bare)
    }
}

const OPERATIONS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
    "sequencer",
];

async fn require_clean(repo: &Repository, cancel: &CancellationToken) -> Result<(), Error> {
    for operation in OPERATIONS {
        if tokio::fs::try_exists(repo.identity.git_dir.join(operation)).await? {
            return Err(Error::Conflicted);
        }
    }
    let mut command = command(repo.open_path());
    command.args(["status", "--porcelain=v2", "-z", "--untracked-files=normal"]);
    let output = run(command, cancel).await?;
    if output.is_empty() {
        return Ok(());
    }
    if output
        .split(|byte| *byte == 0)
        .any(|entry| entry.starts_with(b"u "))
    {
        Err(Error::Conflicted)
    } else {
        Err(Error::Dirty)
    }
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
    let output = tokio::select! {
        () = cancel.cancelled() => return Err(Error::Cancelled),
        output = command.output() => output?,
    };
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure(&command, &output.stderr))
    }
}

/// Runs a command whose exit code 1 means "no value", as `symbolic-ref -q`
/// and `show-ref --verify --quiet` do.
async fn run_optional(
    mut command: Command,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, Error> {
    let output = tokio::select! {
        () = cancel.cancelled() => return Err(Error::Cancelled),
        output = command.output() => output?,
    };
    match output.status.code() {
        Some(0) => Ok(Some(output.stdout)),
        Some(1) => Ok(None),
        _ => Err(failure(&command, &output.stderr)),
    }
}

/// Runs a command, reading at most `limit` stdout bytes. The flag reports
/// whether more output was cut off.
async fn run_limited(
    mut command: Command,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, bool), Error> {
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("git stdout is piped");
    let mut buffer = Vec::new();
    let mut limited = stdout.take((limit as u64).saturating_add(1));
    let read = tokio::select! {
        () = cancel.cancelled() => return Err(Error::Cancelled),
        read = limited.read_to_end(&mut buffer) => read?,
    };
    drop(limited);
    let truncated = read > limit;
    buffer.truncate(limit);
    if truncated {
        drop(child);
        return Ok((buffer, true));
    }
    let status = child.wait().await?;
    if status.success() {
        return Ok((buffer, false));
    }
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut stderr).await?;
    }
    Err(failure(&command, &stderr))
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
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        OsString::from_vec(bytes.to_vec()).into()
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(bytes).into_owned().into()
    }
}

fn trim_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}
