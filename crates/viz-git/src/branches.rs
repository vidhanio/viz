//! Branches and the linked worktree registry.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, bounded, bytes_path, command, output, run, trim_newline};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub remote: bool,
    pub checked_out_elsewhere: bool,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branches {
    pub entries: Vec<Branch>,
    /// Remote default, or the configured initial branch when present locally.
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    /// The main checkout (or the bare repository itself).
    pub main: bool,
    pub bare: bool,
}

/// Whether local modifications prevent linked worktree deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeRemoval {
    Clean,
    Discard,
}

#[derive(Debug, Default)]
struct Refs {
    branches: Vec<Branch>,
    default: Option<String>,
}

impl Repository {
    /// Local and remote-tracking branches with checkout information.
    ///
    /// # Errors
    /// Returns an error when references or worktrees cannot be listed.
    pub async fn branches(&self, cancel: &CancellationToken) -> Result<Branches, Error> {
        let refs = for_each_ref(self, cancel).await?;
        let worktrees = self.worktrees(cancel).await?;
        let configured = configured_default(self, cancel).await?;
        let current = self.identity.checkout.as_deref();
        let elsewhere = worktrees
            .iter()
            .filter(|entry| current != Some(entry.path.as_path()))
            .filter_map(|entry| entry.branch.clone())
            .collect::<HashSet<_>>();
        let Refs {
            mut branches,
            default,
        } = refs;
        for branch in &mut branches {
            branch.checked_out_elsewhere = !branch.remote && elsewhere.contains(&branch.name);
        }
        let default = default.or_else(|| {
            configured.filter(|name| {
                branches
                    .iter()
                    .any(|branch| !branch.remote && &branch.name == name)
            })
        });
        Ok(Branches {
            entries: branches,
            default,
        })
    }

    /// The main checkout first, then each linked worktree.
    ///
    /// # Errors
    /// Returns an error when Git cannot list worktrees.
    pub async fn worktrees(&self, cancel: &CancellationToken) -> Result<Vec<Worktree>, Error> {
        let mut git = command(self.open_path());
        git.args(["worktree", "list", "--porcelain", "-z"]);
        let output = run(git, cancel).await?;
        Ok(parse_worktrees(&output))
    }

    /// Create a branch at `base` and check it out at `path`, running Git's
    /// `post-checkout` hook.
    ///
    /// # Errors
    /// Returns an error when the branch or path is invalid or Git fails.
    pub async fn add_worktree_from(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        if !path.is_absolute() {
            return Err(Error::Invalid("absolute worktree path"));
        }
        if branch_exists(self, branch, cancel).await? {
            return Err(Error::Invalid("branch already exists"));
        }
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => return Err(Error::Invalid("worktree path already exists")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut git = command(self.open_path());
        git.args([
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--no-track",
            "-b",
            branch,
            "--",
        ])
        .arg(path)
        .arg(base);
        if let Err(error) = run(git, cancel).await {
            cleanup_add(self, path, branch).await;
            return Err(error);
        }
        if let Err(error) = run_post_checkout(path, cancel).await {
            cleanup_add(self, path, branch).await;
            return Err(error);
        }
        Ok(())
    }

    /// Delete a local branch that is not checked out in any worktree.
    ///
    /// # Errors
    /// Returns an error when the branch is checked out or deletion fails.
    pub async fn discard_branch(
        &self,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let mut git = command(self.open_path());
        git.args(["branch", "-D", "--", branch]);
        run(git, cancel).await?;
        Ok(())
    }

    /// Remove another worktree of this repository, refusing local changes
    /// unless `mode` discards them.
    ///
    /// # Errors
    /// Returns an error when `path` is not a linked worktree of this
    /// repository, has changes, or cannot be removed.
    pub async fn remove_worktree_with(
        &self,
        path: &Path,
        mode: WorktreeRemoval,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        if mode == WorktreeRemoval::Clean {
            Self::discover(path, cancel)
                .await?
                .require_clean(cancel)
                .await?;
        }
        let mut git = command(self.open_path());
        git.args(["worktree", "remove"]);
        if mode == WorktreeRemoval::Discard {
            git.arg("--force");
        }
        git.arg("--").arg(path);
        run(git, cancel).await?;
        Ok(())
    }
}

async fn branch_exists(
    repo: &Repository,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let mut git = command(repo.open_path());
    git.args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"));
    let output = output(&mut git, cancel).await?;
    Ok(output.status.success())
}

async fn cleanup_add(repo: &Repository, path: &Path, branch: &str) {
    let cancel = CancellationToken::new();
    let mut remove = command(repo.open_path());
    remove
        .args(["worktree", "remove", "--force", "--"])
        .arg(path);
    if let Err(error) = run(remove, &cancel).await {
        tracing::warn!(%error, "failed to remove worktree after add failure");
        if let Err(error) = tokio::fs::remove_dir_all(path).await {
            tracing::warn!(%error, "failed to remove worktree directory after add failure");
        }
    }
    let mut delete = command(repo.open_path());
    delete.args(["branch", "-D", "--", branch]);
    if let Err(error) = run(delete, &cancel).await {
        tracing::warn!(%error, "failed to delete branch after add failure");
    }
}

async fn run_post_checkout(path: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    if !has_post_checkout(path, cancel).await? {
        return Ok(());
    }
    let mut head = command(path);
    head.args(["rev-parse", "HEAD"]);
    let head = run(head, cancel).await?;
    let head = String::from_utf8_lossy(trim_newline(&head)).into_owned();
    let zeros = "0".repeat(head.len());
    let mut git = command(path);
    git.args(["hook", "run", "post-checkout", "--", &zeros, &head, "1"]);
    let output = bounded(&mut git, 0, cancel).await?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr
        .trim()
        .chars()
        .take(crate::MAX_ERROR_CHARS)
        .collect::<String>();
    let message = if stderr.is_empty() {
        output.status.to_string()
    } else {
        stderr
    };
    Err(Error::Hook(message))
}

async fn has_post_checkout(path: &Path, cancel: &CancellationToken) -> Result<bool, Error> {
    let mut git = command(path);
    git.args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "hooks/post-checkout",
    ]);
    let path = bytes_path(trim_newline(&run(git, cancel).await?));
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Ok(false);
        }
    }
    Ok(metadata.is_file())
}

async fn for_each_ref(repo: &Repository, cancel: &CancellationToken) -> Result<Refs, Error> {
    let mut git = command(repo.open_path());
    git.args([
        "-c",
        "core.quotePath=false",
        "for-each-ref",
        "--format=%(refname)%00%(upstream:short)%00%(symref)",
        "refs/heads",
        "refs/remotes",
    ]);
    let output = run(git, cancel).await?;
    parse_refs(&output)
}

fn parse_refs(output: &[u8]) -> Result<Refs, Error> {
    let mut refs = Refs::default();
    for line in output.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let fields = trim_newline(line)
            .split(|byte| *byte == 0)
            .collect::<Vec<_>>();
        let [name, upstream, symref] = fields.as_slice() else {
            return Err(Error::Invalid("git for-each-ref output"));
        };
        if !symref.is_empty() {
            record_default(&mut refs.default, name, symref);
            continue;
        }
        let (remote, name) = if let Some(name) = name.strip_prefix(b"refs/remotes/") {
            (true, name)
        } else if let Some(name) = name.strip_prefix(b"refs/heads/") {
            (false, name)
        } else {
            continue;
        };
        let upstream = (!remote && !upstream.is_empty())
            .then(|| String::from_utf8_lossy(upstream).into_owned());
        refs.branches.push(Branch {
            name: String::from_utf8_lossy(name).into_owned(),
            remote,
            checked_out_elsewhere: false,
            upstream,
        });
    }
    refs.branches
        .sort_by(|a, b| (a.remote, &a.name).cmp(&(b.remote, &b.name)));
    Ok(refs)
}

fn record_default(default: &mut Option<String>, name: &[u8], symref: &[u8]) {
    let Some(remote) = name
        .strip_prefix(b"refs/remotes/")
        .and_then(|name| name.strip_suffix(b"/HEAD"))
    else {
        return;
    };
    let prefix = format!("refs/remotes/{}/", String::from_utf8_lossy(remote));
    if let Some(branch) = symref.strip_prefix(prefix.as_bytes())
        && (remote == b"origin" || default.is_none())
    {
        *default = Some(String::from_utf8_lossy(branch).into_owned());
    }
}

async fn configured_default(
    repo: &Repository,
    cancel: &CancellationToken,
) -> Result<Option<String>, Error> {
    let mut git = command(repo.open_path());
    git.args(["config", "--get", "--default", "", "init.defaultBranch"]);
    let output = run(git, cancel).await?;
    let name = String::from_utf8_lossy(trim_newline(&output)).into_owned();
    Ok((!name.is_empty()).then_some(name))
}

fn parse_worktrees(output: &[u8]) -> Vec<Worktree> {
    let mut entries = Vec::new();
    let mut current: Option<Worktree> = None;
    for field in output.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(Worktree {
                path: bytes_path(path),
                branch: None,
                main: entries.is_empty(),
                bare: false,
            });
        } else if let Some(entry) = &mut current
            && field == b"bare"
        {
            entry.bare = true;
        } else if let Some(entry) = &mut current
            && let Some(branch) = field.strip_prefix(b"branch refs/heads/")
        {
            entry.branch = Some(String::from_utf8_lossy(branch).into_owned());
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}
