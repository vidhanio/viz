//! Index and worktree status, including ongoing Git operations.

use gix::status::{
    Item, UntrackedFiles, index_worktree,
    plumbing::index_as_worktree::{Change, EntryStatus},
};
use tokio_util::sync::CancellationToken;

use crate::{Cancel, Error, Repository};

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

/// Fails on the first staged, unstaged, or untracked (but not ignored) change,
/// or an operation in progress.
pub fn require_clean(repo: &gix::Repository, cancel: &Cancel) -> Result<(), Error> {
    guard_conflicts(repo)?;
    let items = repo
        .status(gix::progress::Discard)?
        .untracked_files(UntrackedFiles::Collapsed)
        .index_worktree_submodules(None)
        .should_interrupt_owned(cancel.shared_flag())
        .into_iter(None)?;
    for item in items {
        cancel.check()?;
        if changes_content(&item?) {
            return Err(Error::Dirty);
        }
    }
    Ok(())
}

/// Whether a status item changes the checkout, rather than only recording
/// stale file metadata in the index.
fn changes_content(item: &Item) -> bool {
    match item {
        Item::TreeIndex(_) | Item::IndexWorktree(index_worktree::Item::Rewrite { .. }) => true,
        Item::IndexWorktree(index_worktree::Item::Modification { status, .. }) => matches!(
            status,
            EntryStatus::Conflict { .. }
                | EntryStatus::IntentToAdd
                | EntryStatus::Change(
                    Change::Removed | Change::Type { .. } | Change::Modification { .. }
                )
        ),
        Item::IndexWorktree(index_worktree::Item::DirectoryContents { entry, .. }) => {
            entry.status == gix::dir::entry::Status::Untracked
        }
    }
}

/// Fails while a merge, rebase, or similar is under way, or the index holds
/// conflicts.
pub fn guard_conflicts(repo: &gix::Repository) -> Result<(), Error> {
    let conflicted = repo
        .index_or_empty()?
        .entries()
        .iter()
        .any(|entry| entry.stage_raw() != 0);
    if repo.state().is_some() || conflicted {
        return Err(Error::Conflicted);
    }
    Ok(())
}
