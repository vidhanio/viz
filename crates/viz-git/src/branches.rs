//! Branches and the linked worktree registry.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, run, trim_newline};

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

pub async fn branches(repo: &Repository, cancel: &CancellationToken) -> Result<Branches, Error> {
    let refs = for_each_ref(repo, cancel).await?;
    let worktrees = worktrees(repo, cancel).await?;
    let configured = configured_default(repo, cancel).await?;
    let current = repo.identity.checkout.as_deref();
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
    if !path.is_absolute() {
        return Err(Error::Invalid("absolute worktree path"));
    }
    let mut git = command(repo.open_path());
    git.args(["worktree", "add", "-b", branch, "--"])
        .arg(path)
        .arg(base);
    run(git, cancel).await?;
    Ok(())
}

pub async fn discard_branch(
    repo: &Repository,
    branch: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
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
    if mode == WorktreeRemoval::Clean {
        Repository::discover(path, cancel)
            .await?
            .require_clean(cancel)
            .await?;
    }
    let mut git = command(repo.open_path());
    git.args(["worktree", "remove"]);
    if mode == WorktreeRemoval::Discard {
        git.arg("--force");
    }
    git.arg("--").arg(path);
    run(git, cancel).await?;
    Ok(())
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
            record_default(&mut refs.default, name, symref);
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
