//! Atomic per-draft JSON files and per-draft attachment blobs.
//!
//! Each draft owns its blob directory (`<draft stem>.blobs/<digest>`), so two
//! drafts sharing a payload never race deletion when one is cleared.

use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use viz_client::ThreadKey;
use viz_config::EnvId;
use viz_protocol::AttachmentInput;

use super::{Draft, DraftsError};

pub(super) type ResolvedAttachments = (Vec<AttachmentInput>, Vec<String>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredAttachment {
    pub(super) name: String,
    pub(super) mime: String,
    pub(super) digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum StoredDraft {
    Thread {
        key: ThreadKey,
        text: String,
        #[serde(default)]
        attachments: Vec<StoredAttachment>,
        revision: u64,
    },
    New {
        env: EnvId,
        text: String,
        #[serde(default)]
        attachments: Vec<StoredAttachment>,
        revision: u64,
    },
}

impl StoredDraft {
    pub(super) fn attachments(&self) -> &[StoredAttachment] {
        match self {
            Self::Thread { attachments, .. } | Self::New { attachments, .. } => attachments,
        }
    }
}

pub(super) fn attachment_digest(data_base64: &str) -> String {
    blake3::hash(data_base64.as_bytes()).to_hex().to_string()
}

pub(super) fn thread_path(root: &Path, key: &ThreadKey) -> PathBuf {
    root.join(format!("thread-{}-{}.json", key.env, key.id))
}

pub(super) fn new_path(root: &Path, env: &EnvId) -> PathBuf {
    root.join(format!("new-{env}.json"))
}

fn blob_dir(draft_file: &Path) -> PathBuf {
    draft_file.with_extension("blobs")
}

pub(super) fn resolve_attachments(
    draft_file: &Path,
    stored: Vec<StoredAttachment>,
) -> ResolvedAttachments {
    let blobs = blob_dir(draft_file);
    let mut attachments = Vec::with_capacity(stored.len());
    let mut digests = Vec::with_capacity(stored.len());
    for item in stored {
        let blob_path = blobs.join(&item.digest);
        let Ok(bytes) = fs::read(&blob_path) else {
            continue;
        };
        let Ok(data_base64) = String::from_utf8(bytes) else {
            continue;
        };
        if attachment_digest(&data_base64) != item.digest {
            continue;
        }
        attachments.push(AttachmentInput {
            name: item.name,
            mime: item.mime,
            data_base64,
        });
        digests.push(item.digest);
    }
    (attachments, digests)
}

pub(super) fn write_attachments(
    draft_file: &Path,
    draft: &Draft,
) -> Result<Vec<StoredAttachment>, DraftsError> {
    let blobs = blob_dir(draft_file);
    let mut stored = Vec::with_capacity(draft.attachments.len());
    for (attachment, digest) in draft.attachments.iter().zip(&draft.digests) {
        let blob_path = blobs.join(digest);
        if !blob_path.exists() {
            fs::create_dir_all(&blobs).map_err(|source| DraftsError::Save {
                path: blob_path.clone(),
                source,
            })?;
            let mut temp = NamedTempFile::new_in(&blobs).map_err(|source| DraftsError::Save {
                path: blob_path.clone(),
                source,
            })?;
            temp.write_all(attachment.data_base64.as_bytes())
                .map_err(|source| DraftsError::Save {
                    path: blob_path.clone(),
                    source,
                })?;
            match temp.persist_noclobber(&blob_path) {
                Ok(_) => {}
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(DraftsError::Save {
                        path: blob_path,
                        source: error.error,
                    });
                }
            }
        }
        stored.push(StoredAttachment {
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            digest: digest.clone(),
        });
    }
    Ok(stored)
}

pub(super) fn prune_attachments(
    draft_file: &Path,
    stored: &[StoredAttachment],
) -> Result<(), DraftsError> {
    let blobs = blob_dir(draft_file);
    prune_blobs(&blobs, stored)?;
    if stored.is_empty() {
        match fs::remove_dir_all(&blobs) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DraftsError::Save {
                    path: blobs,
                    source,
                });
            }
        }
    }
    Ok(())
}

fn prune_blobs(blobs: &Path, stored: &[StoredAttachment]) -> Result<(), DraftsError> {
    let keep: BTreeSet<&str> = stored.iter().map(|item| item.digest.as_str()).collect();
    let entries = match fs::read_dir(blobs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(DraftsError::Save {
                path: blobs.to_owned(),
                source,
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|source| DraftsError::Save {
            path: blobs.to_owned(),
            source,
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let is_digest = name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !is_digest || keep.contains(name) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DraftsError::Save { path, source });
            }
        }
    }
    Ok(())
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
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(DraftsError::Save {
                path: draft_file.to_owned(),
                source,
            });
        }
    }
    let blobs = blob_dir(draft_file);
    match fs::remove_dir_all(&blobs) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DraftsError::Save {
            path: blobs,
            source,
        }),
    }
}
