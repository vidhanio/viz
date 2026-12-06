//! Repository operations for the workspace runtime.
//!
//! Git reads, worktree management, and repository setup, all in process with
//! gitoxide. The only program run is the repository's own `post-checkout`
//! hook after adding a worktree, as Git runs it.

mod branches;
mod changes;
mod files;
mod hooks;
mod repository;
mod status;
mod watch;

use std::{
    ffi::OsString,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub use branches::{Branch, Branches, Worktree, WorktreeRemoval};
pub use changes::{
    ChangedFile, Changes, Diff, DiffContent, DiffLineKind, FileDiff, FileKind, Hunk, HunkHeader,
    LineStats,
};
pub use files::{FileMatch, PathKind, find_files};
pub use repository::{Identity, Repository, fast_head_branch, head_path};
use tokio_util::sync::CancellationToken;
pub use watch::StatusWatch;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] gix::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Watch(#[from] notify::Error),
    #[error(transparent)]
    Walk(#[from] ignore::Error),
    #[error("the post-checkout hook failed ({status}): {message}")]
    Hook {
        status: std::process::ExitStatus,
        message: String,
    },
    #[error("the post-checkout hook timed out")]
    HookTimeout,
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

impl<E: std::error::Error + Send + Sync + 'static> From<gix::Exn<E>> for Error
where
    gix::Error: From<gix::Exn<E>>,
{
    fn from(error: gix::Exn<E>) -> Self {
        Self::Git(error.into())
    }
}

/// Cancellation for blocking work: the caller's token, mirrored into the flag
/// gitoxide polls during long operations.
pub(crate) struct Cancel {
    token: CancellationToken,
    flag: Arc<AtomicBool>,
}

impl Cancel {
    fn check(&self) -> Result<(), Error> {
        check(&self.token)
    }

    /// The flag gitoxide checks; set once the token is cancelled.
    fn flag(&self) -> &AtomicBool {
        &self.flag
    }

    fn shared_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}

fn check(cancel: &CancellationToken) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Runs `job` on the blocking pool. Cancelling `cancel`, or dropping the
/// returned future, cancels the job's token and raises its gitoxide flag.
async fn blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    job: impl FnOnce(&Cancel) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let token = cancel.child_token();
    let _cancel_on_drop = token.clone().drop_guard();
    let flag = Arc::new(AtomicBool::new(false));
    let raise = {
        let (token, flag) = (token.clone(), Arc::clone(&flag));
        tokio::spawn(async move {
            token.cancelled().await;
            flag.store(true, Ordering::Relaxed);
        })
    };
    let result = tokio::task::spawn_blocking(move || {
        let cancel = Cancel { token, flag };
        cancel.check()?;
        match job(&cancel) {
            Err(_) if cancel.token.is_cancelled() => Err(Error::Cancelled),
            other => other,
        }
    })
    .await;
    raise.abort();
    result?
}

#[cfg(unix)]
fn path_bytes(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
fn path_bytes(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}
