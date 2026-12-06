//! Checkout identity and repository discovery.

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::{Cancel, Error, blocking};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub checkout: Option<PathBuf>,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub main_checkout: Option<PathBuf>,
    pub linked: bool,
}

/// A discovered repository. Callers coordinate concurrent checkout mutations.
///
/// Each operation opens the repository afresh, so configuration, references,
/// and the index are read as they are now.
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
            let repo = gix::discover(path).map_err(|error| {
                if error.is_not_found() {
                    Error::NotRepository
                } else {
                    Error::Git(error)
                }
            })?;
            Self::from_git(&repo)
        })
        .await
    }

    fn from_git(repo: &gix::Repository) -> Result<Self, Error> {
        let checkout = repo.workdir().map(Path::canonicalize).transpose()?;
        let git_dir = repo.git_dir().canonicalize()?;
        let common_dir = repo.common_dir().canonicalize()?;
        let linked = repo.kind() == gix::repository::Kind::LinkedWorkTree;
        let main_checkout = if linked {
            repo.main_repo()?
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

    /// Runs `job` on the blocking pool against the repository as it is now.
    pub(super) async fn read<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        job: impl FnOnce(&gix::Repository, &Cancel) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let path = self.open_path().to_owned();
        blocking(cancel, move |cancel| job(&gix::open(path)?, cancel)).await
    }

    /// The checkout when there is one, so a linked worktree opens with its
    /// own index and `HEAD`; else the bare repository.
    fn open_path(&self) -> &Path {
        self.identity
            .checkout
            .as_deref()
            .unwrap_or(&self.identity.git_dir)
    }
}

/// Fast synchronous `HEAD` branch inspection without opening the repository or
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
    let head_path = head_path(path)?;
    let raw = std::fs::read_to_string(head_path).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    Some(trimmed.strip_prefix("ref: refs/heads/").map(str::to_owned))
}

/// Path to a checkout's HEAD, including linked Git worktrees.
#[must_use]
pub fn head_path(path: &Path) -> Option<PathBuf> {
    locate_git_dir(path).map(|dir| dir.join("HEAD"))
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
