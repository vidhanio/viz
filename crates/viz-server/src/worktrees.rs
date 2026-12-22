//! Managed Git worktrees under `$STATE/worktrees/`.
//!
//! Git owns worktree registration and branch checkout. This module owns the
//! directory layout, worktree creation and removal, and the shallow
//! empty-directory sweep. A thread owns a worktree only through its `worktree`
//! field; plain launches inherit or adopt unowned managed checkouts, while
//! moves cannot acquire paths under the root.

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use viz_git::Repository;
use viz_protocol::{ThreadDeleted, ThreadSummary};

const SLUG_MAX: usize = 40;
const HASH_CHARS: usize = 12;

/// Failure creating or locating a managed worktree.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] viz_git::Error),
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

    /// Creates a worktree for `branch` from the repository containing `cwd`.
    ///
    /// An existing local branch is checked out when it is free; otherwise a
    /// new branch is created from `HEAD`. The worktree lives at
    /// `<root>/<repo-slug>-<repo-hash>/<branch-slug>-<branch-hash>`, where the
    /// repository root and original branch are hashed to disambiguate shared
    /// basenames and long or punctuation-only branch differences.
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

    /// Removes a deleted thread's owned worktree when it is clean.
    ///
    /// Only the thread whose `worktree` field names a managed checkout owns
    /// it. Inherited references keep the owner's checkout alive and the last
    /// inherited reference cleans it when the owner is already gone. A
    /// worktree shared with another thread, dirty, or failing removal is kept
    /// and reported. The branch is always kept.
    pub async fn after_thread_deleted(
        &self,
        summary: &ThreadSummary,
        remaining: &[ThreadSummary],
    ) -> ThreadDeleted {
        let (path, owned) = if let Some(path) = summary
            .worktree
            .as_deref()
            .map(Path::new)
            .filter(|path| self.contains(path))
        {
            (path.to_path_buf(), true)
        } else {
            let Some(path) = containing_worktree(&self.root, Path::new(&summary.cwd)) else {
                return ThreadDeleted::NoWorktree;
            };
            (path, false)
        };
        let path_text = path.to_string_lossy().into_owned();
        if remaining
            .iter()
            .any(|thread| Self::thread_references(thread, &path))
        {
            return if owned {
                Self::kept(path_text, "another thread uses this worktree")
            } else {
                ThreadDeleted::NoWorktree
            };
        }
        if !path.exists() {
            return ThreadDeleted::Removed { path: path_text };
        }
        let repository = match Repository::open(&path).await {
            Ok(repository) => repository,
            Err(error) => return Self::kept(path_text, format!("cannot open worktree: {error}")),
        };
        match repository.remove_worktree(&path).await {
            Ok(()) => ThreadDeleted::Removed { path: path_text },
            Err(viz_git::Error::Git { stderr, .. })
                if stderr.contains("modified or untracked files") =>
            {
                Self::kept(
                    path_text,
                    format!("worktree has local changes: {}", stderr.trim()),
                )
            }
            Err(error) => Self::kept(path_text, error.to_string()),
        }
    }

    /// Removes only shallow empty orphan directories under the root.
    ///
    /// `remove_dir` refuses nonempty, referenced, and ambiguous directories,
    /// leaving Git-known and user leftovers untouched.
    pub async fn sweep(&self, threads: &[ThreadSummary]) {
        let Ok(mut repositories) = tokio::fs::read_dir(&self.root).await else {
            return;
        };
        while let Ok(Some(repository)) = repositories.next_entry().await {
            let repository = repository.path();
            if !is_real_directory(&repository).await {
                continue;
            }
            let Ok(mut entries) = tokio::fs::read_dir(&repository).await else {
                continue;
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if is_real_directory(&path).await
                    && !Self::references(threads, &path)
                    && tokio::fs::remove_dir(&path).await.is_ok()
                {
                    tracing::info!(path = %path.display(), "removed empty worktree directory");
                }
            }
            if !Self::references(threads, &repository)
                && tokio::fs::remove_dir(&repository).await.is_ok()
            {
                tracing::info!(path = %repository.display(), "removed empty repository directory");
            }
        }
    }

    fn kept(path: String, reason: impl Into<String>) -> ThreadDeleted {
        ThreadDeleted::Kept {
            path,
            reason: reason.into(),
        }
    }

    /// Whether `path` lies under the managed worktree root.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }

    /// The managed worktree root containing `cwd`, when `cwd` is inside one.
    #[must_use]
    pub fn managed_path(&self, cwd: &Path) -> Option<PathBuf> {
        containing_worktree(&self.root, cwd)
    }

    /// Whether any thread references the worktree at `path`.
    #[must_use]
    pub fn references_any(threads: &[ThreadSummary], path: &Path) -> bool {
        Self::references(threads, path)
    }

    fn path_for(&self, repository: &Path, branch: &str) -> PathBuf {
        let name = repository.file_name().map_or_else(
            || "repo".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let repository_key = repository.to_string_lossy();
        let repository_dir = format!("{}-{}", slug(&name, "repo"), short_hash(&repository_key));
        let branch_dir = format!("{}-{}", slug(branch, "worktree"), short_hash(branch));
        self.root.join(repository_dir).join(branch_dir)
    }

    fn references(threads: &[ThreadSummary], path: &Path) -> bool {
        threads
            .iter()
            .any(|thread| Self::thread_references(thread, path))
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

async fn is_real_directory(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
}

fn containing_worktree(root: &Path, cwd: &Path) -> Option<PathBuf> {
    let relative = cwd.strip_prefix(root).ok()?;
    let mut components = relative.iter();
    let repository = components.next()?;
    let worktree = components.next()?;
    Some(root.join(repository).join(worktree))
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

fn short_hash(value: &str) -> String {
    let mut hash = hex::encode(Sha256::digest(value.as_bytes()));
    hash.truncate(HASH_CHARS);
    hash
}
