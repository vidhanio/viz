//! Git checkout placement, worktree lifecycle, and request resolution.
//!
//! A thread keeps its project while it moves between the project's own
//! checkout and linked worktrees; its working directory is the same path below
//! whichever checkout root it runs in. Moving never touches files in either
//! checkout and never removes the one left behind.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use notify::{Event, EventKind, RecursiveMode, Watcher as _, event::RemoveKind};
use sqlx::SqliteConnection;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use viz_git::{ChangePaths, Repository, WorktreeRemoval};
use viz_protocol::{
    GitChangePaths, GitChanges, GitChangesFile, GitCheckout, GitDiff, GitDiffContent,
    GitDiffLineKind, GitFileDiff, GitFileKind, GitHunk, GitLineStats, GitObservation, GitStatus,
    MoveThread, Moved, ThreadId, Worktree, WorktreeList, WorktreeTarget, limits,
};

use super::{
    Workspace, projects,
    reservations::Reservation,
    runs, segments,
    supervisor::{ThreadMsg, supervisor_closed},
    threads::{self, Checkout, Placed, Site, StoredThread},
};
use crate::{error::Error, workspace::StoredId};

/// Membership and the last Git observation accepted for that membership.
#[derive(Clone)]
pub(super) struct CheckoutInfo {
    pub(super) generation: u64,
    pub(super) head: CheckoutHead,
}

pub(super) use viz_protocol::CheckoutHead;

struct Observation {
    path: PathBuf,
    generation: u64,
    head: CheckoutHead,
}

impl Observation {
    fn read(path: &Path, info: &CheckoutInfo) -> Option<Self> {
        let head = match viz_git::fast_head_branch(path) {
            Ok(Some(branch)) => CheckoutHead::Git { branch },
            Ok(None) => CheckoutHead::Directory,
            Err(error) => CheckoutHead::Unavailable(error.to_string()),
        };
        (head != info.head).then(|| Self {
            path: path.to_owned(),
            generation: info.generation,
            head,
        })
    }

    async fn apply(self, tx: &mut super::db::Tx) -> Result<(), Error> {
        let Some(info) = Arc::make_mut(&mut tx.live.checkouts).get_mut(&self.path) else {
            return Ok(());
        };
        if info.generation == self.generation {
            info.head = self.head;
            tx.checkout_changed(self.path).await?;
        }
        Ok(())
    }
}

pub(super) type Checkouts = HashMap<PathBuf, CheckoutInfo>;

fn head_event(event: &Event) -> bool {
    event.need_rescan()
        || matches!(
            event.kind,
            EventKind::Remove(RemoveKind::Folder | RemoveKind::Any)
        )
        || event.paths.iter().any(|path| {
            path.file_name()
                .is_some_and(|name| name == "HEAD" || name == ".git")
        }) && !matches!(event.kind, EventKind::Access(_))
}

/// How often checkout HEADs are read again while filesystem notifications do
/// not cover every checkout.
const BRANCH_POLL: Duration = Duration::from_secs(1);
/// How often HEADs are reread when notifications cover every checkout, in
/// case one was missed.
const BRANCH_RESCAN: Duration = Duration::from_secs(30);
/// The longest wait between attempts to start the notification watcher.
const WATCHER_RETRY_MAX: Duration = Duration::from_secs(30);

impl Workspace {
    /// Records each checkout's HEAD, watching HEAD's parent because Git
    /// replaces HEAD with a rename. Project bindings and linked worktrees
    /// share watches on the same path.
    ///
    /// Every pass reads HEADs whether or not notifications work, so a new
    /// checkout never stays [`CheckoutHead::Pending`]; while the watcher is
    /// missing or incomplete, passes repeat every [`BRANCH_POLL`].
    pub(super) async fn watch_branches(self: Arc<Self>) {
        let dirty = Arc::new(Notify::new());
        let mut watcher = None;
        let mut watcher_retry = tokio::time::Instant::now();
        let mut watcher_delay = BRANCH_POLL;
        loop {
            if watcher.is_none() && tokio::time::Instant::now() >= watcher_retry {
                watcher = Self::branch_watcher(&dirty);
                if watcher.is_none() {
                    watcher_retry = tokio::time::Instant::now() + watcher_delay;
                    watcher_delay = (watcher_delay * 2).min(WATCHER_RETRY_MAX);
                }
            }
            let result = self.sync_branch_watches(watcher.as_mut()).await;
            let pause = if matches!(result, Ok(true)) {
                BRANCH_RESCAN
            } else {
                BRANCH_POLL
            };
            if let Err(error) = result {
                tracing::warn!(error = %viz_rpc::Report(&error), "recording checkout branches");
            }
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = self.broadcast.checkout_paths.notified() => {},
                () = dirty.notified() => {},
                () = tokio::time::sleep(pause) => {},
            }
        }
    }

    /// Watches every checkout's HEAD directory, when there is a watcher, then
    /// records the HEADs that changed. Returns whether notifications now
    /// cover every checkout.
    async fn sync_branch_watches(
        &self,
        watcher: Option<&mut notify::RecommendedWatcher>,
    ) -> Result<bool, Error> {
        let checkouts = self.db.live().checkouts;
        let complete = match watcher {
            Some(watcher) => {
                let paths = checkouts.keys().cloned().collect();
                let desired = tokio::task::spawn_blocking(move || desired_watch_dirs(paths))
                    .await
                    .map_err(Error::worker("finding checkout HEAD paths"))?;
                let mut complete = true;
                for dir in desired {
                    if let Err(error) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
                        tracing::debug!(path = %dir.display(), %error, "watching checkout branches");
                        complete = false;
                    }
                }
                complete
            }
            None => false,
        };
        let observations = tokio::task::spawn_blocking(move || {
            checkouts
                .iter()
                .filter_map(|(path, info)| Observation::read(path, info))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(Error::worker("reading checkout branches"))?;
        if !observations.is_empty() {
            self.db
                .write(move |mut tx| async move {
                    for observation in observations {
                        observation.apply(&mut tx).await?;
                    }
                    tx.commit(())
                })
                .await?;
        }
        Ok(complete)
    }

    /// Starts the notification watcher that wakes [`Self::watch_branches`],
    /// or `None` when the platform refuses one.
    fn branch_watcher(dirty: &Arc<Notify>) -> Option<notify::RecommendedWatcher> {
        let event = Arc::clone(dirty);
        let watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| match result {
                Ok(change) if head_event(&change) => event.notify_one(),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "checkout branch watch");
                    event.notify_one();
                }
            });
        match watcher {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::warn!(%error, "starting checkout branch watch; polling HEADs instead");
                None
            }
        }
    }
}

fn desired_watch_dirs(paths: Vec<PathBuf>) -> HashSet<PathBuf> {
    let mut desired = HashSet::new();
    for checkout in paths {
        if let Ok(Some(head)) = viz_git::head_path(&checkout)
            && let Some(dir) = head.parent()
        {
            desired.insert(dir.to_owned());
        }
        desired.insert(checkout);
    }
    desired
}

impl Workspace {
    pub(crate) async fn git_diff(&self, checkout: GitCheckout) -> Result<GitDiff, Error> {
        let repo = self.checkout_repository(checkout).await?;
        let diff = repo.diff(limits::GIT_DIFF_BYTES, &self.closing).await?;
        Ok(GitDiff {
            staged: diff.staged.into_iter().map(wire_diff).collect(),
            unstaged: diff.unstaged.into_iter().map(wire_diff).collect(),
            truncated: diff.truncated,
        })
    }

    pub(crate) async fn git_repository(&self, thread: ThreadId) -> Result<Repository, Error> {
        self.git_binding(thread).await.map(|(_, repo)| repo)
    }

    /// The repository checked out where `checkout` points. A project
    /// worktree must belong to the project's own repository.
    pub(crate) async fn checkout_repository(
        &self,
        checkout: GitCheckout,
    ) -> Result<Repository, Error> {
        let (project, worktree) = match checkout {
            GitCheckout::Thread { thread } => return self.git_repository(thread).await,
            GitCheckout::Project { project, worktree } => (project, worktree),
        };
        let path = self
            .db
            .read(async move |db| Ok(projects::StoredProject::require(db, &project).await?.path))
            .await?;
        let source = discover(Path::new(&path), &self.closing).await?;
        match worktree {
            None => Ok(source),
            Some(worktree) => {
                let (_, target) = sibling_worktree(&source, &worktree, &self.closing).await?;
                Ok(target)
            }
        }
    }

    pub(crate) async fn git_binding(
        &self,
        thread: ThreadId,
    ) -> Result<(String, Repository), Error> {
        let cwd = self
            .db
            .read(async move |db| threads::thread_cwd(db, thread).await)
            .await?;
        let repo = Repository::discover(Path::new(&cwd), &self.closing).await?;
        Ok((cwd, repo))
    }

    pub(crate) async fn observe_git(&self, repo: &Repository) -> GitObservation {
        match self.git_status(repo).await {
            Ok(status) => GitObservation::Status(status),
            Err(error) => GitObservation::Failed(viz_rpc::Report(&error).to_string()),
        }
    }

    pub(crate) async fn git_status(&self, repo: &Repository) -> Result<GitStatus, Error> {
        let checkout = checkout_path(repo)?;
        let (branch, changes) = tokio::try_join!(
            repo.branch(&self.closing),
            repo.changes(limits::GIT_DIFF_BYTES, &self.closing),
        )?;
        Ok(GitStatus {
            checkout: projects::path_text(checkout)?.to_owned(),
            branch,
            changes: wire_changes(changes),
        })
    }
}

pub(super) fn checkout_path(repo: &Repository) -> Result<&Path, viz_git::Error> {
    repo.identity()
        .checkout
        .as_deref()
        .ok_or(viz_git::Error::Bare)
}

const fn line_stats(stats: viz_git::LineStats) -> GitLineStats {
    GitLineStats {
        added: stats.added,
        removed: stats.removed,
    }
}

fn wire_changes(diff: viz_git::Changes) -> GitChanges {
    GitChanges {
        stats: line_stats(diff.stats),
        incomplete: diff.incomplete,
        staged: diff.staged.into_iter().map(wire_file).collect(),
        unstaged: diff.unstaged.into_iter().map(wire_file).collect(),
    }
}

fn wire_diff(diff: viz_git::FileDiff) -> GitFileDiff {
    let content = match diff.content {
        viz_git::DiffContent::Text(hunks) => {
            GitDiffContent::Text(hunks.into_iter().map(wire_hunk).collect())
        }
        viz_git::DiffContent::Binary => GitDiffContent::Binary,
        viz_git::DiffContent::Submodule => GitDiffContent::Submodule,
        viz_git::DiffContent::Unavailable => GitDiffContent::Unavailable,
    };
    GitFileDiff {
        file: wire_file(diff.file),
        old_mode: diff.old_mode,
        new_mode: diff.new_mode,
        content,
    }
}

fn wire_hunk(hunk: viz_git::Hunk) -> GitHunk {
    use viz_git::DiffLineKind;
    GitHunk {
        old_start: hunk.header.before_hunk_start,
        old_len: hunk.header.before_hunk_len,
        new_start: hunk.header.after_hunk_start,
        new_len: hunk.header.after_hunk_len,
        lines: hunk
            .lines
            .into_iter()
            .map(|(kind, text)| {
                let kind = match kind {
                    DiffLineKind::Context => GitDiffLineKind::Context,
                    DiffLineKind::Add => GitDiffLineKind::Add,
                    DiffLineKind::Remove => GitDiffLineKind::Remove,
                };
                (kind, text)
            })
            .collect(),
    }
}

fn wire_file(file: viz_git::ChangedFile) -> GitChangesFile {
    GitChangesFile {
        paths: match file.paths {
            ChangePaths::Added(path) => GitChangePaths::Added(path.to_string_lossy().into_owned()),
            ChangePaths::Deleted(path) => {
                GitChangePaths::Deleted(path.to_string_lossy().into_owned())
            }
            ChangePaths::Same(path) => GitChangePaths::Same(path.to_string_lossy().into_owned()),
            ChangePaths::Moved { old, new } => GitChangePaths::Moved {
                old: old.to_string_lossy().into_owned(),
                new: new.to_string_lossy().into_owned(),
            },
        },
        kind: match file.kind {
            viz_git::FileKind::Added => GitFileKind::Added,
            viz_git::FileKind::Deleted => GitFileKind::Deleted,
            viz_git::FileKind::Modified => GitFileKind::Modified,
            viz_git::FileKind::Renamed => GitFileKind::Renamed,
            viz_git::FileKind::Copied => GitFileKind::Copied,
            viz_git::FileKind::TypeChanged => GitFileKind::TypeChanged,
            viz_git::FileKind::Conflicted => GitFileKind::Conflicted,
            viz_git::FileKind::Untracked => GitFileKind::Untracked,
            viz_git::FileKind::Other => GitFileKind::Other,
        },
        incomplete: file.incomplete,
        stats: file.stats.map(line_stats),
    }
}

const OWNER_MARKER: &str = "viz-managed-checkout";

pub(super) async fn repository(path: &str) -> Option<PathBuf> {
    let repo = Repository::discover(Path::new(path), &CancellationToken::new())
        .await
        .ok()?;
    Some(repo.identity().common_dir.clone())
}

/// Where a launch or move puts a thread, owning what it must until the
/// commit that binds it.
#[derive(Debug)]
pub(super) struct Placement {
    pub(super) checkout: Checkout,
    hold: Hold,
}

/// What a placement owns between its resolution and its binding commit.
#[derive(Debug)]
enum Hold {
    /// A directory outside the managed worktrees, which viz never removes.
    Unmanaged,
    /// An existing managed checkout, reserved and then revalidated, so an
    /// explicit removal cannot take it before the binding commits.
    Existing { _reservation: Reservation },
    /// A worktree this placement created on a path it reserved first. Only
    /// its holder can discard it.
    Created {
        thread: ThreadId,
        _reservation: Reservation,
    },
}

pub(super) struct PlacementOwner<'a> {
    pub(super) thread: ThreadId,
    pub(super) title: &'a str,
}

impl Placement {
    pub(super) async fn discard(self, workspace: &Workspace) {
        if let Hold::Created {
            thread,
            _reservation,
        } = self.hold
        {
            workspace.release_unbound(thread).await;
        }
    }
}

impl Workspace {
    /// Removes every managed checkout left unbound by a crash: one a launch
    /// was placing, or one a deleted thread left.
    pub(super) async fn recover_unbound(&self) -> Result<(), Error> {
        let pending = self
            .db
            .read(async |db| {
                Ok(sqlx::query_scalar!("SELECT thread FROM unbound_checkouts")
                    .fetch_all(db)
                    .await?)
            })
            .await?;
        for key in pending {
            self.release_unbound(ThreadId::from_stored(&key)?).await;
        }
        Ok(())
    }

    /// Removes `thread`'s unbound checkout, leaving its row for the next
    /// startup when that fails.
    async fn release_unbound(&self, thread: ThreadId) {
        let removed = async {
            let checkout = self
                .db
                .read(async move |db| {
                    let key = thread.stored();
                    Ok(sqlx::query_as!(
                        UnboundCheckout,
                        "SELECT source, path, branch FROM unbound_checkouts WHERE thread = ?",
                        key
                    )
                    .fetch_one(db)
                    .await?)
                })
                .await?;
            self.remove_unbound(thread, &checkout).await
        };
        if let Err(error) = removed.await {
            tracing::warn!(%thread, %error, "unbound checkout cleanup pending");
        }
    }

    /// Removes `checkout`, then forgets it.
    pub(super) async fn remove_unbound(
        &self,
        thread: ThreadId,
        checkout: &UnboundCheckout,
    ) -> Result<(), Error> {
        checkout.remove(&self.worktrees).await?;
        self.forget_unbound(thread).await
    }

    async fn forget_unbound(&self, thread: ThreadId) -> Result<(), Error> {
        self.db
            .write(move |mut tx| async move {
                let key = thread.stored();
                sqlx::query!("DELETE FROM unbound_checkouts WHERE thread = ?", key)
                    .execute(&mut *tx)
                    .await?;
                tx.commit(())
            })
            .await
    }
}

pub(super) struct Listed {
    pub(super) path: String,
    pub(super) branch: Option<String>,
    pub(super) main: bool,
}

pub(super) async fn list(dir: &Path) -> Result<Vec<Listed>, Error> {
    let cancel = CancellationToken::new();
    let repo = discover(dir, &cancel).await?;
    repo.worktrees(&cancel)
        .await?
        .into_iter()
        .filter(|entry| !entry.bare)
        .map(|entry| {
            Ok(Listed {
                path: projects::path_text(&entry.path)?.to_owned(),
                branch: entry.branch,
                main: entry.main,
            })
        })
        .collect()
}

/// The root of the worktree at `path` and its repository, which must be a
/// worktree of `source`'s repository.
async fn sibling_worktree(
    source: &Repository,
    path: &str,
    cancel: &CancellationToken,
) -> Result<(PathBuf, Repository), Error> {
    let requested = projects::directory(Path::new(path)).await?;
    let target = discover(&requested, cancel).await?;
    if target.identity().checkout.as_ref() != Some(&requested)
        || target.identity().common_dir != source.identity().common_dir
    {
        return Err(Error::invalid(
            "not a worktree of this project's repository",
        ));
    }
    Ok((requested, target))
}

/// Resolves an existing worktree of `source`'s repository, and the directory
/// in it that mirrors `source`'s place in its own checkout.
async fn existing(source: &Path, path: &str) -> Result<Checkout, Error> {
    let cancel = CancellationToken::new();
    let source_path = projects::directory(source).await?;
    let source = discover(&source_path, &cancel).await?;
    let (requested, target) = sibling_worktree(&source, path, &cancel).await?;
    let prefix = prefix(&source, &source_path)?;
    let cwd = worktree_cwd(&requested, prefix).await?;
    Ok(Checkout {
        cwd: projects::path_text(&cwd)?.to_owned(),
        worktree: target
            .identity()
            .linked
            .then(|| projects::path_text(&requested).map(str::to_owned))
            .transpose()?,
    })
}

async fn worktree_cwd(root: &Path, prefix: &Path) -> Result<PathBuf, Error> {
    let cwd = projects::directory(&root.join(prefix)).await?;
    if !cwd.starts_with(root) {
        return Err(Error::invalid("directory is outside the target worktree"));
    }
    Ok(cwd)
}

async fn exists(path: &Path) -> Result<bool, Error> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn mark(root: &Path, path: &Path, cancel: &CancellationToken) -> Result<(), Error> {
    let repo = discover(path, cancel).await?;
    tokio::fs::write(
        repo.identity().git_dir.join(OWNER_MARKER),
        projects::path_text(root)?,
    )
    .await?;
    Ok(())
}

pub(super) async fn managed(root: &Path, path: &str) -> bool {
    let path = Path::new(path);
    if !path.starts_with(root) {
        return false;
    }
    let cancel = CancellationToken::new();
    let Ok(repo) = discover(path, &cancel).await else {
        return false;
    };
    repo.identity().linked
        && repo.identity().checkout.as_deref() == Some(path)
        && tokio::fs::read_to_string(repo.identity().git_dir.join(OWNER_MARKER))
            .await
            .is_ok_and(|owner| root.to_str() == Some(owner.as_str()))
}

/// A managed checkout no thread binds: one a launch is placing, or one a
/// deleted thread left. Kept in `unbound_checkouts` until it is removed or a
/// thread binds its path.
#[derive(Debug, Clone)]
pub(super) struct UnboundCheckout {
    /// The main checkout of its repository.
    pub(super) source: String,
    pub(super) path: String,
    pub(super) branch: String,
}

impl UnboundCheckout {
    /// The managed worktree at `path`, which must be clean and carry viz's
    /// claim on its branch.
    pub(super) async fn of_worktree(path: String) -> Result<Self, Error> {
        let cancel = CancellationToken::new();
        let checkout = Path::new(&path);
        let repo = discover(checkout, &cancel).await?;
        repo.require_clean(&cancel).await?;
        let entries = repo.worktrees(&cancel).await?;
        let main = entries
            .iter()
            .find(|entry| entry.main)
            .ok_or_else(|| Error::invalid("missing main checkout"))?;
        let branch = entries
            .iter()
            .find(|entry| !entry.main && entry.path == checkout)
            .and_then(|entry| entry.branch.clone())
            .ok_or_else(|| Error::invalid("missing worktree branch"))?;
        if !repo.owns_claim(checkout, &branch, &cancel).await? {
            return Err(threads::PlacementRejection::Unmanaged(path).into());
        }
        Ok(Self {
            source: projects::path_text(&main.path)?.to_owned(),
            path,
            branch,
        })
    }

    /// Records it in `tx`, before the effect that unbinds it.
    pub(super) async fn record(
        &self,
        tx: &mut super::db::Tx,
        thread: ThreadId,
    ) -> Result<(), Error> {
        let key = thread.stored();
        sqlx::query!(
            "INSERT INTO unbound_checkouts(thread, source, path, branch) VALUES (?, ?, ?, ?)",
            key,
            self.source,
            self.path,
            self.branch
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Removes the worktree and its branch, as far as Git still shows them
    /// as viz's: under the managed root, on its branch, with viz's claim in
    /// the branch's reflog. Each step may already be done.
    async fn remove(&self, root: &Path) -> Result<(), Error> {
        let path = Path::new(&self.path);
        if !path.starts_with(root) {
            return Err(Error::invalid("checkout outside the managed root"));
        }
        let cancel = CancellationToken::new();
        let repo = discover(Path::new(&self.source), &cancel).await?;
        let entries = repo.worktrees(&cancel).await?;
        let registered = entries.iter().find(|entry| entry.path == path);
        if let Some(entry) = registered {
            if entry.main
                || entry.branch.as_ref() != Some(&self.branch)
                || !repo.owns_claim(path, &self.branch, &cancel).await?
            {
                return Err(threads::PlacementRejection::Unmanaged(self.path.clone()).into());
            }
            repo.remove_worktree_with(path, WorktreeRemoval::Clean, &cancel)
                .await?;
        }
        // A crash can separate the branch claim, directory reservation,
        // checkout registration and either half of their removal.
        if repo
            .branches(&cancel)
            .await?
            .entries
            .iter()
            .any(|branch| !branch.remote && branch.name == self.branch)
            && repo.owns_claim(path, &self.branch, &cancel).await?
        {
            if registered.is_none() && exists(path).await? {
                tokio::fs::remove_dir(path).await?;
            }
            repo.discard_branch(&self.branch, &cancel).await?;
        }
        Ok(())
    }
}

pub(super) async fn remove(root: &Path, path: &str, force: bool) -> Result<(), Error> {
    if !managed(root, path).await {
        return Err(threads::PlacementRejection::Unmanaged(path.to_owned()).into());
    }
    let cancel = CancellationToken::new();
    let path = Path::new(path);
    let repo = discover(path, &cancel).await?;
    let mode = if force {
        WorktreeRemoval::Discard
    } else {
        WorktreeRemoval::Clean
    };
    Ok(repo.remove_worktree_with(path, mode, &cancel).await?)
}

async fn discover(path: &Path, cancel: &CancellationToken) -> Result<Repository, Error> {
    Ok(Repository::discover(path, cancel).await?)
}

fn prefix<'a>(repo: &Repository, path: &'a Path) -> Result<&'a Path, Error> {
    let root = repo
        .identity()
        .checkout
        .as_deref()
        .ok_or(viz_git::Error::Bare)?;
    path.strip_prefix(root)
        .map_err(|error| Error::invalid(format!("directory is outside the checkout: {error}")))
}

impl Workspace {
    /// Whether a thread's checkout is a place in the project it is filed
    /// under.
    pub(super) async fn within(&self, binding: &threads::Binding) -> bool {
        let Some(project) = &binding.project else {
            return false;
        };
        let cwd = &binding.checkout.cwd;
        if cwd == project {
            return true;
        }
        let (here, there) = tokio::join!(repository(cwd), repository(project));
        threads::within(
            Site {
                path: cwd,
                repository: here.as_deref(),
            },
            Site {
                path: project,
                repository: there.as_deref(),
            },
        )
    }

    /// Resolves `target` in `project`'s repository and holds it. `source` is
    /// the checkout a new worktree branches from by default, and `title`
    /// names its branch.
    pub(super) async fn place(
        &self,
        owner: PlacementOwner<'_>,
        project: &str,
        source: &Path,
        target: &WorktreeTarget,
    ) -> Result<Placement, Error> {
        match target {
            WorktreeTarget::Local => {
                self.hold(Checkout {
                    cwd: project.to_owned(),
                    worktree: None,
                })
                .await
            }
            WorktreeTarget::Existing { path } => {
                let resolved = existing(source, path).await?;
                let placement = self.hold(resolved).await?;
                if existing(source, path).await? != placement.checkout {
                    return Err(Error::invalid(format!(
                        "{path} changed while it was being reserved"
                    )));
                }
                Ok(placement)
            }
            WorktreeTarget::New { base, branch } => {
                self.create_worktree(owner, source, base.as_deref(), branch.as_deref())
                    .await
            }
        }
    }

    /// Creates a worktree of `source`'s repository on a path reserved before
    /// `git worktree add` makes it visible, and returns it still reserved.
    #[expect(
        clippy::too_many_lines,
        reason = "worktree creation validates placement, branch, and checkout in one sequence"
    )]
    async fn create_worktree(
        &self,
        owner: PlacementOwner<'_>,
        source: &Path,
        base: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Placement, Error> {
        let PlacementOwner { thread, title } = owner;
        let root = &self.worktrees;
        let cancel = CancellationToken::new();
        let source = projects::directory(source).await?;
        let repo = discover(&source, &cancel).await?;
        let top = repo
            .identity()
            .checkout
            .as_deref()
            .ok_or(viz_git::Error::Bare)?;
        let prefix = prefix(&repo, &source)?;
        let repo_name = top
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("repo");
        let parent = root.join(threads::repository_dir(repo_name));
        tokio::fs::create_dir_all(&parent).await?;
        let parent = tokio::fs::canonicalize(parent).await?;
        if !parent.starts_with(root) {
            return Err(Error::invalid(
                "worktree directory is outside the managed root",
            ));
        }
        let names = repo.branches(&cancel).await?;
        let branch = threads::available_branch(
            title,
            branch,
            names
                .entries
                .iter()
                .filter(|branch| !branch.remote)
                .map(|branch| branch.name.as_str()),
        );
        let digest = blake3::hash(branch.as_bytes()).to_hex();
        let path = parent.join(format!(
            "{}-{thread}-{}",
            threads::worktree_stem(&branch),
            &digest[..12]
        ));
        let reservation = self.reservations.try_acquire(path.clone()).await?;
        if exists(&path).await? {
            return Err(Error::invalid("worktree path already exists"));
        }
        let path_text = projects::path_text(&path)?.to_owned();
        let unbound = UnboundCheckout {
            source: projects::path_text(&source)?.to_owned(),
            path: path_text.clone(),
            branch: branch.clone(),
        };
        let recorded = unbound.clone();
        self.db
            .write(move |mut tx| async move {
                recorded.record(&mut tx, thread).await?;
                tx.commit(())
            })
            .await?;
        if let Err(error) = repo
            .add_worktree_from(&path, &branch, base.unwrap_or("HEAD"), &cancel)
            .await
        {
            self.forget_unbound(thread).await?;
            return Err(error.into());
        }
        let prepared = async {
            let cwd = worktree_cwd(&path, prefix).await?;
            let cwd = projects::path_text(&cwd)?.to_owned();
            mark(root, &path, &cancel).await?;
            Ok::<_, Error>(cwd)
        }
        .await;
        let cwd = match prepared {
            Ok(cwd) => cwd,
            Err(error) => {
                self.release_unbound(thread).await;
                return Err(error);
            }
        };
        Ok(Placement {
            checkout: Checkout {
                cwd,
                worktree: Some(path_text),
            },
            hold: Hold::Created {
                thread,
                _reservation: reservation,
            },
        })
    }

    /// Holds an existing checkout for a launch or move. A checkout inside the
    /// managed worktrees is reserved under its worktree root, the path an
    /// explicit removal reserves, waiting for any removal in progress; the
    /// directory is checked again once reserved.
    pub(super) async fn hold(&self, checkout: Checkout) -> Result<Placement, Error> {
        let root = match &checkout.worktree {
            Some(worktree) => Some(PathBuf::from(worktree)),
            None if Path::new(&checkout.cwd).starts_with(&self.worktrees) => {
                let repo = discover(Path::new(&checkout.cwd), &self.closing).await?;
                Some(checkout_path(&repo)?.to_owned())
            }
            None => None,
        };
        let Some(root) = root else {
            return Ok(Placement {
                checkout,
                hold: Hold::Unmanaged,
            });
        };
        let reservation = self.reservations.acquire(root).await?;
        projects::directory(Path::new(&checkout.cwd)).await?;
        Ok(Placement {
            checkout,
            hold: Hold::Existing {
                _reservation: reservation,
            },
        })
    }

    pub(crate) async fn list_worktrees(&self, project: &str) -> Result<WorktreeList, Error> {
        let project = project.to_owned();
        let (project, filed) = self
            .db
            .read(async move |db| {
                let project = projects::StoredProject::require(db, &project).await?.path;
                let project_value = project.clone();
                let rows = sqlx::query!(
                    "SELECT id, cwd FROM threads
                     WHERE project = ?1 OR worktree IS NOT NULL ORDER BY id",
                    project_value,
                )
                .fetch_all(&mut *db)
                .await?;
                let mut filed = Vec::with_capacity(rows.len());
                for row in rows {
                    filed.push((ThreadId::from_stored(&row.id)?, row.cwd));
                }
                Ok((project, filed))
            })
            .await?;
        let listed = list(Path::new(&project)).await?;
        let mut by_checkout = HashMap::<String, Vec<ThreadId>>::new();
        let mut resolved = HashMap::new();
        for (thread, cwd) in filed {
            let root = match resolved.entry(cwd) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let repo = Repository::discover(Path::new(entry.key()), &self.closing).await;
                    let checkout = repo.ok().and_then(|repo| {
                        repo.identity()
                            .checkout
                            .as_deref()
                            .and_then(Path::to_str)
                            .map(str::to_owned)
                    });
                    entry.insert(checkout)
                }
            };
            if let Some(path) = root {
                by_checkout.entry(path.clone()).or_default().push(thread);
            }
        }
        let mut worktrees = Vec::with_capacity(listed.len());
        for checkout in listed {
            let threads = by_checkout.remove(&checkout.path).unwrap_or_default();
            worktrees.push(Worktree {
                managed: !checkout.main && managed(&self.worktrees, &checkout.path).await,
                path: checkout.path,
                branch: checkout.branch,
                main: checkout.main,
                threads,
            });
        }
        Ok(WorktreeList { worktrees })
    }

    /// Checks that no thread other than `except` runs in `path`.
    /// Uses a binary range for descendants whose paths begin with `path/`.
    pub(super) async fn require_unused(
        db: &mut SqliteConnection,
        path: &str,
        except: Option<ThreadId>,
    ) -> Result<(), Error> {
        // `/` sorts just before `0`, so the range holds every path below
        // `path`.
        let path_value = path;
        let except_key = except.map(StoredId::stored);
        let user: Option<Vec<u8>> = sqlx::query_scalar!(
            "SELECT id FROM threads
             WHERE (worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0'))
               AND (?2 IS NULL OR id <> ?2)
             LIMIT 1",
            path_value,
            except_key,
        )
        .fetch_optional(db)
        .await?;
        let user = match user {
            Some(user) => Some(ThreadId::from_stored(&user)?),
            None => None,
        };
        Ok(threads::removable(path, user)?)
    }

    pub(crate) async fn remove_worktree(
        self: &Arc<Self>,
        path: &str,
        force: bool,
    ) -> Result<(), Error> {
        let workspace = Arc::clone(self);
        let path = path.to_owned();
        self.jobs
            .spawn(async move {
                let _reservation = workspace
                    .reservations
                    .try_acquire(PathBuf::from(&path))
                    .await?;
                let unused = path.clone();
                workspace
                    .db
                    .read(async move |db| Self::require_unused(db, &unused, None).await)
                    .await?;
                remove(&workspace.worktrees, &path, force).await
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Moves an idle thread. Its harness stops; the next run starts a new
    /// session in the new directory.
    /// Placement and rebinding run as a tracked job so a new worktree is
    /// either bound or discarded even if the caller stops waiting.
    pub(crate) async fn move_thread(self: &Arc<Self>, args: MoveThread) -> Result<Moved, Error> {
        let thread = args.thread;
        let (binding, title) = self
            .db
            .read(async move |db| {
                let record = StoredThread::require(db, thread).await?;
                runs::Pending::Work.forbid(db, thread).await?;
                let title = record.title.clone();
                Ok((record.into_binding(), title))
            })
            .await?;
        let project = binding
            .project
            .clone()
            .ok_or(threads::TitleRejection::NoProject)?;
        let source = Placed {
            project: Some(&project),
            checkout: &binding.checkout,
            within: self.within(&binding).await,
        }
        .source(&project)
        .to_owned();
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(
                        PlacementOwner {
                            thread,
                            title: &title,
                        },
                        &project,
                        Path::new(&source),
                        &args.worktree,
                    )
                    .await?;
                if placement.checkout == binding.checkout {
                    return workspace.moved(thread).await;
                }
                let rebound = workspace
                    .rebind(thread, binding, placement.checkout.clone())
                    .await;
                if let Err(error) = rebound {
                    placement.discard(&workspace).await;
                    return Err(error);
                }
                drop(placement);
                workspace.moved(thread).await
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn rebind(
        self: &Arc<Self>,
        thread: ThreadId,
        before: threads::Binding,
        after: Checkout,
    ) -> Result<(), Error> {
        let (reply, result) = oneshot::channel();
        self.db
            .read(async move |db| threads::require_thread(db, thread).await)
            .await?;
        self.post(
            thread,
            ThreadMsg::Rebind {
                before: Box::new(before),
                after,
                reply,
            },
        );
        result.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before rebinding");
            supervisor_closed()
        })?
    }

    /// Only the session owner may change the binding while the thread is idle.
    pub(super) async fn apply_checkout(
        self: &Arc<Self>,
        thread: ThreadId,
        before: &threads::Binding,
        after: &Checkout,
    ) -> Result<(), Error> {
        // The placement was resolved before waiting for the session owner.
        tokio::fs::metadata(&after.cwd).await?;
        let expected_checkout = before.checkout.clone();
        let next_checkout = after.clone();
        self.db
            .write(move |mut tx| async move {
                let current = StoredThread::require(&mut tx, thread).await?.into_binding();
                if current.checkout != expected_checkout {
                    return Err(threads::TitleRejection::Moved.into());
                }
                runs::Pending::Work.forbid(&mut tx, thread).await?;
                let mut session = current.session;
                session.observed.usage = None;
                let thread_key = thread.stored();
                let next_cwd = next_checkout.cwd;
                let next_worktree = next_checkout.worktree;
                sqlx::query!(
                    "UPDATE threads SET cwd = ?2, worktree = ?3, setup_failure_reason = NULL,
                        setup_failure_detail = NULL
                     WHERE id = ?1",
                    thread_key,
                    next_cwd,
                    next_worktree,
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.thread(thread);
                tx.dirty.checkout_paths();
                // The session stays behind; the next one opens in the new
                // directory and is seeded with the history.
                segments::OpenSegment::end(&mut tx, thread).await?;
                runs::ControlRun::open(&mut tx, thread).await?;
                session.save(&mut tx, thread).await?;
                session.relabel(&mut tx, thread).await?;
                tx.commit(())
            })
            .await
    }

    async fn moved(&self, thread: ThreadId) -> Result<Moved, Error> {
        let mut pinned = self.db.pin().await?;
        let at = pinned.snapshot();
        let thread = StoredThread::require(at.db, thread).await?;
        Ok(Moved {
            worktree: thread.worktree(&at.live.checkouts),
            cwd: thread.cwd,
        })
    }
}
