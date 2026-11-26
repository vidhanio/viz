//! Resolve Git requests against thread checkouts and coordinate mutations with
//! runs.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use viz_git::Repository;
use viz_protocol::{
    GitChanges, GitChangesFile, GitChangesRequest, GitFileKind, GitLineStats, GitStatus, ThreadId,
};

use super::{Workspace, store, worker::Workers};
use crate::error::Error;

impl Workspace {
    pub(crate) async fn git_repository(&self, thread: ThreadId) -> Result<Repository, Error> {
        let cwd = self
            .db
            .read(move |conn| store::thread_cwd(conn, thread))
            .await?;
        Ok(Repository::discover(Path::new(&cwd), &self.closing).await?)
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

    /// Claims `root` for `action`, failing with [`viz_git::Error::Busy`] while
    /// another action holds it or, for an exclusive action, while a turn runs
    /// in it. The claim lasts until the returned guard drops.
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

    pub(super) async fn git_changes(
        &self,
        request: GitChangesRequest,
    ) -> Result<GitChanges, Error> {
        let repo = self.git_repository(request.thread).await?;
        Ok(wire_changes(repo.changes(&self.closing).await?))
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
        self.0.lock().expect("checkout reservations poisoned")
    }

    /// Validates a thread's destination synchronously without filesystem I/O.
    /// Stored project, worktree, scratch, and default paths are canonicalized
    /// before entering the SQLite writer.
    pub(super) fn admit_checkout(
        &self,
        checkout: &viz_core::placement::Checkout,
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
        files: diff
            .files
            .into_iter()
            .map(|file| GitChangesFile {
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
            })
            .collect(),
    }
}
