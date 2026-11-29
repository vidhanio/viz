//! Checkout identity and repository discovery.

use std::path::{Path, PathBuf};

use git2::{ErrorCode, RepositoryOpenFlags};
use tokio_util::sync::CancellationToken;

use crate::{Error, blocking, check, command::run};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub checkout: Option<PathBuf>,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub main_checkout: Option<PathBuf>,
    pub linked: bool,
}

/// A discovered repository. Callers coordinate concurrent checkout mutations.
#[derive(Debug, Clone)]
pub struct Repository {
    identity: Identity,
}

impl Repository {
    /// Resolve the repository from a directory inside a checkout or a bare
    /// repository. Stop at filesystem boundaries, as Git does by default.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be discovered or opened.
    pub async fn discover(path: &Path, cancel: &CancellationToken) -> Result<Self, Error> {
        let path = path.to_owned();
        blocking(cancel, move |_| {
            let repo = git2::Repository::open_ext(
                path,
                RepositoryOpenFlags::empty(),
                std::iter::empty::<&Path>(),
            )
            .map_err(|error| match error.code() {
                ErrorCode::NotFound => Error::NotRepository,
                _ => Error::Git(error),
            })?;
            Self::from_git(&repo)
        })
        .await
    }

    /// Initialize a repository using Git's configured initial branch.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or Git
    /// initialization fails.
    pub async fn init(path: &Path, cancel: &CancellationToken) -> Result<Self, Error> {
        check(cancel)?;
        tokio::fs::create_dir_all(path).await?;
        run(path, "init", std::iter::empty::<&str>(), cancel).await?;
        let path = path.to_owned();
        blocking(cancel, move |_| {
            Self::from_git(&git2::Repository::open(path)?)
        })
        .await
    }

    fn from_git(repo: &git2::Repository) -> Result<Self, Error> {
        let checkout = repo.workdir().map(Path::canonicalize).transpose()?;
        let git_dir = repo.path().canonicalize()?;
        let common_dir = repo.commondir().canonicalize()?;
        let linked = repo.is_worktree();
        let main_checkout = if linked {
            git2::Repository::open(&common_dir)?
                .workdir()
                .map(Path::canonicalize)
                .transpose()?
        } else {
            checkout.clone()
        };
        Ok(Self {
            identity: Identity {
                checkout,
                git_dir,
                common_dir,
                main_checkout,
                linked,
            },
        })
    }

    #[must_use]
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    pub(super) async fn read<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        job: impl FnOnce(&git2::Repository, &CancellationToken) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let path = self.identity.git_dir.clone();
        blocking(cancel, move |cancel| {
            job(&git2::Repository::open(path)?, cancel)
        })
        .await
    }
}

pub fn head_unborn(repo: &git2::Repository) -> Result<bool, Error> {
    match repo.head() {
        Ok(_) => Ok(false),
        Err(error) if error.code() == ErrorCode::UnbornBranch => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Fast synchronous `HEAD` branch inspection without opening libgit2 or
/// canonicalizing paths.
///
/// Walks upward from `path` to locate `.git` (directory or worktree pointer
/// file), stopping at filesystem boundaries, and reads `<git_dir>/HEAD`
/// directly:
/// - `None` — `path` is not inside a Git checkout.
/// - `Some(Some(branch))` — `HEAD` points to `refs/heads/<branch>`.
/// - `Some(None)` — `HEAD` is detached or points outside `refs/heads/`.
#[must_use]
pub fn fast_head_branch(path: &Path) -> Option<Option<String>> {
    let git_dir = locate_git_dir(path)?;
    let head_path = git_dir.join("HEAD");
    let raw = std::fs::read_to_string(head_path).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    Some(trimmed.strip_prefix("ref: refs/heads/").map(str::to_owned))
}

fn locate_git_dir(start: &Path) -> Option<PathBuf> {
    let owned = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(start)
    };
    let mut current = if std::fs::metadata(&owned).ok()?.is_file() {
        owned.parent()?
    } else {
        owned.as_path()
    };
    let start_dev = device_id(current)?;
    loop {
        let dot_git = current.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                return Some(dot_git);
            }
            if meta.is_file() {
                let text = std::fs::read_to_string(&dot_git).ok()?;
                let first = text.lines().next()?.trim();
                let target = first.strip_prefix("gitdir:")?.trim();
                let target_path = Path::new(target);
                return Some(if target_path.is_absolute() {
                    target_path.to_path_buf()
                } else {
                    current.join(target_path)
                });
            }
        }
        let parent = current.parent()?;
        if device_id(parent)? != start_dev {
            return None;
        }
        current = parent;
    }
}

#[cfg(unix)]
fn device_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;

    Some(std::fs::metadata(path).ok()?.dev())
}

#[cfg(not(unix))]
fn device_id(_path: &Path) -> Option<u64> {
    Some(0)
}
