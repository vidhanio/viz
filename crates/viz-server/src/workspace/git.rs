//! Git checkout placement, worktree lifecycle, and request resolution.
//!
//! A thread keeps its project while it moves between the project's own
//! checkout and linked worktrees; its working directory is the same path below
//! whichever checkout root it runs in. Moving never touches files in either
//! checkout and never removes the one left behind.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{Event, EventKind, RecursiveMode, Watcher as _, event::RemoveKind};
use sqlx::SqliteConnection;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use viz_git::{Repository, WorktreeRemoval};
use viz_protocol::{
    GitChanges, GitChangesFile, GitDiff, GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind,
    GitHunk, GitLineStats, GitStatus, MoveThread, Moved, ThreadId, Worktree, WorktreeList,
    WorktreeTarget, limits,
};

use super::{
    Workspace, projects, runs,
    supervisor::{ThreadMsg, supervisor_closed},
    threads::{self, Checkout, Handoff, Placed, Site, StoredThread},
};
use crate::{error::Error, workspace::StoredId};

/// Seeds new checkout rows before their project and thread changes are
/// projected.
pub(super) async fn sync_checkout_paths(db: &mut SqliteConnection) -> Result<(), Error> {
    sqlx::query!("DELETE FROM checkouts WHERE path NOT IN (SELECT path FROM checkout_paths)")
        .execute(&mut *db)
        .await?;
    let paths: Vec<String> = sqlx::query_scalar!(
        r#"SELECT path AS "path!: String" FROM checkout_paths
           WHERE path NOT IN (SELECT path FROM checkouts)"#,
    )
    .fetch_all(&mut *db)
    .await?;
    observe(db, &paths).await
}

async fn observe(db: &mut SqliteConnection, paths: &[String]) -> Result<(), Error> {
    for path in paths {
        let head = viz_git::fast_head_branch(Path::new(path));
        let path_value = path;
        let has_head = head.is_some();
        let head_entry = head.flatten();
        sqlx::query!(
            "INSERT INTO checkouts (path, is_git, branch) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET is_git = excluded.is_git, branch = excluded.branch
             WHERE checkouts.is_git IS NOT excluded.is_git
                OR checkouts.branch IS NOT excluded.branch",
            path_value,
            has_head,
            head_entry,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

pub(super) async fn refresh_checkouts(db: &mut SqliteConnection) -> Result<(), Error> {
    sync_checkout_paths(db).await?;
    let paths = checkout_paths(db).await?;
    observe(db, &paths).await
}

async fn checkout_paths(db: &mut SqliteConnection) -> Result<Vec<String>, Error> {
    Ok(
        sqlx::query_scalar!(r#"SELECT path AS "path!: String" FROM checkout_paths"#)
            .fetch_all(db)
            .await?,
    )
}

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

impl Workspace {
    /// Watches HEAD's parent because Git replaces HEAD with a rename.
    /// Project bindings and linked worktrees share watches on the same path.
    #[expect(
        clippy::excessive_nesting,
        reason = "the branch watcher diffs desired and registered paths after each database read"
    )]
    pub(super) async fn watch_branches(self: Arc<Self>) {
        let dirty = Arc::new(Notify::new());
        let event = Arc::clone(&dirty);
        let watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| match result {
                Ok(change) if head_event(&change) => event.notify_one(),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "checkout branch watch");
                    event.notify_one();
                }
            });
        let mut watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                tracing::warn!(%error, "starting checkout branch watch");
                return;
            }
        };
        let mut registered = HashSet::<PathBuf>::new();
        loop {
            let result = async {
                let paths = self.db.read(async |db| checkout_paths(db).await).await?;
                let desired = tokio::task::spawn_blocking(move || {
                    paths.iter().flat_map(|path| {
                        let checkout = Path::new(path);
                        let metadata = viz_git::head_path(checkout)
                            .and_then(|head| head.parent().map(Path::to_owned));
                        [Some(checkout.to_owned()), metadata].into_iter().flatten()
                    }).collect::<HashSet<_>>()
                }).await.map_err(Error::worker("finding checkout HEAD paths"))?;
                for dir in registered.difference(&desired) {
                    if let Err(error) = watcher.unwatch(dir)
                        && !matches!(error.kind, notify::ErrorKind::WatchNotFound)
                    {
                        tracing::warn!(path = %dir.display(), %error, "removing checkout branch watch");
                    }
                }
                registered.retain(|dir| desired.contains(dir));
                let added = desired.difference(&registered).cloned().collect::<Vec<_>>();
                for dir in added {
                    match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                        Ok(()) => { registered.insert(dir); }
                        Err(error) => tracing::warn!(path = %dir.display(), %error, "watching checkout branches"),
                    }
                }
                self.db
                    .write(async |tx| refresh_checkouts(tx).await)
                    .await
            }.await;
            if let Err(error) = result {
                tracing::warn!(error = %viz_rpc::Report(&error), "recording checkout branches");
            }
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = self.journal.checkout_paths.notified() => {},
                () = dirty.notified() => {},
            }
        }
    }
}

impl Workspace {
    pub(crate) async fn git_diff(&self, thread: ThreadId) -> Result<GitDiff, Error> {
        let repo = self.git_repository(thread).await?;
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

    /// Clears a finished or unarmed removal and wakes the threads it excluded.
    pub(super) async fn clear_removal(&self, path: &str) -> Result<(), Error> {
        let path = path.to_owned();
        let supervisor = self.supervisor.clone();
        self.db
            .write(async move |tx| {
                let path_key = path.as_str();
                sqlx::query!("DELETE FROM worktree_removals WHERE path = ?1", path_key)
                    .execute(&mut **tx)
                    .await?;
                let path_value_2 = path;
                let rows = sqlx::query!(
                    "SELECT id FROM threads
                     WHERE worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0')",
                    path_value_2,
                )
                .fetch_all(&mut **tx)
                .await?;
                let mut threads = Vec::with_capacity(rows.len());
                for row in rows {
                    threads.push(ThreadId::from_stored(&row.id)?);
                }
                tx.after(move || {
                    for thread in threads {
                        super::supervisor::wake(&supervisor, thread);
                    }
                });
                Ok(())
            })
            .await
    }

    pub(super) async fn finish_removal(
        &self,
        path: &str,
        token: &str,
        force: bool,
    ) -> Result<(), Error> {
        let result = remove_released(&self.worktrees, path, token, force).await;
        self.clear_removal(path).await?;
        result
    }

    /// Startup resolves every intent before queued turns can be claimed. An
    /// unarmed intent never authorized removal of a marked checkout.
    #[expect(
        clippy::excessive_nesting,
        reason = "recovery distinguishes legacy tokens, in-use paths, and removal failures"
    )]
    pub(super) async fn recover_worktree_removals(&self) -> Result<(), Error> {
        struct Removal {
            path: String,
            token: Option<String>,
            force: bool,
        }

        let intents: Vec<Removal> = self
            .db
            .read(async |db| {
                let rows = sqlx::query!("SELECT path, token, force FROM worktree_removals",)
                    .fetch_all(&mut *db)
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| Removal {
                        path: row.path,
                        token: row.token,
                        force: row.force != 0,
                    })
                    .collect())
            })
            .await?;
        for Removal { path, token, force } in intents {
            if let Some(token) = token {
                // Legacy release rows could coexist with a thread bound to
                // that path after a failed removal. Clear those intents.
                if let Err(error) = self
                    .db
                    .read({
                        let path = path.clone();
                        async move |db| Self::require_unused(db, &path, None).await
                    })
                    .await
                {
                    if !matches!(
                        error,
                        Error::Placement(threads::PlacementRejection::InUse { .. })
                    ) {
                        return Err(error);
                    }
                } else if let Err(error) =
                    remove_released(&self.worktrees, &path, &token, force).await
                {
                    tracing::warn!(%path, error = %viz_rpc::Report(&error), "recovering worktree removal");
                }
            }
            self.clear_removal(&path).await?;
        }
        Ok(())
    }
}

/// The writer orders reservations against run claims and checkout binding.
pub(super) async fn reserve_removal(
    db: &mut SqliteConnection,
    path: &str,
    force: bool,
) -> Result<(), Error> {
    let path_value_3 = path;
    let busy = sqlx::query_scalar!(
        "SELECT EXISTS (
            SELECT 1 FROM worktree_removals AS r
            WHERE r.path = ?1 OR (r.path >= ?1 || '/' AND r.path < ?1 || '0')
               OR (?1 >= r.path || '/' AND ?1 < r.path || '0')
         ) OR EXISTS (
            SELECT 1 FROM runs JOIN threads ON threads.id = runs.thread
            WHERE runs.status = 'running'
              AND (worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0'))
         ) != 0",
        path_value_3,
    )
    .fetch_one(&mut *db)
    .await?;
    if busy != 0 {
        return Err(viz_git::Error::Busy.into());
    }
    let path_value_4 = path;
    let force_value = force;
    sqlx::query!(
        "INSERT INTO worktree_removals (path, force) VALUES (?1, ?2)",
        path_value_4,
        force_value,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub(super) async fn arm_removal(
    db: &mut SqliteConnection,
    path: &str,
    token: &str,
) -> Result<(), Error> {
    let path_value_5 = path;
    let token_value = token;
    sqlx::query!(
        "UPDATE worktree_removals SET token = ?2 WHERE path = ?1",
        path_value_5,
        token_value,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub(super) async fn thread_checkout_removing(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
            SELECT 1 FROM threads AS t JOIN worktree_removals AS r
            WHERE t.id = ?1 AND (
                t.worktree = r.path OR t.cwd = r.path
                OR (t.cwd >= r.path || '/' AND t.cwd < r.path || '0')
            )
        ) != 0",
        thread_key,
    )
    .fetch_one(&mut *db)
    .await?
        != 0)
}

pub(super) async fn admit_checkout(
    db: &mut SqliteConnection,
    checkout: &Checkout,
) -> Result<(), Error> {
    let checkout_cwd = checkout.cwd.clone();
    let checkout_worktree = checkout.worktree.clone();
    let removing = sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM worktree_removals AS r
         WHERE ?2 = r.path OR ?1 = r.path
           OR (?1 >= r.path || '/' AND ?1 < r.path || '0')) != 0",
        checkout_cwd,
        checkout_worktree,
    )
    .fetch_one(&mut *db)
    .await?;
    if removing != 0 {
        return Err(viz_git::Error::Busy.into());
    }
    Ok(())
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
        old_path: file
            .old_path
            .map(|path| path.to_string_lossy().into_owned()),
        new_path: file
            .new_path
            .map(|path| path.to_string_lossy().into_owned()),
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

const RELEASE_MARKER: &str = "viz-worktree-release";
const OWNER_MARKER: &str = "viz-managed-checkout";

pub(super) async fn repository(path: &str) -> Option<PathBuf> {
    let repo = Repository::discover(Path::new(path), &CancellationToken::new())
        .await
        .ok()?;
    Some(repo.identity().common_dir.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Placement {
    pub(super) checkout: Checkout,
    pub(super) created: Option<String>,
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

pub(super) async fn existing(source: &Path, path: &str) -> Result<Placement, Error> {
    let cancel = CancellationToken::new();
    let source_path = projects::directory(source).await?;
    let source = discover(&source_path, &cancel).await?;
    let requested = projects::directory(Path::new(path)).await?;
    let target = discover(&requested, &cancel).await?;
    if target.identity().checkout.as_ref() != Some(&requested)
        || target.identity().common_dir != source.identity().common_dir
    {
        return Err(Error::invalid(
            "not a worktree of this project's repository",
        ));
    }
    let prefix = prefix(&source, &source_path)?;
    let cwd = worktree_cwd(&requested, prefix).await?;
    Ok(Placement {
        checkout: Checkout {
            cwd: projects::path_text(&cwd)?.to_owned(),
            worktree: target
                .identity()
                .linked
                .then(|| projects::path_text(&requested).map(str::to_owned))
                .transpose()?,
        },
        created: None,
    })
}

#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "worktree creation validates placement, branch, and checkout in one sequence"
)]
pub(super) async fn create(
    root: &Path,
    source: &Path,
    base: Option<&str>,
    branch: Option<&str>,
    branch_prefix: Option<&str>,
    title: &str,
) -> Result<Placement, Error> {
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
        branch_prefix,
        names
            .entries
            .iter()
            .filter(|branch| !branch.remote)
            .map(|branch| branch.name.as_str()),
    );
    let path = vacant(&parent, &branch).await?;
    let path_text = projects::path_text(&path)?.to_owned();
    repo.add_worktree_from(&path, &branch, base.unwrap_or("HEAD"), &cancel)
        .await?;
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
            if let Err(rollback) = repo
                .remove_worktree_with(&path, WorktreeRemoval::Discard, &cancel)
                .await
            {
                tracing::warn!(
                    path = %path.display(),
                    error = &rollback as &dyn std::error::Error,
                    "discarding a failed worktree"
                );
            }
            if let Err(rollback) = repo.discard_branch(&branch, &cancel).await {
                tracing::warn!(
                    %branch,
                    error = &rollback as &dyn std::error::Error,
                    "discarding a failed worktree's branch"
                );
            }
            return Err(error);
        }
    };
    Ok(Placement {
        checkout: Checkout {
            cwd,
            worktree: Some(path_text),
        },
        created: Some(branch),
    })
}

async fn worktree_cwd(root: &Path, prefix: &Path) -> Result<PathBuf, Error> {
    let cwd = projects::directory(&root.join(prefix)).await?;
    if !cwd.starts_with(root) {
        return Err(Error::invalid("directory is outside the target worktree"));
    }
    Ok(cwd)
}

async fn vacant(parent: &Path, branch: &str) -> Result<PathBuf, Error> {
    let stem = threads::worktree_stem(branch);
    for suffix in 1.. {
        let path = parent.join(threads::numbered(&stem, suffix));
        match tokio::fs::symlink_metadata(&path).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Err(Error::invalid("no available worktree path"))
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

/// Marks the exact checkout selected for removal so a retry cannot delete a
/// different worktree created later at the same path.
pub(super) async fn prepare_release(path: &str, force: bool) -> Result<String, Error> {
    let cancel = CancellationToken::new();
    let repo = discover(Path::new(path), &cancel).await?;
    if !force {
        repo.require_clean(&cancel).await?;
    }
    let token = uuid::Uuid::new_v4().to_string();
    tokio::fs::write(repo.identity().git_dir.join(RELEASE_MARKER), &token).await?;
    Ok(token)
}

/// Removes the marked instance if it still exists.
pub(super) async fn remove_released(
    root: &Path,
    path: &str,
    token: &str,
    force: bool,
) -> Result<(), Error> {
    match tokio::fs::symlink_metadata(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let cancel = CancellationToken::new();
    let repo = match discover(Path::new(path), &cancel).await {
        Err(Error::Git(viz_git::Error::NotRepository)) => return Ok(()),
        result => result?,
    };
    match tokio::fs::read_to_string(repo.identity().git_dir.join(RELEASE_MARKER)).await {
        Ok(marker) if marker == token => remove(root, path, force).await,
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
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

pub(super) async fn discard(root: &Path, source: &Path, placement: &Placement) {
    let (Some(path), Some(branch)) = (&placement.checkout.worktree, &placement.created) else {
        return;
    };
    let cancel = CancellationToken::new();
    let repo = discover(source, &cancel).await;
    // The branch can be discarded independently: a worktree removal can fail
    // while the branch's own checkout is already gone, and a branch deletion
    // can fail while the worktree directory still needs to go.
    if let Err(error) = remove(root, path, true).await {
        tracing::warn!(
            %path,
            error = &error as &dyn std::error::Error,
            "removing a worktree while rolling back"
        );
    }
    match repo {
        Ok(repo) => {
            if let Err(error) = repo.discard_branch(branch, &cancel).await {
                tracing::warn!(
                    %branch,
                    error = &error as &dyn std::error::Error,
                    "discarding a branch while rolling back"
                );
            }
        }
        Err(error) => tracing::warn!(
            %path,
            error = &error as &dyn std::error::Error,
            "discovering a checked-out repository while rolling back"
        ),
    }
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

    /// Resolves `target` in `project`'s repository, inheriting the project's
    /// default checkout when it is `None`. `source` is the checkout a new
    /// worktree branches from by default, and `title` names its branch.
    pub(super) async fn place(
        &self,
        project: &str,
        source: &Path,
        target: Option<&WorktreeTarget>,
        title: &str,
    ) -> Result<Placement, Error> {
        let owned = project.to_owned();
        let settings = self
            .db
            .read(async move |db| Ok(projects::StoredProject::require(db, &owned).await?.settings))
            .await?;
        match settings.checkout(target) {
            WorktreeTarget::Local => Ok(Placement {
                checkout: Checkout {
                    cwd: project.to_owned(),
                    worktree: None,
                },
                created: None,
            }),
            WorktreeTarget::Existing { path } => existing(source, &path).await,
            WorktreeTarget::New { base, branch } => {
                create(
                    &self.worktrees,
                    source,
                    base.as_deref(),
                    branch.as_deref(),
                    settings.branch_prefix.as_deref(),
                    title,
                )
                .await
            }
        }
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
        let mut by_checkout = std::collections::HashMap::<String, Vec<ThreadId>>::new();
        let mut resolved = std::collections::HashMap::new();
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
        let path_value_6 = path;
        let except_key = except.map(StoredId::stored);
        let user: Option<Vec<u8>> = sqlx::query_scalar!(
            "SELECT id FROM threads
             WHERE (worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0'))
               AND (?2 IS NULL OR id <> ?2)
             LIMIT 1",
            path_value_6,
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
                if !managed(&workspace.worktrees, &path).await {
                    return Err(threads::PlacementRejection::Unmanaged(path).into());
                }
                let unused = path.clone();
                workspace
                    .db
                    .write(async move |tx| {
                        Self::require_unused(tx, &unused, None).await?;
                        reserve_removal(tx, &unused, force).await
                    })
                    .await?;
                let prepared = async {
                    let token = prepare_release(&path, force).await?;
                    let armed_path = path.clone();
                    let armed_token = token.clone();
                    workspace
                        .db
                        .write(async move |tx| arm_removal(tx, &armed_path, &armed_token).await)
                        .await?;
                    Ok::<_, Error>(token)
                }
                .await;
                match prepared {
                    Ok(token) => workspace.finish_removal(&path, &token, force).await,
                    Err(error) => {
                        workspace.clear_removal(&path).await?;
                        Err(error)
                    }
                }
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Moves an idle thread. Its harness stops; the next run starts a new
    /// session in the new directory (see [`threads::SavedSession::handoff`]).
    /// Placement and rebinding run as a tracked job so a new worktree is
    /// either bound or discarded even if the caller stops waiting.
    pub(crate) async fn move_thread(self: &Arc<Self>, args: MoveThread) -> Result<Moved, Error> {
        let thread = args.thread;
        let (binding, title) = self
            .db
            .read(async move |db| {
                let record = StoredThread::require(db, thread).await?;
                runs::require_idle(db, thread).await?;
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
                    .place(&project, Path::new(&source), Some(&args.worktree), &title)
                    .await?;
                if placement.checkout == binding.checkout {
                    return workspace.moved(thread).await;
                }
                let result = workspace.rebind(thread, binding, placement.clone()).await;
                if result.is_err() {
                    discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result?;
                workspace.moved(thread).await
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn rebind(
        self: &Arc<Self>,
        thread: ThreadId,
        before: threads::Binding,
        placement: Placement,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        let (reply, result) = oneshot::channel();
        self.db
            .write(async move |tx| {
                threads::require_thread(tx, thread).await?;
                tx.after(move || {
                    ws.post(
                        thread,
                        ThreadMsg::Rebind {
                            before: Box::new(before),
                            after: placement,
                            reply,
                        },
                    );
                });
                Ok(())
            })
            .await?;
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
        placement: &Placement,
    ) -> Result<(), Error> {
        let dest = placement
            .checkout
            .worktree
            .as_deref()
            .unwrap_or(&placement.checkout.cwd);
        // Placement was resolved before waiting for the session owner.
        tokio::fs::metadata(dest).await?;
        let expected_checkout = before.checkout.clone();
        let next_checkout = placement.checkout.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let current = StoredThread::require(tx, thread).await?.into_binding();
                if current.checkout != expected_checkout {
                    return Err(threads::TitleRejection::Moved.into());
                }
                runs::require_idle(tx, thread).await?;
                if thread_checkout_removing(tx, thread).await? {
                    return Err(viz_git::Error::Busy.into());
                }
                admit_checkout(tx, &next_checkout).await?;
                let prompted = runs::has_history(tx, thread).await?;
                let mut session = current.session;
                session.handoff = threads::handoff(prompted, session.handoff, || Handoff::Moved {
                    from: current.checkout.cwd,
                });
                session.session_id = None;
                let thread_key_2 = thread.stored();
                let next_cwd = next_checkout.cwd;
                let next_worktree = next_checkout.worktree;
                let session_json = super::json(&session)?;
                sqlx::query!(
                    "UPDATE threads SET cwd = ?2, worktree = ?3, setup_failure = NULL,
                        session = ?4
                     WHERE id = ?1",
                    thread_key_2,
                    next_cwd,
                    next_worktree,
                    session_json,
                )
                .execute(&mut **tx)
                .await?;
                tx.after(move || ws.relist(thread));
                Ok(())
            })
            .await
    }

    async fn moved(&self, thread: ThreadId) -> Result<Moved, Error> {
        self.db
            .read(async move |db| {
                let thread = StoredThread::require(db, thread).await?;
                Ok(Moved {
                    worktree: thread.worktree(),
                    cwd: thread.cwd,
                })
            })
            .await
    }
}
