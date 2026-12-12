//! Branches and the linked worktree registry.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, bytes_path, command, failure, read_bounded, run, trim_newline};

const HOOK_TIMEOUT: Duration = Duration::from_secs(120);
const HOOK_DIAGNOSTIC_LIMIT: usize = crate::MAX_ERROR_CHARS * 4;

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
        let refs = self.for_each_ref(cancel).await?;
        let worktrees = self.worktrees(cancel).await?;
        let configured = self.configured_default(cancel).await?;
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
        Ok(Worktree::parse_all(&output))
    }

    /// Create a branch at `base` and check it out at `path`, running Git's
    /// `post-checkout` hook.
    ///
    /// The branch is created with an atomic must-not-exist update before the
    /// worktree is added, so a concurrent caller cannot be mistaken for this
    /// call's branch. Rollback only removes the reference this call created.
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
        let base_oid = self.resolve_base(base, cancel).await?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let claimed = self.claim_branch(path, branch, &base_oid).await?;
        if cancel.is_cancelled() {
            if claimed {
                self.rollback_claim(branch, &base_oid).await;
            }
            return Err(Error::Cancelled);
        }
        if !claimed {
            return Err(Error::Invalid("branch already exists"));
        }
        if let Err(error) = reserve_path(path).await {
            self.rollback_claim(branch, &base_oid).await;
            return Err(error);
        }
        let result = async {
            self.add_worktree(path, branch, cancel).await?;
            run_post_checkout(path, cancel).await
        }
        .await;
        if let Err(error) = result {
            self.rollback_add(path, branch, &base_oid).await;
            return Err(error);
        }
        Ok(())
    }

    /// A claim is written atomically with branch creation. A subsequent
    /// commit or reset supersedes it, so rollback must leave that ref alone.
    ///
    /// # Errors
    /// Returns an error if Git cannot read the local branch's reflog.
    pub async fn owns_claim(
        &self,
        path: &Path,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        let mut git = command(self.open_path());
        git.args([
            "reflog",
            "show",
            "-1",
            "--format=%gs",
            &branch_ref(branch),
            "--",
        ]);
        let message = run(git, cancel).await?;
        Ok(trim_newline(&message) == claim_message(path).as_bytes())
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
        // An interrupted removal can leave only the Git registration.
        // Git still checks for local changes without --force.
        if mode == WorktreeRemoval::Clean && tokio::fs::try_exists(path).await? {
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

    async fn resolve_base(&self, base: &str, cancel: &CancellationToken) -> Result<String, Error> {
        let mut git = command(self.open_path());
        git.args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{base}^{{commit}}"));
        let output = run(git, cancel).await?;
        let oid = String::from_utf8_lossy(trim_newline(&output)).into_owned();
        if oid.is_empty() {
            return Err(Error::Invalid("base commit"));
        }
        Ok(oid)
    }

    // Claiming runs without cancellation so a completed update can be rolled
    // back by reference value instead of being left behind as unconfirmed work.
    async fn claim_branch(&self, path: &Path, branch: &str, base_oid: &str) -> Result<bool, Error> {
        let mut git = command(self.open_path());
        git.args([
            "update-ref",
            "--no-deref",
            "--create-reflog",
            "-m",
            &claim_message(path),
            &branch_ref(branch),
            base_oid,
            "",
        ]);
        let output = git.output().await?;
        if output.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("reference already exists") {
            Ok(false)
        } else {
            Err(failure(&git, &output.stderr))
        }
    }

    async fn add_worktree(
        &self,
        path: &Path,
        branch: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let mut git = command(self.open_path());
        git.args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--"])
            .arg(path)
            .arg(branch);
        run(git, cancel).await?;
        Ok(())
    }

    async fn rollback_add(&self, path: &Path, branch: &str, base_oid: &str) {
        let cancel = CancellationToken::new();
        self.remove_worktree(path, &cancel).await;
        self.rollback_claim(branch, base_oid).await;
    }

    async fn rollback_claim(&self, branch: &str, base_oid: &str) {
        let cancel = CancellationToken::new();
        self.delete_branch(branch, base_oid, &cancel).await;
    }

    async fn remove_worktree(&self, path: &Path, cancel: &CancellationToken) {
        let mut git = command(self.open_path());
        git.args(["worktree", "remove", "--force", "--"]).arg(path);
        if let Err(error) = run(git, cancel).await {
            tracing::warn!(%error, "failed to remove worktree after add failure");
            if let Err(error) = tokio::fs::remove_dir_all(path).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "failed to remove worktree directory after add failure");
            }
        }
    }

    async fn delete_branch(&self, branch: &str, base_oid: &str, cancel: &CancellationToken) {
        let mut git = command(self.open_path());
        git.args([
            "update-ref",
            "--no-deref",
            "-d",
            &branch_ref(branch),
            base_oid,
        ]);
        if let Err(error) = run(git, cancel).await {
            tracing::warn!(%error, "failed to delete claimed branch");
        }
    }

    async fn for_each_ref(&self, cancel: &CancellationToken) -> Result<Refs, Error> {
        let mut git = command(self.open_path());
        git.args([
            "-c",
            "core.quotePath=false",
            "for-each-ref",
            "--format=%(refname)%00%(upstream:short)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ]);
        let output = run(git, cancel).await?;
        Refs::parse(&output)
    }

    async fn configured_default(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, Error> {
        let mut git = command(self.open_path());
        git.args(["config", "--get", "--default", "", "init.defaultBranch"]);
        let output = run(git, cancel).await?;
        let name = String::from_utf8_lossy(trim_newline(&output)).into_owned();
        Ok((!name.is_empty()).then_some(name))
    }
}

fn claim_message(path: &Path) -> String {
    format!("viz worktree {}", path.display())
}

fn branch_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

async fn reserve_path(path: &Path) -> Result<(), Error> {
    match tokio::fs::create_dir(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(Error::Invalid("worktree path already exists"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug)]
struct HookResult {
    status: ExitStatus,
    stderr: Vec<u8>,
}

async fn run_post_checkout(path: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    let mut head = command(path);
    head.args(["rev-parse", "HEAD"]);
    let head = String::from_utf8_lossy(trim_newline(&run(head, cancel).await?)).into_owned();
    let zeros = "0".repeat(head.len());
    let mut git = command(path);
    git.args([
        "hook",
        "run",
        "--ignore-missing",
        "post-checkout",
        "--",
        &zeros,
        &head,
        "1",
    ]);
    git.stdout(Stdio::null());
    let result = run_hook(git, cancel).await?;
    if result.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    let stderr = stderr
        .trim()
        .chars()
        .take(crate::MAX_ERROR_CHARS)
        .collect::<String>();
    let message = if stderr.is_empty() {
        result.status.to_string()
    } else {
        stderr
    };
    Err(Error::Hook(message))
}

async fn run_hook(git: Command, cancel: &CancellationToken) -> Result<HookResult, Error> {
    let mut wrapped = CommandWrap::from(git);
    wrapped.wrap(KillOnDrop);
    #[cfg(unix)]
    wrapped.wrap(ProcessGroup::leader());
    let mut child = wrapped.spawn()?;
    let stderr = child
        .stderr()
        .take()
        .ok_or(Error::Invalid("git stderr pipe"))?;
    let completed = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            stop_hook(&mut child).await;
            return Err(Error::Cancelled);
        }
        result = tokio::time::timeout(HOOK_TIMEOUT, async {
            let (status, stderr) = tokio::try_join!(
                child.wait(),
                read_bounded(stderr, HOOK_DIAGNOSTIC_LIMIT),
            )?;
            Ok::<_, std::io::Error>((status, stderr.bytes))
        }) => result,
    };
    let Ok(completed) = completed else {
        stop_hook(&mut child).await;
        return Err(Error::Hook(format!(
            "timed out after {} seconds",
            HOOK_TIMEOUT.as_secs()
        )));
    };
    let (status, stderr) = completed?;
    Ok(HookResult { status, stderr })
}

async fn stop_hook(child: &mut Box<dyn ChildWrapper>) {
    if let Err(error) = child.start_kill() {
        tracing::debug!(%error, "failed to signal hook process group");
    }
    if let Err(error) = child.wait().await {
        tracing::warn!(%error, "failed to reap hook process group");
    }
}

impl Refs {
    fn parse(output: &[u8]) -> Result<Self, Error> {
        let mut refs = Self::default();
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
                refs.record_default(name, symref);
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
            .sort_by(|left, right| (left.remote, &left.name).cmp(&(right.remote, &right.name)));
        Ok(refs)
    }

    fn record_default(&mut self, name: &[u8], symref: &[u8]) {
        let Some(remote) = name
            .strip_prefix(b"refs/remotes/")
            .and_then(|name| name.strip_suffix(b"/HEAD"))
        else {
            return;
        };
        let prefix = format!("refs/remotes/{}/", String::from_utf8_lossy(remote));
        if let Some(branch) = symref.strip_prefix(prefix.as_bytes())
            && (remote == b"origin" || self.default.is_none())
        {
            self.default = Some(String::from_utf8_lossy(branch).into_owned());
        }
    }
}

impl Worktree {
    fn parse_all(output: &[u8]) -> Vec<Self> {
        let mut entries = Vec::new();
        let mut current: Option<Self> = None;
        for field in output.split(|byte| *byte == 0) {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                current = Some(Self {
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
}
