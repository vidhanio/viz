//! Resolve Git requests against thread checkouts and coordinate mutations with
//! runs.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use viz_git::Repository;
use viz_protocol::{
    GitChanges, GitChangesFile, GitDiff, GitDiffContent, GitDiffLineKind, GitFileDiff, GitFileKind,
    GitHunk, GitLineStats, GitStatus, ThreadId, limits,
};

use super::{Workspace, store, worker::Workers};
use crate::error::Error;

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
            tokio::try_join!(repo.branch(&self.closing), repo.changes(&self.closing),)?;
        Ok(GitStatus {
            checkout: store::path_text(checkout)?.to_owned(),
            branch,
            changes: wire_changes(changes),
        })
    }

    /// Reserves the checkout for a Git operation until the guard drops.
    /// Returns [`viz_git::Error::Busy`] if a reservation or turn occupies it.
    pub(super) fn reserve(&self, root: &Path) -> Result<Reservation, Error> {
        self.reservations.reserve(&self.workers, root)
    }

    /// The checkout root a thread's turns occupy, if it runs in a repository.
    pub(super) async fn turn_root(&self, thread: ThreadId) -> Result<Option<PathBuf>, Error> {
        match self.git_repository(thread).await {
            Ok(repo) => Ok(repo.identity().checkout.clone()),
            Err(Error::Git(viz_git::Error::NotRepository) | Error::NoThread(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Exclusive operations on checkouts and the turns running in them.
///
/// Worktree removal excludes turns in that checkout until its guard drops.
#[derive(Default)]
pub(super) struct Reservations(std::sync::Mutex<Held>);

#[derive(Default)]
pub(super) struct Held {
    removals: HashSet<PathBuf>,
    /// Turns under way per checkout root.
    turns: HashMap<PathBuf, usize>,
}

impl Reservations {
    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0.lock().expect("workspace lock poisoned")
    }

    /// Validates a thread's destination synchronously without filesystem I/O.
    /// Stored project, worktree, scratch, and default paths are canonicalized
    /// before entering the SQLite writer.
    pub(super) fn admit_checkout(
        &self,
        checkout: &crate::workspace::decisions::placement::Checkout,
    ) -> Result<(), Error> {
        let path = Path::new(checkout.worktree.as_deref().unwrap_or(&checkout.cwd));
        if self.removing(path) {
            return Err(viz_git::Error::Busy.into());
        }
        Ok(())
    }

    /// Whether `path` lies in a worktree being removed.
    pub(super) fn removing(&self, path: &Path) -> bool {
        self.lock().excludes(path)
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        workers: &Arc<Workers>,
        root: &Path,
    ) -> Result<Reservation, Error> {
        let mut held = self.lock();
        let busy = held
            .removals
            .iter()
            .any(|other| root.starts_with(other) || other.starts_with(root))
            || held.turns.keys().any(|turn| turn.starts_with(root));
        if busy {
            return Err(viz_git::Error::Busy.into());
        }
        held.removals.insert(root.to_owned());
        drop(held);
        Ok(Reservation {
            reservations: Arc::clone(self),
            workers: Arc::clone(workers),
            root: root.to_owned(),
        })
    }

    pub(super) fn occupy(self: &Arc<Self>, root: Option<&Path>) -> Option<Occupancy> {
        let Some(root) = root else {
            return Some(Occupancy {
                reservations: Arc::clone(self),
                root: None,
            });
        };
        let mut held = self.lock();
        if held.excludes(root) {
            return None;
        }
        *held.turns.entry(root.to_owned()).or_default() += 1;
        drop(held);
        Some(Occupancy {
            reservations: Arc::clone(self),
            root: Some(root.to_owned()),
        })
    }
}

impl Held {
    fn excludes(&self, root: &Path) -> bool {
        self.removals.iter().any(|held| root.starts_with(held))
    }
}

/// Holds a checkout for an action until dropped.
pub(super) struct Reservation {
    reservations: Arc<Reservations>,
    workers: Arc<Workers>,
    root: PathBuf,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.reservations.lock().removals.remove(&self.root);
        self.workers.wake_all();
    }
}

/// A turn's hold on its checkout root until dropped.
pub(super) struct Occupancy {
    reservations: Arc<Reservations>,
    root: Option<PathBuf>,
}

impl Drop for Occupancy {
    fn drop(&mut self) {
        let Some(root) = &self.root else {
            return;
        };
        let mut held = self.reservations.lock();
        if let Some(count) = held.turns.get_mut(root) {
            *count -= 1;
            if *count == 0 {
                held.turns.remove(root);
            }
        }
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
