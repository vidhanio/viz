//! Fork a thread into a new thread seeded from its transcript.

use viz_protocol::{EntryId, ThreadId};

use crate::{
    store::{NewThread, Store, StoreError, StoredThread},
    threads::{Threads, ThreadsError},
    worktrees::{Error as WorktreesError, ManagedWorktrees},
};

/// Failure creating a forked thread.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Threads(#[from] ThreadsError),
    #[error(transparent)]
    Worktrees(#[from] WorktreesError),
}

/// A request to fork one thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkRequest {
    /// Source thread to copy settings and transcript from.
    pub source: ThreadId,
    /// Copy entries up to and including this sequence number (all if `None`).
    pub up_to_seq: Option<i64>,
    /// Title override; defaults to the source title.
    pub title: Option<String>,
    /// Optional branch name for a dedicated managed worktree.
    pub worktree_branch: Option<String>,
}

/// Creates a new thread from an existing thread's settings and transcript.
#[derive(Debug, Clone)]
pub struct Fork {
    store: Store,
    threads: Threads,
    worktrees: ManagedWorktrees,
}

impl Fork {
    /// Builds a fork operation over the server's store, threads, and worktrees.
    #[must_use]
    pub const fn new(store: Store, threads: Threads, worktrees: ManagedWorktrees) -> Self {
        Self {
            store,
            threads,
            worktrees,
        }
    }

    /// Creates the forked thread and copies the source transcript into it.
    ///
    /// The new thread has no session id, so a fresh session is seeded from the
    /// copied transcript by the existing fresh-session seed mechanism.
    ///
    /// # Errors
    /// Returns an error when the source does not exist, a worktree cannot be
    /// created, or the thread or its transcript cannot be stored.
    pub async fn create(&self, request: ForkRequest) -> Result<StoredThread, Error> {
        let Some(source) = self.store.get_thread(request.source.clone()).await? else {
            return Err(StoreError::NoThread(request.source).into());
        };
        let (cwd, worktree, repository, created) = match request.worktree_branch.as_deref() {
            Some(branch) => {
                let created = self.worktrees.create(&source.summary.cwd, branch).await?;
                let path = created.path.to_string_lossy().into_owned();
                let repository = created.repository.to_string_lossy().into_owned();
                (path.clone(), Some(path), repository, Some(created))
            }
            None => (
                source.summary.cwd.clone(),
                None,
                source.summary.repo.clone(),
                None,
            ),
        };
        let mut thread = NewThread::new(cwd, repository);
        thread.title = request
            .title
            .unwrap_or_else(|| source.summary.title.clone());
        thread.worktree = worktree;
        thread.harness = source.summary.harness.clone();
        thread.model = source.summary.model.clone();
        thread.options = source.options;
        thread.permissions = Some(source.permissions);
        let stored = match self.threads.launch(thread).await {
            Ok(stored) => stored,
            Err(error) => {
                if let Some(created) = &created {
                    created.discard().await;
                }
                return Err(error.into());
            }
        };
        self.copy_transcript(&source.summary.id, &stored.summary.id, request.up_to_seq)
            .await?;
        Ok(stored)
    }

    async fn copy_transcript(
        &self,
        source: &ThreadId,
        target: &ThreadId,
        up_to_seq: Option<i64>,
    ) -> Result<(), StoreError> {
        for entry in self.store.read_all_entries(source.clone()).await? {
            if up_to_seq.is_some_and(|limit| entry.seq > limit) {
                break;
            }
            self.store
                .upsert_entry(target.clone(), EntryId::new(), None, entry.data)
                .await?;
        }
        Ok(())
    }
}
