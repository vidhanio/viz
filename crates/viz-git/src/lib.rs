//! Repository operations for the workspace runtime.
//!
//! Git reads, worktree management, and repository setup.

mod branches;
mod changes;
mod clone;
mod command;
mod files;
mod repository;
mod status;
mod watch;

use std::ffi::OsString;

pub use branches::{Branch, Branches, Worktree, WorktreeRemoval};
pub use changes::{ChangedFile, Changes, FileKind, LineStats};
pub use clone::{ClonePhase, CloneProgress, clone_repository};
pub use command::CommandFailure;
pub use files::{FileMatch, PathKind, find_files};
pub use repository::{Identity, Repository, fast_head_branch};
use tokio_util::sync::CancellationToken;
pub use watch::StatusWatch;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] git2::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Watch(#[from] notify::Error),
    #[error(transparent)]
    Walk(#[from] ignore::Error),
    #[error("git {operation} failed ({status}): {message}")]
    Command {
        operation: &'static str,
        status: std::process::ExitStatus,
        kind: CommandFailure,
        message: String,
    },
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

fn check(cancel: &CancellationToken) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    job: impl FnOnce(&CancellationToken) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let cancel = cancel.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        check(&cancel)?;
        job(&cancel)
    })
    .await?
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
