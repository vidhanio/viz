//! Content-addressed on-disk blob storage
//! (`$STATE/<env>/blobs/sha256/ab/<hex>`) with atomic private writes,
//! whole-content uploads, and non-hardlinked read-only harness materialization.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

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

/// A temporary upload that removes its file unless publication consumes it.
///
/// The guard lives on the blocking thread that writes the file, so dropping
/// the async future still leaves the write guarded until it finishes.
struct TempUpload {
    path: PathBuf,
    remove: bool,
}

impl TempUpload {
    const fn new(path: PathBuf) -> Self {
        Self { path, remove: true }
    }

    /// Keeps the file after it has been renamed into the content store.
    const fn keep(&mut self) {
        self.remove = false;
    }
}

impl Drop for TempUpload {
    fn drop(&mut self) {
        if !self.remove {
            return;
        }
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::debug!(error = %error, path = %self.path.display(), "removing a temporary upload");
            }
        }
    }
}

impl BlobStore {
    /// Writes complete bytes to a guarded private temporary file.
    async fn write_temp(&self, stage: &str, bytes: Vec<u8>) -> Result<TempUpload, Error> {
        let temp = TempUpload::new(self.root.join("uploads").join(stage));
        tokio::task::spawn_blocking(move || {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp.path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok::<_, io::Error>(temp)
        })
        .await
        .map_err(Error::worker("blob writer"))?
        .map_err(Error::storage("writing a blob"))
    }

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

    /// Reserves a known digest and its principal in one transaction before
    /// writing, so collection skips the stage while its bytes are in flight.
    async fn reserve(&self, blob: String, principal: Option<String>) -> Result<String, Error> {
        let stage = Uuid::new_v4().to_string();
        self.db
            .write(move |transaction| {
                require_available_digest(transaction, &blob)?;
                transaction.execute(
                    "INSERT INTO blob_stages \
                     (id, blob, created_at, principal) VALUES (?1, ?2, ?3, ?4)",
                    params![stage, blob, store::now(), principal],
                )?;
                Ok(stage)
            })
            .await
    }

    /// Writes and publishes one temporary upload, keeping the published file
    /// guarded until the caller records its reference.
    async fn write_and_publish(
        &self,
        stage: &str,
        id: &str,
        bytes: Vec<u8>,
    ) -> Result<TempUpload, Error> {
        let temp = self.write_temp(stage, bytes).await?;
        self.publish(id, temp).await
    }

    /// Stages the digest before writing its bytes so collection skips it.
    pub(super) async fn put(&self, bytes: Vec<u8>) -> Result<StagedBlob, Error> {
        let id = sha256_hex(&bytes);
        let size = bytes.len() as u64;
        let stage = self.reserve(id.clone(), None).await?;
        let blob = StagedBlob {
            id: id.clone(),
            size,
            stage: stage.clone(),
        };
        let mut temp = match self.write_and_publish(&stage, &id, bytes).await {
            Ok(temp) => temp,
            Err(error) => {
                self.discard(&stage).await;
                return Err(error);
            }
        };
        temp.keep();
        Ok(blob)
    }

    /// Stages one complete principal-owned upload and publishes it atomically.
    pub(super) async fn stage_bytes(
        &self,
        principal: &str,
        bytes: Vec<u8>,
        mime: &str,
    ) -> Result<StagedBlob, Error> {
        let size = bytes.len() as u64;
        let limit = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;
        if size > limit as u64 {
            return Err(Error::invalid(format!(
                "blob too large to transfer ({} MiB > {} MiB)",
                size.div_ceil(viz_protocol::limits::MIB as u64),
                (limit as u64).div_ceil(viz_protocol::limits::MIB as u64)
            )));
        }
        let id = sha256_hex(&bytes);
        let stage = self.reserve(id.clone(), Some(principal.to_owned())).await?;
        let blob = StagedBlob {
            id: id.clone(),
            size,
            stage: stage.clone(),
        };
        let result = async {
            let mut temp = self.write_and_publish(&stage, &id, bytes).await?;
            let blob = self.mark_ready(blob, mime).await?;
            temp.keep();
            Ok(blob)
        }
        .await;
        if result.is_err() {
            self.discard(&stage).await;
        }
        result
    }

    /// Marks one published stage ready and records its blob row in one
    /// transaction, replacing an older ready stage for the same digest and
    /// principal.
    async fn mark_ready(&self, blob: StagedBlob, mime: &str) -> Result<StagedBlob, Error> {
        let mime = mime.to_owned();
        self.db
            .write(move |transaction| {
                transaction.execute(
                    "DELETE FROM blob_stages WHERE blob = ?1 AND ready = 1
                     AND principal = (SELECT principal FROM blob_stages WHERE id = ?2)",
                    params![blob.id, blob.stage],
                )?;
                if transaction.execute(
                    "UPDATE blob_stages SET ready = 1, created_at = ?2 WHERE id = ?1",
                    params![blob.stage, store::now()],
                )? == 0
                {
                    return Err(Error::unavailable("blob stage expired"));
                }
                attachments::record_blob(transaction, &blob.id, blob.size, &mime, store::now())?;
                Ok(blob)
            })
            .await
    }

    /// Removes a failed stage's reservation. The temporary-file guard already
    /// removed its file, and the collection sweep remains responsible for
    /// leftovers from a crashed process.
    async fn discard(&self, stage: &str) {
        let failed_stage = stage.to_owned();
        let result = self
            .db
            .write(move |transaction| {
                transaction.execute(
                    "DELETE FROM blob_stages WHERE id = ?1",
                    params![failed_stage],
                )?;
                Ok(())
            })
            .await;
        if let Err(error) = result {
            tracing::debug!(error = %error, stage, "releasing a discarded stage");
        }
    }

    /// Moves a written temporary file to its digest path and syncs the shard.
    ///
    /// The returned guard still removes the published file if its reference is
    /// not recorded; dropping the blocking task's result also removes it.
    async fn publish(&self, id: &str, mut temp: TempUpload) -> Result<TempUpload, Error> {
        let path = blob_path(&self.root, id)?;
        tokio::task::spawn_blocking(move || {
            let parent = path.parent().expect("blob shard").to_path_buf();
            ensure_private_dir(&parent)?;
            // Concurrent publishers of the same digest replace it atomically
            // with identical bytes. Expiry can leave an orphan, but a writer
            // whose stage expired cannot commit a reference to it.
            fs::rename(&temp.path, &path)?;
            temp.path = path;
            sync_dir(&parent)?;
            Ok::<_, io::Error>(temp)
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
        source @ (FileError::InvalidPath(_)
        | FileError::NotRegularFile
        | FileError::InvalidUtf8
        | FileError::Io(_)) => Error::Blob {
            blob: blob.to_owned(),
            source,
        },
    }
}
