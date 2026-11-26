//! Index and worktree status, including ongoing Git operations.

use git2::{RepositoryState, StatusOptions};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, check};

impl Repository {
    /// Checks whether the checkout can be removed without discarding changes
    /// or interrupting a Git operation.
    ///
    /// # Errors
    /// Returns an error for a dirty checkout or an in-progress Git operation.
    pub async fn require_clean(&self, cancel: &CancellationToken) -> Result<(), Error> {
        self.read(cancel, require_clean).await
    }
}

pub fn require_clean(repo: &git2::Repository, cancel: &CancellationToken) -> Result<(), Error> {
    check(cancel)?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).include_ignored(false);
    if !repo.statuses(Some(&mut options))?.is_empty() {
        return Err(Error::Dirty);
    }
    guard_conflicts(repo)
}

pub fn guard_conflicts(repo: &git2::Repository) -> Result<(), Error> {
    if repo.state() != RepositoryState::Clean || repo.index()?.has_conflicts() {
        return Err(Error::Conflicted);
    }
    Ok(())
}
