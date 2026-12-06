//! Branches and the linked worktree registry.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, run, run_optional, trim_newline};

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
    default_heads: HashMap<String, String>,
}

pub async fn branches(repo: &Repository, cancel: &CancellationToken) -> Result<Branches, Error> {
    let refs = for_each_ref(repo, cancel).await?;
    let worktrees = worktrees(repo, cancel).await?;
    let configured = configured_default(repo, cancel).await?;
    let current = repo.identity.checkout.as_deref();
    let elsewhere = worktrees
        .iter()
        .filter(|entry| current != Some(normalized(&entry.path).as_path()))
        .filter_map(|entry| entry.branch.clone())
        .collect::<HashSet<_>>();
    let Refs {
        mut branches,
        default_heads,
    } = refs;
    for branch in &mut branches {
        branch.checked_out_elsewhere = !branch.remote && elsewhere.contains(&branch.name);
    }
    let default = default_branch(&default_heads, configured, &branches);
    Ok(Branches {
        entries: branches,
        default,
    })
}

pub async fn worktrees(
    repo: &Repository,
    cancel: &CancellationToken,
) -> Result<Vec<Worktree>, Error> {
    let mut git = command(repo.open_path());
    git.args(["worktree", "list", "--porcelain", "-z"]);
    let output = run(git, cancel).await?;
    Ok(parse_worktrees(&output))
}

pub async fn add_worktree_from(
    repo: &Repository,
    path: &Path,
    branch: &str,
    base: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    validate_branch(repo, branch, cancel).await?;
    if !path.is_absolute() {
        return Err(Error::Invalid("absolute worktree path"));
    }
    if branch_exists(repo, branch, cancel).await? {
        return Err(Error::Invalid("branch already exists"));
    }
    let mut git = command(repo.open_path());
    git.args(["worktree", "add", "-b", branch, "--"])
        .arg(path)
        .arg(base);
    if let Err(error) = run(git, cancel).await {
        rollback(repo, path, branch).await;
        return Err(error);
    }
    Ok(())
}

pub async fn discard_branch(
    repo: &Repository,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let worktrees = worktrees(repo, cancel).await?;
    if worktrees
        .iter()
        .any(|worktree| worktree.branch.as_deref() == Some(branch))
    {
        return Err(Error::Invalid("branch checked out in a worktree"));
    }
    let mut git = command(repo.open_path());
    git.args(["branch", "-D", "--", branch]);
    run(git, cancel).await?;
    Ok(())
}

pub async fn remove_worktree_with(
    repo: &Repository,
    path: &Path,
    mode: WorktreeRemoval,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let path = tokio::fs::canonicalize(path).await?;
    let target = Repository::discover(&path, cancel).await?;
    let identity = target.identity();
    if !identity.linked
        || identity.common_dir != repo.identity.common_dir
        || identity.checkout.as_deref() != Some(path.as_path())
    {
        return Err(Error::Invalid("linked worktree"));
    }
    if mode == WorktreeRemoval::Clean {
        target.require_clean(cancel).await?;
    }
    let mut git = command(repo.open_path());
    git.args(["worktree", "remove"]);
    if mode == WorktreeRemoval::Discard {
        git.arg("--force");
    }
    git.arg("--").arg(&path);
    run(git, cancel).await?;
    Ok(())
}

async fn validate_branch(
    repo: &Repository,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let mut git = command(repo.open_path());
    git.args(["check-ref-format", "--branch", branch]);
    match run(git, cancel).await {
        Ok(_) => Ok(()),
        Err(Error::Git { .. }) => Err(Error::Invalid("branch name")),
        Err(error) => Err(error),
    }
}

async fn branch_exists(
    repo: &Repository,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let reference = format!("refs/heads/{branch}");
    let mut git = command(repo.open_path());
    git.args(["show-ref", "--verify", "--quiet", &reference]);
    Ok(run_optional(git, cancel).await?.is_some())
}

async fn rollback(repo: &Repository, path: &Path, branch: &str) {
    let cancel = CancellationToken::new();
    let mut remove = command(repo.open_path());
    remove
        .args(["worktree", "remove", "--force", "--"])
        .arg(path);
    if let Err(error) = run(remove, &cancel).await {
        tracing::warn!(path = %path.display(), %error, "rolling back a failed worktree add");
    }
    let mut delete = command(repo.open_path());
    delete.args(["branch", "-D", "--", branch]);
    if let Err(error) = run(delete, &cancel).await {
        tracing::warn!(%branch, %error, "rolling back a failed worktree branch");
    }
}

async fn for_each_ref(repo: &Repository, cancel: &CancellationToken) -> Result<Refs, Error> {
    let mut git = command(repo.open_path());
    git.args([
        "-c",
        "core.quotePath=false",
        "for-each-ref",
        "--format=%(refname)%00%(refname:short)%00%(upstream:short)%00%(symref)",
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
        let [name, short, upstream, symref] = fields.as_slice() else {
            return Err(Error::Invalid("git for-each-ref output"));
        };
        if !symref.is_empty() {
            record_default(&mut refs.default_heads, name, symref);
            continue;
        }
        let remote = name.starts_with(b"refs/remotes/");
        if !remote && !name.starts_with(b"refs/heads/") {
            continue;
        }
        let upstream = (!remote && !upstream.is_empty())
            .then(|| String::from_utf8_lossy(upstream).into_owned());
        refs.branches.push(Branch {
            name: String::from_utf8_lossy(short).into_owned(),
            remote,
            checked_out_elsewhere: false,
            upstream,
        });
    }
    refs.branches
        .sort_by(|a, b| (a.remote, &a.name).cmp(&(b.remote, &b.name)));
    Ok(refs)
}

fn record_default(defaults: &mut HashMap<String, String>, name: &[u8], symref: &[u8]) {
    let Some(remote) = name
        .strip_prefix(b"refs/remotes/")
        .and_then(|name| name.strip_suffix(b"/HEAD"))
    else {
        return;
    };
    let remote = String::from_utf8_lossy(remote).into_owned();
    let prefix = format!("refs/remotes/{remote}/");
    if let Some(branch) = symref.strip_prefix(prefix.as_bytes()) {
        defaults.insert(remote, String::from_utf8_lossy(branch).into_owned());
    }
}

fn default_branch(
    default_heads: &HashMap<String, String>,
    configured: Option<String>,
    branches: &[Branch],
) -> Option<String> {
    default_heads
        .iter()
        .min_by_key(|(remote, _)| (remote.as_str() != "origin", remote.as_str()))
        .map(|(_, branch)| branch.clone())
        .or_else(|| {
            configured.filter(|name| {
                branches
                    .iter()
                    .any(|branch| !branch.remote && &branch.name == name)
            })
        })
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
                path: crate::bytes_path(path),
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

fn normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
