//! Managed Git worktrees under `$STATE/worktrees/`.
//!
//! Git owns worktree registration and branch checkout. This module owns the
//! directory layout, worktree creation for a thread launch or fork, removal
//! after a thread is deleted, and the startup sweep of plain orphan
//! directories.

use std::path::{Path, PathBuf};

use viz_git::Repository;
use viz_protocol::{ThreadDeleted, ThreadSummary};

const SLUG_MAX: usize = 40;

/// Failure creating or locating a managed worktree.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] viz_git::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Conflict(String),
}

/// A worktree created for a thread, before the thread row exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    /// Absolute path of the new worktree.
    pub path: PathBuf,
    /// Main repository root the worktree belongs to.
    pub repository: PathBuf,
}

impl CreatedWorktree {
    /// Removes the worktree again when creating its thread fails.
    pub async fn discard(&self) {
        match Repository::open(&self.path).await {
            Ok(repository) => {
                if let Err(error) = repository.remove_worktree(&self.path).await {
                    tracing::warn!(
                        path = %self.path.display(),
                        %error,
                        "removing worktree after failed thread launch"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    path = %self.path.display(),
                    %error,
                    "opening worktree after failed thread launch"
                );
            }
        }
    }
}

/// The managed worktree root, shared by launches, deletions, and the sweep.
#[derive(Debug, Clone)]
pub struct ManagedWorktrees {
    root: PathBuf,
}

impl ManagedWorktrees {
    /// Creates the managed worktree root when absent and canonicalizes it.
    ///
    /// # Errors
    /// Returns an I/O error when the directory cannot be created or resolved.
    pub async fn open(root: PathBuf) -> std::io::Result<Self> {
        tokio::fs::create_dir_all(&root).await?;
        let root = tokio::fs::canonicalize(&root).await?;
        Ok(Self { root })
    }

    /// The managed worktree root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates a worktree for `branch` from the repository containing `cwd`.
    ///
    /// An existing local branch is checked out when it is free; otherwise a
    /// new branch is created from `HEAD`. The worktree lives at
    /// `<root>/<repo-slug>/<branch-slug>`.
    ///
    /// # Errors
    /// Returns an error when `cwd` is outside a Git repository, the branch is
    /// invalid or checked out elsewhere, the target path already exists, or
    /// Git cannot add the worktree.
    pub async fn create(&self, cwd: &str, branch: &str) -> Result<CreatedWorktree, Error> {
        let path = Path::new(cwd);
        let Some(repository) = Repository::main_root(path).await? else {
            return Err(Error::InvalidInput(format!(
                "working directory {cwd} is outside a Git repository"
            )));
        };
        let source = Repository::open(path).await?;
        let target = self.path_for(&repository, branch);
        match source.add_worktree(&target, branch).await {
            Ok(()) => Ok(CreatedWorktree {
                path: target,
                repository,
            }),
            Err(viz_git::Error::BranchCheckedOut(branch)) => Err(Error::Conflict(format!(
                "branch {branch:?} is already checked out"
            ))),
            Err(viz_git::Error::WorktreeExists) => Err(Error::Conflict(format!(
                "worktree path {} already exists",
                target.display()
            ))),
            Err(viz_git::Error::Invalid(message)) => Err(Error::InvalidInput(message.to_owned())),
            Err(error) => Err(error.into()),
        }
    }

    /// Removes a deleted thread's managed worktree when it is clean.
    ///
    /// A worktree shared with another thread, containing local changes, or
    /// failing removal is kept and reported. The branch is always kept.
    pub async fn after_thread_deleted(
        &self,
        summary: &ThreadSummary,
        remaining: &[ThreadSummary],
    ) -> ThreadDeleted {
        let Some(path) = self.managed_worktree(&summary.cwd).await else {
            return ThreadDeleted::NoWorktree;
        };
        let path_text = path.to_string_lossy().into_owned();
        if remaining
            .iter()
            .any(|thread| Self::thread_references(thread, &path))
        {
            return ThreadDeleted::Kept {
                path: path_text,
                reason: "another thread uses this worktree".to_owned(),
            };
        }
        let repository = match Repository::open(&path).await {
            Ok(repository) => repository,
            Err(error) => {
                return ThreadDeleted::Kept {
                    path: path_text,
                    reason: format!("cannot open worktree: {error}"),
                };
            }
        };
        match repository.status().await {
            Ok(status) if !status.is_clean() => {
                return ThreadDeleted::Kept {
                    path: path_text,
                    reason: "worktree has local changes".to_owned(),
                };
            }
            Ok(_) => {}
            Err(error) => {
                return ThreadDeleted::Kept {
                    path: path_text,
                    reason: format!("cannot inspect worktree: {error}"),
                };
            }
        }
        match repository.remove_worktree(&path).await {
            Ok(()) => ThreadDeleted::Removed { path: path_text },
            Err(error) => ThreadDeleted::Kept {
                path: path_text,
                reason: error.to_string(),
            },
        }
    }

    /// Removes plain orphan directories under the root that no thread
    /// references and that Git does not know as a checkout.
    pub async fn sweep(&self, threads: &[ThreadSummary]) {
        let mut repositories = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %self.root.display(), %error, "reading managed worktree root");
                return;
            }
        };
        loop {
            let repository_dir = match repositories.next_entry().await {
                Ok(Some(entry)) => entry.path(),
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(path = %self.root.display(), %error, "listing managed worktrees");
                    break;
                }
            };
            let is_dir = tokio::fs::symlink_metadata(&repository_dir)
                .await
                .is_ok_and(|metadata| metadata.is_dir());
            if is_dir {
                self.sweep_repository(&repository_dir, threads).await;
            }
        }
    }

    async fn sweep_repository(&self, repository_dir: &Path, threads: &[ThreadSummary]) {
        let mut entries = match tokio::fs::read_dir(repository_dir).await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %repository_dir.display(), %error, "listing repository worktrees");
                return;
            }
        };
        let mut kept = 0_usize;
        loop {
            let path = match entries.next_entry().await {
                Ok(Some(entry)) => entry.path(),
                Ok(None) => break,
                Err(error) => {
                    kept = kept.saturating_add(1);
                    tracing::warn!(path = %repository_dir.display(), %error, "listing repository worktrees");
                    break;
                }
            };
            let is_dir = tokio::fs::symlink_metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_dir());
            if !is_dir
                || threads
                    .iter()
                    .any(|thread| Self::thread_references(thread, &path))
                || Repository::open(&path).await.is_ok()
            {
                kept = kept.saturating_add(1);
                continue;
            }
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => {
                    tracing::info!(path = %path.display(), "removed orphan worktree directory");
                }
                Err(error) => {
                    kept = kept.saturating_add(1);
                    tracing::warn!(path = %path.display(), %error, "removing orphan worktree directory");
                }
            }
        }
        if kept == 0
            && let Err(error) = tokio::fs::remove_dir(repository_dir).await
        {
            tracing::debug!(path = %repository_dir.display(), %error, "removing empty repository directory");
        }
    }

    async fn managed_worktree(&self, cwd: &str) -> Option<PathBuf> {
        let cwd = Path::new(cwd);
        if !self.contains(cwd) {
            return None;
        }
        let repository = Repository::open(cwd).await.ok()?;
        let checkout = repository.checkout()?;
        self.contains(checkout).then(|| checkout.to_path_buf())
    }

    fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }

    fn path_for(&self, repository: &Path, branch: &str) -> PathBuf {
        let name = repository.file_name().map_or_else(
            || "repo".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        self.root
            .join(slug(&name, "repo"))
            .join(slug(branch, "worktree"))
    }

    fn thread_references(thread: &ThreadSummary, path: &Path) -> bool {
        let cwd = Path::new(&thread.cwd);
        within(cwd, path)
            || thread
                .worktree
                .as_deref()
                .is_some_and(|worktree| within(Path::new(worktree), path))
    }
}

fn within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn slug(text: &str, fallback: &str) -> String {
    let mut slug = String::new();
    for word in text
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if slug.len() + word.len() + usize::from(!slug.is_empty()) > SLUG_MAX {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word.to_ascii_lowercase());
    }
    if slug.is_empty() {
        fallback.to_owned()
    } else {
        slug
    }
}
