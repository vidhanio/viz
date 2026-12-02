//! Branches and the linked worktree registry.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use gix::{
    bstr::ByteSlice,
    refs::{
        Category, FullName,
        transaction::{Change, PreviousValue, RefEdit, RefLog},
    },
    remote::Direction,
    worktree::{add::Head, remove::Force},
};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, hooks::Hook, status::require_clean};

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
        let current_checkout = self.identity().checkout.clone();
        self.read(cancel, move |repo, cancel| {
            let elsewhere: HashSet<_> = worktrees(repo)?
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
            let references = repo.references()?;
            let mut entries = Vec::new();
            for reference in references
                .local_branches()?
                .chain(references.remote_branches()?)
            {
                cancel.check()?;
                let mut reference = reference.map_err(gix::Error::from_error)?;
                if reference.target().try_name().is_some() {
                    continue;
                }
                let remote = reference.name().category() == Some(Category::RemoteBranch);
                let name = reference.name().shorten().to_str_lossy().into_owned();
                let upstream = if remote {
                    None
                } else {
                    upstream(repo, reference.name())?
                };
                let commit = reference.peel_to_commit()?;
                entries.push(Branch {
                    checked_out_elsewhere: !remote && elsewhere.contains(&name),
                    name,
                    remote,
                    upstream,
                    commit: commit.id.to_string(),
                    committed_at: commit.time()?.seconds,
                });
            }
            entries.sort_by(|a, b| (a.remote, &a.name).cmp(&(b.remote, &b.name)));
            let mut remotes: Vec<_> = repo
                .remote_names()
                .into_iter()
                .map(|name| name.to_str_lossy().into_owned())
                .collect();
            remotes.sort_by(|a, b| (a != "origin", a).cmp(&(b != "origin", b)));
            let default = remotes.iter().find_map(|remote| {
                let reference = repo
                    .try_find_reference(format!("refs/remotes/{remote}/HEAD").as_str())
                    .ok()??;
                let target = reference.target().try_name()?.as_bstr().to_owned();
                target
                    .strip_prefix(format!("refs/remotes/{remote}/").as_bytes())
                    .map(|branch| branch.to_str_lossy().into_owned())
            });
            let default = default.or_else(|| {
                let name = repo
                    .config_snapshot()
                    .string("init.defaultBranch")?
                    .to_str_lossy()
                    .into_owned();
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
    /// Returns an error if the registered worktrees cannot be read.
    pub async fn worktrees(&self, cancel: &CancellationToken) -> Result<Vec<Worktree>, Error> {
        self.read(cancel, |repo, _| worktrees(repo)).await
    }

    /// Create a linked worktree and a new branch without setting an upstream,
    /// then run the `post-checkout` hook as Git does. If the worktree can't be
    /// added or the hook fails, the branch and any worktree are removed again.
    ///
    /// # Errors
    /// Returns an error for an invalid path, branch or base, a branch or path
    /// already in use, or a failing hook.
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
        let (target, base) = (path.to_owned(), base.to_owned());
        let name = branch_ref(branch)?;
        let hook = self
            .read(cancel, move |repo, cancel| {
                let path = target;
                let commit = repo
                    .rev_parse_single(base.as_str())?
                    .object()?
                    .peel_to_commit()?
                    .id;
                create_branch(
                    repo,
                    name.clone(),
                    commit,
                    format!("branch: Created from {base}"),
                )?;
                match repo.add_worktree(
                    &path,
                    Head::Attached(name.clone()),
                    gix::progress::Discard,
                    cancel.flag(),
                ) {
                    Ok((worktree, _)) => Hook::post_checkout(&worktree, commit),
                    Err(error) => {
                        let _ = delete_branch(repo, name);
                        Err(error.into())
                    }
                }
            })
            .await?;
        if let Some(hook) = hook
            && let Err(error) = hook.run(cancel).await
        {
            let rollback = CancellationToken::new();
            if self
                .remove_worktree_with(path, WorktreeRemoval::Discard, &rollback)
                .await
                .is_ok()
            {
                let _ = self.discard_branch(branch, &rollback).await;
            }
            return Err(error);
        }
        Ok(())
    }

    /// Delete an unused branch, for rolling back an abandoned checkout
    /// creation. A branch checked out in any worktree is kept.
    ///
    /// # Errors
    /// Returns an error if the branch is missing or checked out.
    pub async fn discard_branch(
        &self,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        validate_branch(branch)?;
        let name = branch_ref(branch)?;
        let branch = branch.to_owned();
        self.read(cancel, move |repo, _| {
            if worktrees(repo)?
                .iter()
                .any(|worktree| worktree.branch.as_deref() == Some(branch.as_str()))
            {
                return Err(Error::Invalid("branch checked out in a worktree"));
            }
            delete_branch(repo, name)
        })
        .await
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

    /// Remove a linked worktree using the specified cleanliness policy. A
    /// locked worktree is always kept.
    ///
    /// # Errors
    /// Returns an error if the worktree belongs to another repository, or is
    /// locked, or dirty under [`WorktreeRemoval::Clean`].
    pub async fn remove_worktree_with(
        &self,
        path: impl AsRef<Path>,
        mode: WorktreeRemoval,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let path = path.as_ref().to_owned();
        self.read(cancel, move |repo, cancel| {
            let canonical = path.canonicalize()?;
            let target = gix::open(&canonical)?;
            let target_workdir = target.workdir().map(Path::canonicalize).transpose()?;
            if target.kind() != gix::repository::Kind::LinkedWorkTree
                || target.common_dir().canonicalize()? != repo.common_dir().canonicalize()?
                || target_workdir.as_deref() != Some(canonical.as_path())
            {
                return Err(Error::Invalid("linked worktree"));
            }
            let force = match mode {
                WorktreeRemoval::Clean => {
                    require_clean(&target, cancel)?;
                    Force::Never
                }
                WorktreeRemoval::Discard => Force::DiscardChanges,
            };
            cancel.check()?;
            drop(target);
            repo.prepare_remove_worktree(&canonical)?
                .remove(force, gix::progress::Discard)?;
            Ok(())
        })
        .await
    }
}

/// The main checkout (or bare repository) first, then each linked worktree.
fn worktrees(repo: &gix::Repository) -> Result<Vec<Worktree>, Error> {
    let main = repo.main_repo()?;
    let (branch, commit) = head(&main)?;
    let mut out = vec![Worktree {
        path: main.workdir().unwrap_or_else(|| main.git_dir()).to_owned(),
        branch,
        commit,
        locked: false,
        prunable: false,
        bare: main.is_bare(),
    }];
    for proxy in main.worktrees()? {
        let path = proxy.base()?;
        let (locked, prunable) = (proxy.is_locked(), proxy.is_prunable());
        let (branch, commit) = head(&proxy.into_repo_with_possibly_inaccessible_worktree()?)?;
        out.push(Worktree {
            path,
            branch,
            commit,
            locked,
            prunable,
            bare: false,
        });
    }
    Ok(out)
}

/// The branch `HEAD` is on, if any, and the commit it points to, if any.
fn head(repo: &gix::Repository) -> Result<(Option<String>, Option<String>), Error> {
    let head = repo.head()?;
    let branch = head.referent_name().and_then(|name| {
        name.as_bstr()
            .strip_prefix(b"refs/heads/")
            .map(|branch| branch.to_str_lossy().into_owned())
    });
    Ok((branch, head.id().map(|id| id.to_string())))
}

/// The remote-tracking branch `branch` pulls from, if configured and present.
fn upstream(
    repo: &gix::Repository,
    branch: &gix::refs::FullNameRef,
) -> Result<Option<String>, Error> {
    let Some(name) = repo
        .branch_remote_tracking_ref_name(branch, Direction::Fetch)
        .transpose()?
    else {
        return Ok(None);
    };
    Ok(repo
        .try_find_reference(name.as_ref())?
        .map(|_| name.shorten().to_str_lossy().into_owned()))
}

fn branch_ref(branch: &str) -> Result<FullName, Error> {
    format!("refs/heads/{branch}")
        .try_into()
        .map_err(|_| Error::Invalid("branch name"))
}

fn create_branch(
    repo: &gix::Repository,
    name: FullName,
    commit: gix::ObjectId,
    message: String,
) -> Result<(), Error> {
    if repo.try_find_reference(name.as_ref())?.is_some() {
        return Err(Error::Invalid("branch already exists"));
    }
    let edits = repo.edit_reference(RefEdit::update(
        name,
        commit,
        PreviousValue::MustNotExist,
        message,
    ))?;
    // `gix-ref` treats `MustNotExist` as a no-op when the reference already
    // points to `commit`, overwriting `expected` with its prior value.
    let created = edits.first().is_some_and(|edit| {
        matches!(
            edit.change,
            Change::Update {
                expected: PreviousValue::MustNotExist,
                ..
            }
        )
    });
    if !created {
        return Err(Error::Invalid("branch already exists"));
    }
    Ok(())
}

fn delete_branch(repo: &gix::Repository, name: FullName) -> Result<(), Error> {
    repo.edit_reference(RefEdit {
        change: Change::Delete {
            expected: PreviousValue::MustExist,
            log: RefLog::AndReference,
        },
        name,
        deref: false,
    })?;
    Ok(())
}

fn validate_branch(name: &str) -> Result<(), Error> {
    if name.starts_with('-')
        || name == "HEAD"
        || gix::validate::reference::name(format!("refs/heads/{name}").as_str().into()).is_err()
    {
        return Err(Error::Invalid("branch name"));
    }
    Ok(())
}
