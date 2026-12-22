//! Atomic per-draft JSON files and content-addressed attachment blobs.

use std::{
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

pub(super) fn attachment_digest(data_base64: &str) -> String {
    blake3::hash(data_base64.as_bytes()).to_hex().to_string()
}

pub(super) fn thread_path(root: &Path, key: &ThreadKey) -> PathBuf {
    root.join(format!("thread-{}-{}.json", key.env, key.id))
}

pub(super) fn new_path(root: &Path, env: &EnvId) -> PathBuf {
    root.join(format!("new-{env}.json"))
}

pub(super) fn resolve_attachments(
    blobs: &Path,
    stored: Vec<StoredAttachment>,
) -> Result<ResolvedAttachments, DraftsError> {
    let mut attachments = Vec::with_capacity(stored.len());
    let mut digests = Vec::with_capacity(stored.len());
    for item in stored {
        let blob_path = blobs.join(&item.digest);
        let bytes = fs::read(&blob_path).map_err(|source| DraftsError::Read {
            path: blob_path.clone(),
            source,
        })?;
        let data_base64 = String::from_utf8(bytes).map_err(|error| DraftsError::Blob {
            path: blob_path,
            source: io::Error::new(io::ErrorKind::InvalidData, error),
        })?;
        attachments.push(AttachmentInput {
            name: item.name,
            mime: item.mime,
            data_base64,
        });
        digests.push(item.digest);
    }
    Ok((attachments, digests))
}

pub(super) fn store_attachments(
    blobs: &Path,
    draft: &Draft,
) -> Result<Vec<StoredAttachment>, DraftsError> {
    let mut stored = Vec::with_capacity(draft.attachments.len());
    for (attachment, digest) in draft.attachments.iter().zip(&draft.digests) {
        let blob_path = blobs.join(digest);
        if !blob_path.exists() {
            fs::create_dir_all(blobs).map_err(|source| DraftsError::Save {
                path: blob_path.clone(),
                source,
            })?;
            let mut temp = NamedTempFile::new_in(blobs).map_err(|source| DraftsError::Save {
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

pub(super) fn remove_draft(path: &Path) -> Result<(), DraftsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DraftsError::Save {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Older clients and existing tests read the single dashboard fixture; keep a
/// text-only mirror updated atomically while per-draft files stay
/// authoritative.
pub(super) fn write_compatibility_mirror(
    client_dir: &Path,
    drafts: &super::Drafts,
) -> Result<(), DraftsError> {
    #[derive(Serialize)]
    struct TextDraft<'a> {
        text: &'a str,
    }
    #[derive(Serialize)]
    struct Mirror<'a> {
        drafts: Vec<TextDraft<'a>>,
    }
    let drafts = drafts
        .drafts
        .values()
        .chain(drafts.new_drafts.values())
        .map(|draft| TextDraft { text: draft.text() })
        .collect();
    let bytes = serde_json::to_vec_pretty(&Mirror { drafts }).map_err(DraftsError::Encode)?;
    let path = client_dir.join("drafts.json");
    fs::create_dir_all(client_dir).map_err(|source| DraftsError::Save {
        path: path.clone(),
        source,
    })?;
    let mut temp = NamedTempFile::new_in(client_dir).map_err(|source| DraftsError::Save {
        path: path.clone(),
        source,
    })?;
    temp.write_all(&bytes).map_err(|source| DraftsError::Save {
        path: path.clone(),
        source,
    })?;
    temp.persist(&path).map_err(|error| DraftsError::Save {
        path,
        source: error.error,
    })?;
    Ok(())
}
