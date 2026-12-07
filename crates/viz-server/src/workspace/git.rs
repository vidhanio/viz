//! Resolve Git requests against thread checkouts and coordinate mutations with
//! runs.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{Event, EventKind, RecursiveMode, Watcher as _, event::RemoveKind};
use sqlx::SqliteConnection;
use tokio::sync::Notify;
use viz_git::Repository;
use viz_protocol::{
    GitChanges, GitChangesFile, GitDiff, GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind,
    GitHunk, GitLineStats, GitStatus, ThreadId, limits,
};

use super::{Workspace, projects, store, worktree};
use crate::{
    error::Error,
    workspace::{StoredId, decisions::placement::Checkout},
};

/// Seeds new checkout rows before their project and thread changes are
/// projected.
pub(super) async fn sync_checkout_paths(db: &mut SqliteConnection) -> Result<(), Error> {
    sqlx::query("DELETE FROM checkouts WHERE path NOT IN (SELECT path FROM checkout_paths)")
        .execute(&mut *db)
        .await?;
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM checkout_paths WHERE path NOT IN (SELECT path FROM checkouts)",
    )
    .fetch_all(&mut *db)
    .await?;
    observe(db, &paths).await
}

async fn observe(db: &mut SqliteConnection, paths: &[String]) -> Result<(), Error> {
    for path in paths {
        let head = viz_git::fast_head_branch(Path::new(path));
        let __sqlx_arg12_0 = path;
        let __sqlx_arg12_1 = head.is_some();
        let __sqlx_arg12_2 = head.flatten();
        sqlx::query!(
            "INSERT INTO checkouts (path, is_git, branch) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET is_git = excluded.is_git, branch = excluded.branch
             WHERE checkouts.is_git IS NOT excluded.is_git
                OR checkouts.branch IS NOT excluded.branch",
            __sqlx_arg12_0,
            __sqlx_arg12_1,
            __sqlx_arg12_2,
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
    Ok(sqlx::query_scalar("SELECT path FROM checkout_paths")
        .fetch_all(db)
        .await?)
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
    pub(super) async fn git_diff(&self, thread: ThreadId) -> Result<GitDiff, Error> {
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
            .read(async move |db| store::thread_cwd(db, thread).await)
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
                sqlx::query("DELETE FROM worktree_removals WHERE path = ?1")
                    .bind(&path)
                    .execute(&mut **tx)
                    .await?;
                let __sqlx_arg13_0 = path;
                let rows = sqlx::query!(
                    "SELECT id FROM threads
                     WHERE worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0')",
                    __sqlx_arg13_0,
                )
                .fetch_all(&mut **tx)
                .await?;
                let mut threads = Vec::with_capacity(rows.len());
                for row in rows {
                    threads.push(ThreadId::from_stored(&row.id)?);
                }
                tx.after(move || {
                    for thread in threads {
                        super::worker::wake(&supervisor, thread);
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
        let result = worktree::remove_released(&self.worktrees, path, token, force).await;
        self.clear_removal(path).await?;
        result
    }

    /// Startup resolves every intent before queued turns can be claimed. An
    /// unarmed intent never authorized removal of a marked checkout.
    pub(super) async fn recover_worktree_removals(&self) -> Result<(), Error> {
        let intents: Vec<(String, Option<String>, bool)> = self
            .db
            .read(async |db| {
                let rows = sqlx::query!("SELECT path, token, force FROM worktree_removals",)
                    .fetch_all(&mut *db)
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| (row.path, row.token, row.force != 0))
                    .collect())
            })
            .await?;
        for (path, token, force) in intents {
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
                        Error::Placement(
                            crate::workspace::decisions::placement::Rejection::InUse { .. }
                        )
                    ) {
                        return Err(error);
                    }
                } else if let Err(error) =
                    worktree::remove_released(&self.worktrees, &path, &token, force).await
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
    let __sqlx_arg14_0 = path;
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
        __sqlx_arg14_0,
    )
    .fetch_one(&mut *db)
    .await?;
    if busy != 0 {
        return Err(viz_git::Error::Busy.into());
    }
    let __sqlx_arg15_0 = path;
    let __sqlx_arg15_1 = force;
    sqlx::query!(
        "INSERT INTO worktree_removals (path, force) VALUES (?1, ?2)",
        __sqlx_arg15_0,
        __sqlx_arg15_1,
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
    let __sqlx_arg16_0 = path;
    let __sqlx_arg16_1 = token;
    sqlx::query!(
        "UPDATE worktree_removals SET token = ?2 WHERE path = ?1",
        __sqlx_arg16_0,
        __sqlx_arg16_1,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub(super) async fn thread_checkout_removing(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let __sqlx_arg17_0 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
            SELECT 1 FROM threads AS t JOIN worktree_removals AS r
            WHERE t.id = ?1 AND (
                t.worktree = r.path OR t.cwd = r.path
                OR (t.cwd >= r.path || '/' AND t.cwd < r.path || '0')
            )
        ) != 0",
        __sqlx_arg17_0,
    )
    .fetch_one(&mut *db)
    .await?
        != 0)
}

pub(super) async fn admit_checkout(
    db: &mut SqliteConnection,
    checkout: &Checkout,
) -> Result<(), Error> {
    let __sqlx_arg18_0 = checkout.cwd.clone();
    let __sqlx_arg18_1 = checkout.worktree.clone();
    let removing = sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM worktree_removals AS r
         WHERE ?2 = r.path OR ?1 = r.path
           OR (?1 >= r.path || '/' AND ?1 < r.path || '0')) != 0",
        __sqlx_arg18_0,
        __sqlx_arg18_1,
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
