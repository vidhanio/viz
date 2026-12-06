//! Checkout identity and discovery through `git rev-parse`.

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::{Error, bytes_path, command, run, run_optional, trim_newline};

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

pub async fn discover(path: &Path, cancel: &CancellationToken) -> Result<Repository, Error> {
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
    Ok(Repository {
        identity: Identity {
            linked: git_dir != common_dir,
            checkout,
            git_dir,
            common_dir,
        },
    })
}

async fn canonical(path: &[u8]) -> Result<PathBuf, Error> {
    Ok(tokio::fs::canonicalize(bytes_path(path)).await?)
}

pub async fn branch(
    repo: &Repository,
    cancel: &CancellationToken,
) -> Result<Option<String>, Error> {
    let mut git = command(repo.open_path());
    git.args(["symbolic-ref", "--short", "-q", "HEAD"]);
    let Some(output) = run_optional(git, cancel).await? else {
        return Ok(None);
    };
    Ok(Some(
        String::from_utf8_lossy(trim_newline(&output)).into_owned(),
    ))
}

/// Fast synchronous `HEAD` branch inspection without opening the repository or
/// canonicalizing paths.
///
/// Walks upward from `path` to locate `.git` (a directory or worktree pointer
/// file) and reads `<git_dir>/HEAD` directly:
/// - `None` — `path` is not inside a Git checkout.
/// - `Some(Some(branch))` — `HEAD` points to `refs/heads/<branch>`.
/// - `Some(None)` — `HEAD` is detached or points outside `refs/heads/`.
#[must_use]
pub fn fast_head_branch(path: &Path) -> Option<Option<String>> {
    let Ok(raw) = std::fs::read_to_string(head_path(path)?) else {
        return None;
    };
    let head = raw.trim_end_matches(['\r', '\n']);
    Some(head.strip_prefix("ref: refs/heads/").map(str::to_owned))
}

/// Path to a checkout's `HEAD`, including linked Git worktrees.
#[must_use]
pub fn head_path(path: &Path) -> Option<PathBuf> {
    locate_git_dir(path).map(|dir| dir.join("HEAD"))
}

fn locate_git_dir(start: &Path) -> Option<PathBuf> {
    let start = std::path::absolute(start).ok()?;
    let mut current = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start
    };
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(current.join(".git")) {
            if meta.is_dir() {
                return Some(current.join(".git"));
            }
            if meta.is_file() {
                let text = std::fs::read_to_string(current.join(".git")).ok()?;
                let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
                let target = Path::new(target);
                return Some(if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    current.join(target)
                });
            }
        }
        current = current.parent()?.to_path_buf();
    }
}
