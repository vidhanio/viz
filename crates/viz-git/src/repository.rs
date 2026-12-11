//! Checkout identity and discovery through `git rev-parse`.

#![expect(
    clippy::multiple_inherent_impl,
    reason = "`Repository` and `Identity` impls split across `branches`, `changes`, `history`, and `watch`"
)]

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::{Error, bytes_path, command, run, trim_newline};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub checkout: Option<PathBuf>,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub linked: bool,
}

#[derive(Debug, Clone)]
pub struct Repository {
    pub(crate) identity: Identity,
}

impl Repository {
    /// Resolve the repository containing `path` through `git rev-parse`.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be discovered.
    pub async fn discover(path: &Path, cancel: &CancellationToken) -> Result<Self, Error> {
        let mut git = command(path);
        git.args([
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
            "--is-bare-repository",
        ]);
        let output = match run(git, cancel).await {
            Err(Error::Git { stderr, .. }) if stderr.contains("not a git repository") => {
                return Err(Error::NotRepository);
            }
            result => result?,
        };
        let lines = output.split(|byte| *byte == b'\n').collect::<Vec<_>>();
        let [git_dir, common_dir, bare, ..] = lines.as_slice() else {
            return Err(Error::Invalid("git rev-parse output"));
        };
        let git_dir = canonical(git_dir).await?;
        let common_dir = canonical(common_dir).await?;
        let bare = *bare == b"true";
        let checkout = if bare {
            None
        } else {
            let mut git = command(path);
            git.args(["rev-parse", "--show-toplevel"]);
            let top = run(git, cancel).await?;
            Some(canonical(trim_newline(&top)).await?)
        };
        Ok(Self {
            identity: Identity {
                linked: git_dir != common_dir,
                checkout,
                git_dir,
                common_dir,
            },
        })
    }

    #[must_use]
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The current branch, if `HEAD` is attached.
    ///
    /// # Errors
    /// Returns an error if `HEAD` cannot be read.
    pub async fn branch(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        let mut git = command(self.open_path());
        git.args(["branch", "--show-current"]);
        let output = run(git, cancel).await?;
        let name = String::from_utf8_lossy(trim_newline(&output)).into_owned();
        Ok((!name.is_empty()).then_some(name))
    }

    /// Fails on staged, unstaged, or untracked changes, unresolved conflicts,
    /// or an in-progress merge, rebase, cherry-pick, revert, or bisect.
    ///
    /// # Errors
    /// Returns an error when the checkout is not clean.
    pub async fn require_clean(&self, cancel: &CancellationToken) -> Result<(), Error> {
        for operation in OPERATIONS {
            if tokio::fs::try_exists(self.identity.git_dir.join(operation)).await? {
                return Err(Error::Conflicted);
            }
        }
        let mut git = command(self.open_path());
        git.args([
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            "--no-renames",
        ]);
        let output = run(git, cancel).await?;
        let mut conflicted = false;
        let mut dirty = false;
        for entry in output.split(|byte| *byte == 0) {
            if entry.is_empty() {
                continue;
            }
            if entry.starts_with(b"u ") {
                conflicted = true;
            } else {
                dirty = true;
            }
        }
        if conflicted {
            Err(Error::Conflicted)
        } else if dirty {
            Err(Error::Dirty)
        } else {
            Ok(())
        }
    }

    pub(crate) fn open_path(&self) -> &Path {
        self.identity
            .checkout
            .as_deref()
            .unwrap_or(&self.identity.git_dir)
    }

    pub(crate) fn checkout_path(&self) -> Result<&Path, Error> {
        self.identity.checkout.as_deref().ok_or(Error::Bare)
    }
}

const OPERATIONS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
    "sequencer",
];

async fn canonical(path: &[u8]) -> Result<PathBuf, Error> {
    Ok(tokio::fs::canonicalize(bytes_path(path)).await?)
}

/// Fast synchronous `HEAD` branch inspection without opening the repository or
/// canonicalizing paths.
///
/// Walks upward from `path` to locate `.git` (a directory or worktree pointer
/// file) and reads `<git_dir>/HEAD` directly:
/// - `None` — `path` is not inside a Git checkout.
/// - `Some(Some(branch))` — `HEAD` points to `refs/heads/<branch>`.
/// - `Some(None)` — `HEAD` is detached or points outside `refs/heads/`.
///
/// # Errors
/// Returns the filesystem error when checkout metadata cannot be read.
pub fn fast_head_branch(path: &Path) -> std::io::Result<Option<Option<String>>> {
    let Some(path) = head_path(path)? else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(path)?;
    let head = raw.trim_end_matches(['\r', '\n']);
    Ok(Some(
        head.strip_prefix("ref: refs/heads/").map(str::to_owned),
    ))
}

/// Path to a checkout's HEAD, including linked Git worktrees.
///
/// # Errors
/// Returns the filesystem error for inaccessible paths or invalid gitdir
/// pointers.
pub fn head_path(path: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::io::{Error, ErrorKind};
    let start = std::path::absolute(path)?;
    let metadata = std::fs::metadata(&start)?;
    for dir in start.ancestors().skip(usize::from(metadata.is_file())) {
        let git = dir.join(".git");
        let metadata = match std::fs::metadata(&git) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_dir() {
            return Ok(Some(git.join("HEAD")));
        }
        let pointer = std::fs::read_to_string(git)?;
        let target = pointer
            .trim_end()
            .strip_prefix("gitdir: ")
            .filter(|path| !path.is_empty())
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid gitdir pointer"))?;
        return Ok(Some(dir.join(target).join("HEAD")));
    }
    Ok(None)
}
