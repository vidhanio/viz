//! Repository discovery and checkout identity.

use std::path::{Path, PathBuf};

use crate::{Error, bytes_path, command, run, trim_newline};

/// A Git repository, opened at a checkout or bare repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    checkout: Option<PathBuf>,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl Repository {
    /// Opens the Git repository containing `path`.
    ///
    /// Resolves the checkout root and Git directories.
    ///
    /// # Errors
    /// Returns [`Error::NotRepository`] outside a repository and an error when
    /// Git cannot inspect the repository.
    pub async fn open(path: &Path) -> Result<Self, Error> {
        let mut git = command(path);
        git.args([
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
            "--is-bare-repository",
        ]);
        let output = match run(git).await {
            Ok(output) => output,
            Err(Error::Git { stderr, .. }) if stderr.contains("not a git repository") => {
                return Err(Error::NotRepository);
            }
            Err(error) => return Err(error),
        };
        let lines = output.split(|byte| *byte == b'\n').collect::<Vec<_>>();
        let [git_dir, common_dir, bare, ..] = lines.as_slice() else {
            return Err(Error::Invalid("git rev-parse output"));
        };
        let git_dir = canonical(git_dir).await?;
        let common_dir = canonical(common_dir).await?;
        let checkout = if *bare == b"true" {
            None
        } else {
            let mut git = command(path);
            git.args(["rev-parse", "--show-toplevel"]);
            let top = run(git).await?;
            Some(canonical(trim_newline(&top)).await?)
        };
        Ok(Self {
            checkout,
            git_dir,
            common_dir,
        })
    }

    /// Resolves the main checkout root of the Git repository containing `path`.
    ///
    /// Linked worktrees resolve to the repository's main checkout, including
    /// managed worktrees under `$STATE/worktrees/`. Returns `Ok(None)` outside
    /// a Git repository and for bare repositories, which have no worktree.
    ///
    /// # Errors
    /// Returns an error when Git cannot inspect the repository.
    pub async fn main_root(path: &Path) -> Result<Option<PathBuf>, Error> {
        let mut git = command(path);
        git.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
            "--is-bare-repository",
        ]);
        let output = match run(git).await {
            Ok(output) => output,
            Err(Error::Git { stderr, .. }) if stderr.contains("not a git repository") => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let lines = output.split(|byte| *byte == b'\n').collect::<Vec<_>>();
        let [git_dir, common_dir, bare, ..] = lines.as_slice() else {
            return Err(Error::Invalid("git rev-parse output"));
        };
        if *bare == b"true" {
            return Ok(None);
        }
        let git_dir = canonical(git_dir).await?;
        let common_dir = canonical(common_dir).await?;
        if git_dir == common_dir {
            let mut git = command(path);
            git.args(["rev-parse", "--path-format=absolute", "--show-toplevel"]);
            let top = run(git).await?;
            return Ok(Some(canonical(trim_newline(&top)).await?));
        }
        if common_dir.file_name().is_some_and(|name| name == ".git") {
            let root = common_dir
                .parent()
                .ok_or(Error::Invalid("git common directory parent"))?;
            return Ok(Some(root.to_path_buf()));
        }
        if let Some(worktree) = core_worktree(&common_dir).await? {
            return Ok(Some(worktree));
        }
        first_worktree(path).await
    }

    /// The repository or worktree root; the Git directory for a bare repo.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.open_path()
    }

    /// The checkout root, or `None` for a bare repository.
    #[must_use]
    pub fn checkout(&self) -> Option<&Path> {
        self.checkout.as_deref()
    }

    /// The Git directory of this checkout.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The shared Git directory of the repository.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Whether this checkout is a linked worktree.
    #[must_use]
    pub fn linked(&self) -> bool {
        self.git_dir != self.common_dir
    }

    pub(crate) fn open_path(&self) -> &Path {
        self.checkout.as_deref().unwrap_or(&self.git_dir)
    }

    pub(crate) fn checkout_path(&self) -> Result<&Path, Error> {
        self.checkout.as_deref().ok_or(Error::Bare)
    }
}

async fn canonical(path: &[u8]) -> Result<PathBuf, Error> {
    Ok(tokio::fs::canonicalize(bytes_path(path)).await?)
}

async fn core_worktree(common_dir: &Path) -> Result<Option<PathBuf>, Error> {
    let mut git = command(common_dir);
    git.args(["config", "--get", "core.worktree"]);
    let output = crate::output(&mut git).await?;
    if !output.status.success() {
        return Ok(None);
    }
    let raw = trim_newline(&output.stdout);
    if raw.is_empty() {
        return Ok(None);
    }
    let configured = bytes_path(raw);
    let path = if configured.is_absolute() {
        configured
    } else {
        common_dir.join(configured)
    };
    Ok(Some(tokio::fs::canonicalize(path).await?))
}

async fn first_worktree(path: &Path) -> Result<Option<PathBuf>, Error> {
    let mut git = command(path);
    git.args(["worktree", "list", "--porcelain", "-z"]);
    let output = run(git).await?;
    let first = output
        .split(|byte| *byte == 0)
        .find_map(|field| field.strip_prefix(b"worktree "))
        .ok_or(Error::Invalid("git worktree list output"))?;
    Ok(Some(canonical(first).await?))
}
