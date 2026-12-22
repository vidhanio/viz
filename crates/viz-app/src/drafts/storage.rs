//! Atomic per-draft text JSON files.
//!
//! Each target owns one JSON file under the client state directory, named
//! after its `(EnvId, ThreadId)` or `(EnvId, New)` identity. Attachments stay
//! in memory until sent or cleared and are never persisted.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use viz_client::ThreadKey;
use viz_config::EnvId;

use super::{DraftTarget, DraftsError};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum StoredDraft {
    Thread {
        key: ThreadKey,
        text: String,
        revision: u64,
    },
    New {
        env: EnvId,
        text: String,
        revision: u64,
    },
}

impl StoredDraft {
    pub(super) const fn thread(key: ThreadKey, text: String, revision: u64) -> Self {
        Self::Thread {
            key,
            text,
            revision,
        }
    }

    pub(super) const fn new(env: EnvId, text: String, revision: u64) -> Self {
        Self::New {
            env,
            text,
            revision,
        }
    }

    pub(super) fn into_parts(self) -> (DraftTarget, String, u64) {
        match self {
            Self::Thread {
                key,
                text,
                revision,
            } => (DraftTarget::Thread(key), text, revision),
            Self::New {
                env,
                text,
                revision,
            } => (DraftTarget::New(env), text, revision),
        }
    }
}

pub(super) fn draft_path(root: &Path, target: &DraftTarget) -> PathBuf {
    match target {
        DraftTarget::Thread(key) => root.join(format!("thread-{}-{}.json", key.env, key.id)),
        DraftTarget::New(env) => root.join(format!("new-{env}.json")),
    }
}

pub(super) fn write_draft(path: &Path, stored: &StoredDraft) -> Result<(), DraftsError> {
    let bytes = serde_json::to_vec_pretty(stored).map_err(DraftsError::Encode)?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory).map_err(|source| DraftsError::Save {
        path: path.to_owned(),
        source,
    })?;
    let mut temp = NamedTempFile::new_in(directory).map_err(|source| DraftsError::Save {
        path: path.to_owned(),
        source,
    })?;
    temp.write_all(&bytes).map_err(|source| DraftsError::Save {
        path: path.to_owned(),
        source,
    })?;
    temp.persist(path).map_err(|error| DraftsError::Save {
        path: path.to_owned(),
        source: error.error,
    })?;
    Ok(())
}

pub(super) fn remove_draft(draft_file: &Path) -> Result<(), DraftsError> {
    match fs::remove_file(draft_file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DraftsError::Save {
            path: draft_file.to_owned(),
            source,
        }),
    }
}
