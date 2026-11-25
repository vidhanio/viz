//! Index and worktree status, including ongoing Git operations.

use std::path::PathBuf;

use git2::{RepositoryState, Status, StatusOptions};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, check, path_bytes};

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Index and worktree status flags can coexist"
)]
pub struct StatusEntry {
    pub path: PathBuf,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
    pub conflicted: bool,
}

impl Repository {
    /// Checks whether the checkout can be removed without discarding changes
    /// or interrupting a Git operation.
    ///
    /// # Errors
    /// Returns an error for a dirty checkout or an in-progress Git operation.
    pub async fn require_clean(&self, cancel: &CancellationToken) -> Result<(), Error> {
        self.read(cancel, require_clean).await
    }

    /// Read the index and worktree changes, including untracked paths.
    ///
    /// # Errors
    /// Returns an error if the index, worktree, or status cannot be read.
    pub async fn status(&self, cancel: &CancellationToken) -> Result<Vec<StatusEntry>, Error> {
        self.read(cancel, status_entries).await
    }

    /// Report Git metadata for an in-progress operation.
    ///
    /// # Errors
    /// Returns an error if the repository cannot be opened.
    pub async fn operation(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        self.read(cancel, |repo, _| {
            use git2::RepositoryState as State;
            let operation = match repo.state() {
                State::Clean => return Ok(None),
                State::Merge => "merge",
                State::Revert | State::RevertSequence => "revert",
                State::CherryPick | State::CherryPickSequence => "cherry_pick",
                State::Bisect => "bisect",
                State::Rebase | State::RebaseInteractive | State::RebaseMerge => "rebase",
                State::ApplyMailbox | State::ApplyMailboxOrRebase => "apply",
            };
            Ok(Some(operation.to_owned()))
        })
        .await
    }
}

pub fn require_clean(repo: &git2::Repository, cancel: &CancellationToken) -> Result<(), Error> {
    if !status_entries(repo, cancel)?.is_empty() {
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

pub fn status_entries(
    repo: &git2::Repository,
    cancel: &CancellationToken,
) -> Result<Vec<StatusEntry>, Error> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    repo.statuses(Some(&mut options))?
        .iter()
        .map(|entry| {
            check(cancel)?;
            let flags = entry.status();
            Ok(StatusEntry {
                path: path_bytes(entry.path_bytes()).into(),
                staged: flags.intersects(
                    Status::INDEX_NEW
                        | Status::INDEX_MODIFIED
                        | Status::INDEX_DELETED
                        | Status::INDEX_RENAMED
                        | Status::INDEX_TYPECHANGE,
                ),
                unstaged: flags.intersects(
                    Status::WT_MODIFIED
                        | Status::WT_DELETED
                        | Status::WT_RENAMED
                        | Status::WT_TYPECHANGE
                        | Status::WT_UNREADABLE,
                ),
                untracked: flags.contains(Status::WT_NEW),
                conflicted: flags.contains(Status::CONFLICTED),
            })
        })
        .collect()
}
