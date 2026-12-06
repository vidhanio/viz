//! Resolve Git requests against thread checkouts and coordinate mutations with
//! runs.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{Event, EventKind, RecursiveMode, Watcher as _, event::RemoveKind};
use rusqlite::{Connection, params};
use tokio::sync::Notify;
use viz_git::Repository;
use viz_protocol::{
    GitChanges, GitChangesFile, GitDiff, GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind,
    GitHunk, GitLineStats, GitStatus, ThreadId, limits,
};

use super::{Workspace, store, worktree};
use crate::{error::Error, workspace::decisions::placement::Checkout};

/// Seeds new checkout rows before their project and thread changes are
/// projected.
pub(super) fn sync_checkout_paths(db: &Connection) -> Result<(), Error> {
    db.execute(
        "DELETE FROM checkouts WHERE path NOT IN (SELECT path FROM checkout_paths)",
        [],
    )?;
    let paths = db
        .prepare_cached(
            "SELECT path FROM checkout_paths WHERE path NOT IN (SELECT path FROM checkouts)",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    observe(db, &paths)
}

fn observe(db: &Connection, paths: &[String]) -> Result<(), Error> {
    let mut save = db.prepare_cached(
        "INSERT INTO checkouts (path, is_git, branch) VALUES (?1, ?2, ?3)
         ON CONFLICT(path) DO UPDATE SET is_git = excluded.is_git, branch = excluded.branch
         WHERE checkouts.is_git IS NOT excluded.is_git OR checkouts.branch IS NOT excluded.branch",
    )?;
    for path in paths {
        let head = viz_git::fast_head_branch(Path::new(path));
        save.execute(params![path, head.is_some(), head.flatten()])?;
    }
    Ok(())
}

pub(super) fn refresh_checkouts(db: &Connection) -> Result<(), Error> {
    sync_checkout_paths(db)?;
    let paths = checkout_paths(db)?;
    observe(db, &paths)
}

fn checkout_paths(db: &Connection) -> Result<Vec<String>, Error> {
    Ok(db
        .prepare_cached("SELECT path FROM checkout_paths")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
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
                let paths = self.db.read(checkout_paths).await?;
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
                self.db.write(|tx| refresh_checkouts(tx)).await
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
            .read(move |db| store::thread_cwd(db, thread))
            .await?;
        let repo = Repository::discover(Path::new(&cwd), &self.closing).await?;
        Ok((cwd, repo))
    }

    pub(crate) async fn git_status(&self, repo: &Repository) -> Result<GitStatus, Error> {
        let checkout = checkout_path(repo)?;
        let (branch, changes) =
            tokio::try_join!(
            repo.branch(&self.closing),
            repo.changes(limits::GIT_DIFF_BYTES, &self.closing),
        )?;
        Ok(GitStatus {
            checkout: store::path_text(checkout)?.to_owned(),
            branch,
            changes: wire_changes(changes),
        })
    }

    /// Clears a finished or unarmed removal and wakes the threads it excluded.
    pub(super) async fn clear_removal(&self, path: &str) -> Result<(), Error> {
        let path = path.to_owned();
        let supervisor = self.supervisor.clone();
        self.db
            .write(move |tx| {
                tx.execute("DELETE FROM worktree_removals WHERE path = ?1", [&path])?;
                let threads = tx
                    .prepare_cached(
                        "SELECT id FROM threads
                 WHERE worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0')",
                    )?
                    .query_map([path], |row| row.get::<_, ThreadId>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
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
        let intents = self
            .db
            .read(|db| {
                Ok(db
                    .prepare("SELECT path, token, force FROM worktree_removals")?
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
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
                        move |db| Self::require_unused(db, &path, None)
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
pub(super) fn reserve_removal(db: &Connection, path: &str, force: bool) -> Result<(), Error> {
    let busy = db.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM worktree_removals AS r
            WHERE r.path = ?1 OR (r.path >= ?1 || '/' AND r.path < ?1 || '0')
               OR (?1 >= r.path || '/' AND ?1 < r.path || '0')
         ) OR EXISTS (
            SELECT 1 FROM runs JOIN threads ON threads.id = runs.thread
            WHERE runs.status = 'running'
              AND (worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0'))
         )",
        [path],
        |row| row.get::<_, bool>(0),
    )?;
    if busy {
        return Err(viz_git::Error::Busy.into());
    }
    db.execute(
        "INSERT INTO worktree_removals (path, force) VALUES (?1, ?2)",
        params![path, force],
    )?;
    Ok(())
}

pub(super) fn arm_removal(db: &Connection, path: &str, token: &str) -> Result<(), Error> {
    db.execute(
        "UPDATE worktree_removals SET token = ?2 WHERE path = ?1",
        params![path, token],
    )?;
    Ok(())
}

pub(super) fn thread_checkout_removing(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db.prepare_cached(
        "SELECT EXISTS (
            SELECT 1 FROM threads AS t JOIN worktree_removals AS r
            WHERE t.id = ?1 AND (
                t.worktree = r.path OR t.cwd = r.path OR (t.cwd >= r.path || '/' AND t.cwd < r.path || '0')
            )
        )",
    )?.query_row([thread], |row| row.get(0))?)
}

pub(super) fn admit_checkout(db: &Connection, checkout: &Checkout) -> Result<(), Error> {
    let removing = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM worktree_removals AS r
         WHERE ?2 = r.path OR ?1 = r.path OR (?1 >= r.path || '/' AND ?1 < r.path || '0'))",
        )?
        .query_row(params![checkout.cwd, checkout.worktree], |row| {
            row.get::<_, bool>(0)
        })?;
    if removing {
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
