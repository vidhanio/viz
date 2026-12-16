//! Per-thread composer drafts autosaved under `$STATE/client/drafts/`.
//! Same-thread saves are last-writer-wins, including a save that races a
//! submitted prompt's compare/delete clear.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;
use tokio::task::spawn_blocking;
use viz_config::StateRoot;
use viz_protocol::ThreadId;

const DRAFTS_DIR: &str = "drafts";

/// Failure reading, saving, or deleting a draft file.
#[derive(Debug, thiserror::Error)]
pub enum DraftsError {
    #[error("reading draft {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("saving draft {path}")]
    Save {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("removing draft {path}")]
    Remove {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("draft task failed")]
    Task(#[source] tokio::task::JoinError),
}

impl DraftsError {
    fn read(path: &Path, source: io::Error) -> Self {
        Self::Read {
            path: path.to_owned(),
            source,
        }
    }

    fn save(path: &Path, source: io::Error) -> Self {
        Self::Save {
            path: path.to_owned(),
            source,
        }
    }

    fn remove(path: &Path, source: io::Error) -> Self {
        Self::Remove {
            path: path.to_owned(),
            source,
        }
    }
}

/// Handle for one drafts directory; one file per thread, never cloned.
#[derive(Debug)]
pub struct Drafts {
    directory: PathBuf,
}

impl Drafts {
    /// Directory of per-thread draft files for `state`.
    #[must_use]
    pub fn path_for(state: &StateRoot) -> PathBuf {
        state.client().join(DRAFTS_DIR)
    }

    /// Opens the shared drafts directory for `state`.
    #[must_use]
    pub fn load(state: &StateRoot) -> Self {
        Self::open(Self::path_for(state))
    }

    /// Opens drafts stored under `directory`.
    #[must_use]
    pub fn open(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Directory holding the per-thread draft files.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// File path for `thread`.
    #[must_use]
    pub fn path(&self, thread: &ThreadId) -> PathBuf {
        self.directory.join(format!("{thread}.md"))
    }

    /// Draft text for `thread`, if its file exists.
    /// # Errors
    /// Returns [`DraftsError`] if the file cannot be read.
    pub async fn get(&self, thread: &ThreadId) -> Result<Option<String>, DraftsError> {
        let path = self.path(thread);
        run(move || match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DraftsError::read(&path, source)),
        })
        .await
    }

    /// Saves `thread`'s draft atomically; empty text removes it.
    /// # Errors
    /// Returns [`DraftsError`] if the file cannot be written or removed.
    pub async fn set(&self, thread: &ThreadId, text: impl Into<String>) -> Result<(), DraftsError> {
        let text = text.into();
        if text.is_empty() {
            return self.remove(thread).await;
        }
        let directory = self.directory.clone();
        let path = self.path(thread);
        run(move || {
            fs::create_dir_all(&directory).map_err(|source| DraftsError::save(&path, source))?;
            let mut file = NamedTempFile::new_in(&directory)
                .map_err(|source| DraftsError::save(&path, source))?;
            file.as_file_mut()
                .write_all(text.as_bytes())
                .map_err(|source| DraftsError::save(&path, source))?;
            file.persist(&path)
                .map_err(|error| DraftsError::save(&path, error.error))?;
            Ok(())
        })
        .await
    }

    /// Deletes `thread`'s draft file, if present.
    /// # Errors
    /// Returns [`DraftsError`] if the file exists and cannot be removed.
    pub async fn remove(&self, thread: &ThreadId) -> Result<(), DraftsError> {
        let path = self.path(thread);
        run(move || remove_file(&path)).await
    }

    /// Deletes `thread`'s draft only if it still equals `expected`
    /// (last-writer-wins on races).
    pub(crate) async fn clear_if_matches(
        &self,
        thread: &ThreadId,
        expected: &str,
    ) -> Result<(), DraftsError> {
        let path = self.path(thread);
        let expected = expected.to_owned();
        run(move || match fs::read_to_string(&path) {
            Ok(text) if text == expected => remove_file(&path),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(DraftsError::read(&path, source)),
        })
        .await
    }
}

async fn run<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DraftsError> + Send + 'static,
) -> Result<T, DraftsError> {
    spawn_blocking(work).await.map_err(DraftsError::Task)?
}

fn remove_file(path: &Path) -> Result<(), DraftsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DraftsError::remove(path, source)),
    }
}
