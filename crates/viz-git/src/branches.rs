//! Branches and the linked worktree registry.

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use git2::{BranchType, ErrorCode};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, Repository, check,
    command::{run, run_read},
    path_bytes,
    status::require_clean,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub remote: bool,
    pub commit: String,
    pub committed_at: i64,
    pub checked_out_elsewhere: bool,
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branches {
    pub entries: Vec<Branch>,
    /// Cached remote default or the configured initial branch when present
    /// locally.
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub locked: bool,
    pub prunable: bool,
    pub bare: bool,
}

/// Whether local modifications prevent linked worktree deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeRemoval {
    Clean,
    Discard,
}

impl Repository {
    /// List local and remote-tracking branches with upstream and checkout
    /// information.
    ///
    /// # Errors
    /// Returns an error if references or worktree metadata cannot be read.
    pub async fn branches(&self, cancel: &CancellationToken) -> Result<Branches, Error> {
        let worktrees = self.worktrees(cancel).await?;
        let current_checkout = self.identity().checkout.clone();
        self.read(cancel, move |repo, cancel| {
            let elsewhere: HashSet<_> = worktrees
                .into_iter()
                .filter(|entry| {
                    let entry_path = entry
                        .path
                        .canonicalize()
                        .unwrap_or_else(|_| entry.path.clone());
                    current_checkout
                        .as_deref()
                        .is_none_or(|cwd| cwd != entry_path)
                })
                .filter_map(|entry| entry.branch)
                .collect();
            let mut entries = Vec::new();
            for item in repo.branches(None)? {
                check(cancel)?;
                let (branch, kind) = item?;
                if branch.get().symbolic_target_bytes().is_some() {
                    continue;
                }
                let name = branch
                    .name()?
                    .ok_or(Error::Invalid("branch name"))?
                    .to_owned();
                let commit = branch.get().peel_to_commit()?;
                let remote = kind == BranchType::Remote;
                let upstream = if remote {
                    None
                } else {
                    upstream(&branch)?
                        .map(|branch| branch.get().shorthand().map(str::to_owned))
                        .transpose()?
                };
                entries.push(Branch {
                    checked_out_elsewhere: !remote && elsewhere.contains(&name),
                    name,
                    remote,
                    upstream,
                    commit: commit.id().to_string(),
                    committed_at: commit.time().seconds(),
                });
            }
            entries.sort_by(|a, b| (a.remote, &a.name).cmp(&(b.remote, &b.name)));
            let mut remotes: Vec<_> = repo
                .remotes()?
                .iter()
                .filter_map(|name| name.ok().flatten())
                .map(str::to_owned)
                .collect();
            remotes.sort_by(|a, b| (a != "origin", a).cmp(&(b != "origin", b)));
            let default = remotes.iter().find_map(|remote| {
                let reference = repo
                    .find_reference(&format!("refs/remotes/{remote}/HEAD"))
                    .ok()?;
                reference
                    .symbolic_target()
                    .ok()??
                    .strip_prefix(&format!("refs/remotes/{remote}/"))
                    .map(str::to_owned)
            });
            let default = default.or_else(|| {
                let name = repo.config().ok()?.get_string("init.defaultBranch").ok()?;
                entries
                    .iter()
                    .any(|branch| !branch.remote && branch.name == name)
                    .then_some(name)
            });
            Ok(Branches { entries, default })
        })
        .await
    }

    /// List the main checkout and registered linked worktrees.
    ///
    /// # Errors
    /// Returns an error if Git cannot enumerate the registered worktrees.
    pub async fn worktrees(&self, cancel: &CancellationToken) -> Result<Vec<Worktree>, Error> {
        let cwd = self
            .identity()
            .checkout
            .as_deref()
            .unwrap_or(&self.identity().git_dir);
        let data = run_read(cwd, "worktree", ["list", "--porcelain", "-z"], cancel).await?;
        parse_worktrees(&data)
    }

    /// Create a linked worktree and a new branch without setting an upstream.
    ///
    /// # Errors
    /// Returns an error for an invalid path, branch or base, or Git failure.
    pub async fn add_worktree_from(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        validate_branch(branch)?;
        if !path.is_absolute() {
            return Err(Error::Invalid("absolute worktree path"));
        }
        let base = base.to_owned();
        let (cwd, oid) = self
            .read(cancel, move |repo, _| {
                let cwd = repo.workdir().ok_or(Error::Bare)?.to_owned();
                let oid = repo
                    .revparse_single(&base)?
                    .peel_to_commit()?
                    .id()
                    .to_string();
                Ok((cwd, oid))
            })
            .await?;
        run(
            &cwd,
            "worktree",
            [
                OsStr::new("add"),
                OsStr::new("--no-track"),
                OsStr::new("-b"),
                OsStr::new(branch),
                OsStr::new("--"),
                path.as_os_str(),
                OsStr::new(&oid),
            ],
            cancel,
        )
        .await?;
        Ok(())
    }

    /// Delete an unused branch, for rolling back an abandoned checkout
    /// creation.
    ///
    /// # Errors
    /// Returns an error if Git refuses the deletion.
    pub async fn discard_branch(
        &self,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        validate_branch(branch)?;
        let cwd = self.identity().checkout.as_deref().ok_or(Error::Bare)?;
        run(cwd, "branch", ["-D", "--", branch], cancel).await?;
        Ok(())
    }

    /// Remove a clean linked checkout belonging to this repository.
    ///
    /// # Errors
    /// Returns an error for dirty, locked or unrelated worktrees, or failed
    /// removal.
    pub async fn remove_worktree(
        &self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        self.remove_worktree_with(path, WorktreeRemoval::Clean, cancel)
            .await
    }

    /// Remove a linked worktree using the specified cleanliness policy.
    ///
    /// # Errors
    /// Returns an error if the worktree belongs to another repository or Git
    /// refuses removal.
    pub async fn remove_worktree_with(
        &self,
        path: &Path,
        mode: WorktreeRemoval,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let path = path.to_owned();
        let (main_cwd, canonical_target) = self
            .read(cancel, move |repo, cancel| {
                let canonical = path.canonicalize()?;
                let target = git2::Repository::open(&canonical)?;
                let target_workdir = target.workdir().map(Path::canonicalize).transpose()?;
                if !target.is_worktree()
                    || target.commondir().canonicalize()? != repo.commondir().canonicalize()?
                    || target_workdir.as_deref() != Some(canonical.as_path())
                {
                    return Err(Error::Invalid("linked worktree"));
                }
                if mode == WorktreeRemoval::Clean {
                    require_clean(&target, cancel)?;
                }
                check(cancel)?;
                let main = git2::Repository::open(repo.commondir())?;
                let main_cwd = main.workdir().unwrap_or_else(|| main.path()).to_owned();
                Ok((main_cwd, canonical))
            })
            .await?;
        let mut args = vec![OsStr::new("remove")];
        if mode == WorktreeRemoval::Discard {
            args.push(OsStr::new("--force"));
        }
        args.extend([OsStr::new("--"), canonical_target.as_os_str()]);
        run(&main_cwd, "worktree", args, cancel).await?;
        Ok(())
    }
}

pub fn upstream<'repo>(branch: &git2::Branch<'repo>) -> Result<Option<git2::Branch<'repo>>, Error> {
    match branch.upstream() {
        Ok(upstream) => Ok(Some(upstream)),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn validate_branch(name: &str) -> Result<(), Error> {
    if name.starts_with('-')
        || name == "HEAD"
        || !git2::Reference::is_valid_name(&format!("refs/heads/{name}"))
    {
        return Err(Error::Invalid("branch name"));
    }
    Ok(())
}

fn parse_worktrees(data: &[u8]) -> Result<Vec<Worktree>, Error> {
    let entries = data.split(|byte| *byte == 0).collect::<Vec<_>>();
    entries
        .split(|entry| entry.is_empty())
        .filter(|entry| !entry.is_empty())
        .map(parse_worktree)
        .collect()
}

fn parse_worktree(lines: &[&[u8]]) -> Result<Worktree, Error> {
    let path = lines
        .first()
        .and_then(|line| line.strip_prefix(b"worktree "))
        .ok_or(Error::Invalid("worktree output"))?;
    let value = |prefix: &[u8]| {
        lines
            .iter()
            .find_map(|line| line.strip_prefix(prefix))
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    let flag = |key: &[u8]| {
        lines.iter().any(|line| {
            *line == key
                || line
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with(b" "))
        })
    };
    Ok(Worktree {
        path: path_bytes(path).into(),
        branch: value(b"branch refs/heads/"),
        commit: value(b"HEAD ").filter(|id| id.bytes().any(|byte| byte != b'0')),
        locked: flag(b"locked"),
        prunable: flag(b"prunable"),
        bare: flag(b"bare"),
    })
}
