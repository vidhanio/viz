//! Exclusive ownership of an environment's state directory.
//!
//! Reconciliation deletes every managed file the database does not name, so
//! it is only safe against the database those files belong to. Three things
//! make that hold:
//!
//! - One process owns a state directory: [`StateDir::claim`] takes a
//!   non-blocking exclusive lock on `.lock` and fails if another server holds
//!   it, since a second process could run workspace effects independently.
//! - A database is only created in a directory with no managed files. A missing
//!   `workspace.sqlite3` next to blobs, attachments, or scratch folders is a
//!   restore gone wrong or an unmounted volume, and is refused rather than
//!   replaced by an empty database that would authorize deleting them.
//! - [`DbIdentity`] records the file the server opened. Destructive sweeps
//!   check it first, so a database replaced or hidden by a late mount stops
//!   cleanup instead of steering it.

use std::{
    fs::{File, TryLockError},
    io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

/// The database file inside a state directory.
const DATABASE: &str = "workspace.sqlite3";

/// Folders whose contents the database owns and reconciliation deletes.
const MANAGED: [&str; 3] = ["blobs/sha256", "attachments", "scratch"];

/// Why a state directory cannot be claimed.
#[derive(Debug, thiserror::Error)]
pub enum StateDirError {
    #[error("opening {path}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("another viz server is using {0}; stop it before starting this one")]
    Busy(PathBuf),
    #[error("locking {path}")]
    Lock {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("checking {path}")]
    Check {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "{database} is missing but {managed} still holds files; refusing to create an empty \
         database that would delete them. Restore the database, or move the directory aside \
         to start over."
    )]
    MissingDatabase { database: PathBuf, managed: PathBuf },
}

/// A claimed state directory. Dropping it releases the lock.
#[derive(Debug)]
pub(super) struct StateDir {
    _lock: File,
    database: PathBuf,
    /// The database did not exist before this process created it.
    fresh: bool,
}

impl StateDir {
    /// Locks `dir` for this process and decides whether its database may be
    /// opened or created.
    ///
    /// # Errors
    /// Fails if another process holds the directory, or if the database is
    /// missing while managed files remain.
    pub(super) fn claim(dir: &Path) -> Result<Self, StateDirError> {
        let path = dir.join(".lock");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| StateDirError::Open {
                path: path.clone(),
                source,
            })?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StateDirError::Busy(dir.to_owned())),
            Err(TryLockError::Error(source)) => return Err(StateDirError::Lock { path, source }),
        }
        let database = dir.join(DATABASE);
        let fresh = !database
            .try_exists()
            .map_err(|source| StateDirError::Check {
                path: database.clone(),
                source,
            })?;
        if fresh && let Some(managed) = MANAGED.iter().find(|name| has_entries(&dir.join(name))) {
            return Err(StateDirError::MissingDatabase {
                database,
                managed: dir.join(managed),
            });
        }
        Ok(Self {
            _lock: lock,
            database,
            fresh,
        })
    }

    pub(super) fn database(&self) -> &Path {
        &self.database
    }

    /// Whether this process created the database, so nothing on disk can
    /// belong to it yet.
    pub(super) const fn is_fresh(&self) -> bool {
        self.fresh
    }
}

/// The inode of the database file the server opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DbIdentity {
    dev: u64,
    ino: u64,
}

impl DbIdentity {
    pub(super) fn of(path: &Path) -> io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }

    /// Whether `path` still names this database. Anything else, including an
    /// error, means destructive cleanup must not run.
    pub(super) fn matches(self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|now| now == self)
    }
}

fn has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_a_second_claim() {
        let dir = tempfile::tempdir().unwrap();
        let _first = StateDir::claim(dir.path()).unwrap();
        let second = StateDir::claim(dir.path()).unwrap_err();
        assert!(
            second.to_string().contains("another viz server"),
            "{second}"
        );
    }

    #[test]
    fn refuses_to_replace_a_missing_database_beside_managed_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("blobs/sha256/ab")).unwrap();
        let error = StateDir::claim(dir.path()).unwrap_err();
        assert!(error.to_string().contains("refusing"), "{error}");
    }

    #[test]
    fn creates_in_an_empty_directory_and_reopens_an_existing_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("blobs/sha256")).unwrap();
        let first = StateDir::claim(dir.path()).unwrap();
        assert!(first.is_fresh());
        std::fs::write(first.database(), b"").unwrap();
        drop(first);
        std::fs::create_dir_all(dir.path().join("attachments/thr")).unwrap();
        let again = StateDir::claim(dir.path()).unwrap();
        assert!(!again.is_fresh());
    }

    #[test]
    fn identity_notices_a_replaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DATABASE);
        std::fs::write(&path, b"a").unwrap();
        let identity = DbIdentity::of(&path).unwrap();
        assert!(identity.matches(&path));
        // Keep the old inode alive so the replacement cannot reuse it.
        std::fs::rename(&path, dir.path().join("old")).unwrap();
        std::fs::write(&path, b"b").unwrap();
        assert!(!identity.matches(&path));
        std::fs::remove_file(&path).unwrap();
        assert!(!identity.matches(&path));
    }
}
