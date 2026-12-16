//! Repository discovery and checkout identity.

#![expect(
    clippy::multiple_inherent_impl,
    reason = "`Repository` methods live in the repository, branches, changes, files, and history modules"
)]

use std::path::{Path, PathBuf};

use crate::{Error, bytes_path, command, run, trim_newline};

/// A Git repository, opened at a checkout or bare repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    checkout: Option<PathBuf>,
    git_dir: PathBuf,
    common_dir: PathBuf,
    branch: Option<String>,
}

impl Repository {
    /// Opens the Git repository containing `path`.
    ///
    /// Resolves the checkout root, Git directories, and current branch.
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
        let branch = read_branch(checkout.as_deref().unwrap_or(&git_dir)).await?;
        Ok(Self {
            checkout,
            git_dir,
            common_dir,
            branch,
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
        let [common_dir, bare, ..] = lines.as_slice() else {
            return Err(Error::Invalid("git rev-parse output"));
        };
        if *bare == b"true" {
            return Ok(None);
        }
        let common_dir = canonical(common_dir).await?;
        let root = common_dir
            .parent()
            .ok_or(Error::Invalid("git common directory parent"))?;
        Ok(Some(root.to_path_buf()))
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

    /// The branch checked out when the repository was opened, if attached.
    #[must_use]
    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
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

async fn read_branch(dir: &Path) -> Result<Option<String>, Error> {
    let mut git = command(dir);
    git.args(["branch", "--show-current"]);
    let output = run(git).await?;
    let name = String::from_utf8_lossy(trim_newline(&output)).into_owned();
    Ok((!name.is_empty()).then_some(name))
}
