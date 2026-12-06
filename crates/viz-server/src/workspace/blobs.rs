//! Content-addressed on-disk blob storage
//! (`$STATE/<env>/blobs/sha256/ab/<hex>`) with atomic private writes, streamed
//! disk uploads, and non-hardlinked read-only harness materialization.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use bytes::Bytes;
use rusqlite::{Connection, params};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::{
    attachments,
    db::Database,
    files::{FileError, RegularFile, ensure_private_dir, sync_dir},
    store,
};
use crate::error::Error;

/// Content-addressed files whose publication and collection share SQLite's
/// writer.
#[derive(Debug, Clone)]
pub(crate) struct BlobStore {
    root: PathBuf,
    db: Arc<Database>,
}

/// A published blob waiting for its referencing transaction.
#[derive(Debug)]
pub(super) struct StagedBlob {
    pub(super) id: String,
    pub(super) size: u64,
    stage: String,
}

impl StagedBlob {
    pub(super) fn adopt(&self, db: &Connection, mime: &str) -> Result<(), Error> {
        if db.execute("DELETE FROM blob_stages WHERE id = ?1", [&self.stage])? == 0 {
            return Err(Error::unavailable("blob stage expired"));
        }
        attachments::record_blob(db, &self.id, self.size, mime, store::now())
    }
}

/// Active content-plane upload streamed directly to a private temporary file on
/// disk while hashing incrementally, avoiding 20 MiB per-upload RAM buffers.
#[derive(Debug)]
pub(crate) struct StagedUpload {
    stage: String,
    temp_path: Option<PathBuf>,
    file: Option<tokio::fs::File>,
    hasher: Sha256,
    written: u64,
}

impl Drop for StagedUpload {
    fn drop(&mut self) {
        self.file.take();
        if let Some(path) = self.temp_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl StagedUpload {
    /// Appends one contiguous chunk at `offset` directly to disk and advances
    /// the incremental SHA-256 digest.
    pub(crate) async fn append(&mut self, offset: u64, payload: Bytes) -> Result<u64, Error> {
        use tokio::io::AsyncWriteExt as _;

        if offset != self.written {
            return Err(Error::invalid("out-of-order upload chunk offset"));
        }
        let next = self
            .written
            .checked_add(payload.len() as u64)
            .filter(|&size| size <= viz_protocol::limits::ATTACHMENT_TOTAL_BYTES as u64)
            .ok_or_else(|| Error::invalid("attachment exceeds 20 MiB limit"))?;
        let file = self.file.as_mut().expect("open upload");
        file.write_all(&payload)
            .await
            .map_err(Error::storage("writing an upload chunk"))?;
        self.hasher.update(&payload);
        self.written = next;
        Ok(next)
    }

    /// Flushes the staged file and computes its digest before publication.
    async fn finish(mut self, expected_size: u64) -> Result<(String, Self), Error> {
        use tokio::io::AsyncWriteExt as _;

        if self.written != expected_size {
            return Err(Error::invalid("upload size does not match expected size"));
        }
        let mut file = self.file.take().expect("open upload");
        file.flush()
            .await
            .map_err(Error::storage("flushing an upload"))?;
        file.sync_all()
            .await
            .map_err(Error::storage("syncing an upload"))?;
        drop(file);
        let blob_id = hex::encode(self.hasher.finalize_reset());
        Ok((blob_id, self))
    }
}

/// Computes the canonical lowercase 64-character SHA-256 hex digest of `bytes`.
#[must_use]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Maps a validated SHA-256 hex digest to its `sha256/<ab>/<hex>` path inside
/// `root`.
pub(crate) fn blob_path(root: &Path, blob_id: &str) -> Result<PathBuf, Error> {
    if !viz_protocol::BlobDigest::is_valid(blob_id) {
        return Err(Error::invalid("invalid blob identifier"));
    }
    Ok(root.join("sha256").join(&blob_id[..2]).join(blob_id))
}

impl BlobStore {
    /// Opens or creates the private (`0700`) blob root under `workspace_dir`.
    pub(crate) fn open(workspace_dir: &Path, db: Arc<Database>) -> Result<Self, super::OpenError> {
        let root = workspace_dir.join("blobs");
        for dir in [root.clone(), root.join("uploads")] {
            ensure_private_dir(&dir)
                .map_err(|source| super::OpenError::CreateDirectory { path: dir, source })?;
        }
        Ok(Self { root, db })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Commits the upload's owner before opening its private temporary file.
    pub(crate) async fn begin_upload(&self, principal: String) -> Result<StagedUpload, Error> {
        let stage = self.stage(None, Some(principal)).await?;
        self.open_stage(stage).await
    }

    async fn open_stage(&self, stage: String) -> Result<StagedUpload, Error> {
        let temp_path = self.root.join("uploads").join(&stage);
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp_path)
            .await
            .map_err(Error::storage("opening an upload's temporary file"))?;
        Ok(StagedUpload {
            stage,
            temp_path: Some(temp_path),
            file: Some(file),
            hasher: Sha256::new(),
            written: 0,
        })
    }

    async fn stage(
        &self,
        blob: Option<String>,
        principal: Option<String>,
    ) -> Result<String, Error> {
        let stage = Uuid::new_v4().to_string();
        self.db
            .write(move |tx| {
                tx.execute(
                "INSERT INTO blob_stages (id, blob, created_at, principal) VALUES (?1, ?2, ?3, ?4)",
                params![stage, blob, store::now(), principal],
            )?;
                Ok(stage)
            })
            .await
    }

    /// Stages the digest before writing its bytes so collection skips it.
    pub(super) async fn put(&self, bytes: Vec<u8>) -> Result<StagedBlob, Error> {
        let id = sha256_hex(&bytes);
        let size = bytes.len() as u64;
        let stage = self.stage(Some(id.clone()), None).await?;
        let mut upload = self.open_stage(stage.clone()).await?;
        let blob = StagedBlob { id, size, stage };
        let file = upload.file.take().expect("open upload").into_std().await;
        let upload = tokio::task::spawn_blocking(move || {
            let mut file = file;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok::<_, io::Error>(upload)
        })
        .await
        .map_err(Error::worker("blob writer"))?
        .map_err(Error::storage("writing a blob"))?;
        self.publish(&blob.id, upload).await?;
        Ok(blob)
    }

    pub(super) async fn stage_upload(
        &self,
        upload: Option<StagedUpload>,
        size: u64,
        principal: String,
        mime: String,
    ) -> Result<StagedBlob, Error> {
        let (id, upload) = match upload {
            Some(upload) => upload.finish(size).await?,
            None if size == 0 => self.begin_upload(principal).await?.finish(0).await?,
            None => return Err(Error::invalid("upload handle is missing")),
        };
        let stage = upload.stage.clone();
        let blob = self
            .db
            .write(move |tx| {
                require_available_digest(tx, &id)?;
                if tx.execute(
                    "UPDATE blob_stages SET blob = ?2, created_at = ?3 WHERE id = ?1",
                    params![stage, id, store::now()],
                )? == 0
                {
                    return Err(Error::unavailable("blob stage expired"));
                }
                Ok(StagedBlob { id, size, stage })
            })
            .await?;
        self.publish(&blob.id, upload).await?;
        self.db
            .write(move |tx| {
                tx.execute(
                    "DELETE FROM blob_stages WHERE blob = ?1 AND ready = 1
                 AND principal = (SELECT principal FROM blob_stages WHERE id = ?2)",
                    params![blob.id, blob.stage],
                )?;
                if tx.execute(
                    "UPDATE blob_stages SET ready = 1, created_at = ?2 WHERE id = ?1",
                    params![blob.stage, store::now()],
                )? == 0
                {
                    return Err(Error::unavailable("blob stage expired"));
                }
                attachments::record_blob(tx, &blob.id, blob.size, &mime, store::now())?;
                Ok(blob)
            })
            .await
    }

    async fn publish(&self, id: &str, mut upload: StagedUpload) -> Result<(), Error> {
        let path = blob_path(&self.root, id)?;
        tokio::task::spawn_blocking(move || {
            let parent = path.parent().expect("blob shard");
            ensure_private_dir(parent)?;
            // Concurrent publishers of the same digest replace it atomically
            // with identical bytes. Expiry can leave an orphan, but a writer
            // whose stage expired cannot commit a reference to it.
            fs::rename(upload.temp_path.as_ref().expect("upload temp path"), &path)?;
            upload.temp_path.take();
            sync_dir(parent)
        })
        .await
        .map_err(Error::worker("blob publisher"))?
        .map_err(Error::storage("publishing a blob"))
    }

    pub(super) async fn open_blob(&self, id: &str) -> Result<BlobFile, Error> {
        let blobs = self.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || blobs.open_file(&id))
            .await
            .map_err(Error::worker("blob opener"))?
    }

    pub(super) fn open_file(&self, id: &str) -> Result<BlobFile, Error> {
        let file = RegularFile::open(&blob_path(&self.root, id)?)
            .map_err(|error| blob_error(id, error))?;
        Ok(BlobFile {
            id: id.to_owned(),
            file: Arc::new(file),
        })
    }
}

fn require_available_digest(db: &Connection, id: &str) -> Result<(), Error> {
    let collecting = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM blob_collections WHERE id = ?1)",
        [id],
        |row| row.get::<_, bool>(0),
    )?;
    if collecting {
        return Err(Error::unavailable("blob collection in progress"));
    }
    Ok(())
}

pub(super) struct BlobFile {
    id: String,
    file: Arc<RegularFile>,
}

impl BlobFile {
    pub(super) async fn range(&self, offset: u64, len: usize) -> Result<(Vec<u8>, u64), Error> {
        let file = Arc::clone(&self.file);
        tokio::task::spawn_blocking(move || file.read_immutable_range(offset, len))
            .await
            .map_err(Error::worker("blob reader"))?
            .map_err(|error| blob_error(&self.id, error.into()))
    }

    pub(super) async fn read(&self, max_bytes: u64) -> Result<Vec<u8>, Error> {
        if self.file.len() > max_bytes {
            return Err(Error::BlobTooLarge(max_bytes));
        }
        Ok(self
            .range(0, usize::try_from(self.file.len()).map_err(Error::corrupt)?)
            .await?
            .0)
    }

    /// Materializes an isolated, read-only (`0400`) copy of `blob_id` inside
    /// `dest_dir` for an external harness. Canonical blobs are never
    /// hardlinked so a harness cannot mutate shared content in place.
    pub(crate) async fn materialize_copy(
        &self,
        dest_dir: &Path,
        dest_name: &str,
        max_bytes: u64,
    ) -> Result<PathBuf, Error> {
        let bytes = self.read(max_bytes).await?;
        let dest_dir = dest_dir.to_owned();
        let dest_path = dest_dir.join(dest_name);
        tokio::task::spawn_blocking(move || -> io::Result<PathBuf> {
            ensure_private_dir(&dest_dir)?;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o400)
                .open(&dest_path)?;
            file.write_all(&bytes)?;
            file.flush()?;
            Ok(dest_path)
        })
        .await
        .map_err(Error::worker("attachment copier"))?
        .map_err(Error::storage("copying an attachment for the harness"))
    }
}

/// Why reading the blob `blob` failed.
fn blob_error(blob: &str, error: FileError) -> Error {
    match error {
        FileError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            Error::MissingBlob(blob.to_owned())
        }
        FileError::TooLarge { limit } => Error::BlobTooLarge(limit),
        source => Error::Blob {
            blob: blob.to_owned(),
            source,
        },
    }
}
