//! Content-addressed blob storage and prompt attachment validation.
//!
//! Blobs live at `$STATE/<env>/blobs/sha256/<ab>/<hex>` with a row in `blobs`.
//! An upload is staged privately (`0600` temp file -> fsync) without holding
//! anything, then published while it owns the digest's canonical path:
//! rename -> directory fsync -> row upsert. Collection in `reconcile` takes the
//! same reservation, so a digest is never published and collected at once.

use std::{
    collections::HashSet,
    fs,
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{
    BlobDigest, Body, ContentKind, LiveTurn, Media, MediaBlob, Prompt, PromptRef, limits,
};

use super::{
    db::Database,
    files::{FileError, RegularFile, ensure_private_dir, sync_dir},
    reservations::{Reservation, Reservations},
};
use crate::{
    acp::Output,
    error::Error,
    wire::{PromptAttachment, StoredAttachment},
};

const TOTAL_LIMIT: usize = limits::ATTACHMENT_TOTAL_BYTES;

/// Content-addressed blob directory paired with its SQLite `blobs` table.
#[derive(Debug, Clone)]
pub(crate) struct BlobStore {
    root: PathBuf,
    db: Arc<Database>,
    reservations: Reservations,
}

/// Metadata for a blob committed to disk and SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredBlob {
    pub(super) id: BlobDigest,
    pub(super) size: u64,
}

/// A staged upload file that removes itself unless publication consumes it.
///
/// Dropping a staged upload, including when its upload stops waiting for the
/// digest's reservation, unlinks the temporary file.
struct StagedUpload {
    path: PathBuf,
    remove: bool,
}

impl StagedUpload {
    /// Writes `bytes` to a new private temporary file and flushes it.
    fn write(path: PathBuf, bytes: &[u8]) -> io::Result<Self> {
        let staged = Self { path, remove: true };
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&staged.path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(staged)
    }

    /// Renames the staged file to `destination`, creating its shard
    /// directories, and flushes every directory entry the rename added so an
    /// acknowledged blob survives a power loss.
    fn publish(mut self, root: &Path, destination: &Path) -> io::Result<()> {
        let Some(shard) = destination.parent() else {
            return Err(io::Error::other("a blob path has no shard"));
        };
        let shards = root.join("sha256");
        BlobStore::create_durable_dir(&shards)?;
        BlobStore::create_durable_dir(shard)?;
        fs::rename(&self.path, destination)?;
        self.remove = false;
        sync_dir(shard)
    }
}

impl Drop for StagedUpload {
    fn drop(&mut self) {
        if !self.remove {
            return;
        }
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::debug!(error = %error, path = %self.path.display(), "removing a staged upload");
            }
        }
    }
}

impl BlobStore {
    /// Opens or creates the private (`0700`) blob root under `workspace_dir`.
    pub(crate) fn open(
        workspace_dir: &Path,
        db: Arc<Database>,
        reservations: Reservations,
    ) -> Result<Self, super::OpenError> {
        let root = workspace_dir.join("blobs");
        for dir in [root.clone(), root.join("uploads")] {
            ensure_private_dir(&dir)
                .map_err(|source| super::OpenError::CreateDirectory { path: dir, source })?;
        }
        Ok(Self {
            root,
            db,
            reservations,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Creates the private directory `dir` if it is missing, flushing its
    /// parent so the new entry is durable before anything is published in it.
    fn create_durable_dir(dir: &Path) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => dir.parent().map_or(Ok(()), sync_dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Writes `bytes` to its content-addressed digest path and records (or
    /// refreshes `created_at` on) its `blobs` row.
    ///
    /// Staging happens first, outside any reservation; publication then runs
    /// to completion on its own task even if the caller stops waiting.
    pub(super) async fn put(&self, bytes: Vec<u8>, mime: &str) -> Result<StoredBlob, Error> {
        let (blob, staged) = self.write_staged(bytes).await?;
        let blobs = self.clone();
        let mime = mime.to_owned();
        tokio::spawn(async move { blobs.publish(staged, blob, mime).await })
            .await
            .map_err(Error::worker("blob publisher"))?
    }

    /// Writes `bytes` to its content-addressed digest path and records (or
    /// refreshes `created_at` on) its `blobs` row inside the caller's
    /// transaction, holding the path reservation until that row is written.
    pub(super) async fn put_in(
        &self,
        db: &mut SqliteConnection,
        bytes: Vec<u8>,
        mime: &str,
    ) -> Result<StoredBlob, Error> {
        let (blob, staged) = self.write_staged(bytes).await?;
        let (blob, ownership) = self.publish_staged(staged, blob).await?;
        Self::record_blob(db, &blob, mime).await?;
        drop(ownership);
        Ok(blob)
    }

    async fn write_staged(&self, bytes: Vec<u8>) -> Result<(StoredBlob, StagedUpload), Error> {
        let size = bytes.len() as u64;
        if i64::try_from(size).is_err() {
            return Err(too_large());
        }
        let blob = StoredBlob {
            id: BlobDigest::of_bytes(&bytes),
            size,
        };
        let temp_path = self.root.join("uploads").join(Uuid::new_v4().to_string());
        let staged = tokio::task::spawn_blocking(move || StagedUpload::write(temp_path, &bytes))
            .await
            .map_err(Error::worker("blob writer"))?
            .map_err(Error::storage("writing a blob"))?;
        Ok((blob, staged))
    }

    /// Renames a staged upload into place while owning the digest's canonical
    /// path, so collection cannot unlink the file before the row naming it is
    /// written.
    async fn publish_staged(
        &self,
        staged: StagedUpload,
        blob: StoredBlob,
    ) -> Result<(StoredBlob, Reservation), Error> {
        let final_path = blob_path(&self.root, &blob.id);
        let ownership = self.reservations.acquire(final_path.clone()).await?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || staged.publish(&root, &final_path))
            .await
            .map_err(Error::worker("blob writer"))?
            .map_err(Error::storage("writing a blob"))?;
        Ok((blob, ownership))
    }

    /// Renames a staged upload into place and upserts its row while owning
    /// the digest's canonical path, so collection cannot unlink the file
    /// between the rename and the row it relies on.
    async fn publish(
        &self,
        staged: StagedUpload,
        blob: StoredBlob,
        mime: String,
    ) -> Result<StoredBlob, Error> {
        let (blob, ownership) = self.publish_staged(staged, blob).await?;
        let row_blob = blob.clone();
        self.db
            .write(move |mut tx| async move {
                Self::record_blob(&mut tx, &row_blob, &mime).await?;
                tx.commit(())
            })
            .await?;
        drop(ownership);
        Ok(blob)
    }

    async fn record_blob(
        db: &mut SqliteConnection,
        blob: &StoredBlob,
        mime: &str,
    ) -> Result<(), Error> {
        let Ok(stored_size) = i64::try_from(blob.size) else {
            return Err(too_large());
        };
        let blob_id = blob.id.as_str();
        let created_at = super::now();
        sqlx::query!(
            "INSERT INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET created_at = excluded.created_at",
            blob_id,
            stored_size,
            mime,
            created_at,
        )
        .execute(&mut *db)
        .await?;
        Ok(())
    }

    pub(super) fn open_file(&self, id: &BlobDigest) -> Result<BlobFile, Error> {
        let file =
            RegularFile::open(&blob_path(&self.root, id)).map_err(|error| blob_error(id, error))?;
        Ok(BlobFile {
            id: id.to_owned(),
            file: Arc::new(file),
        })
    }

    /// Reads one stored blob up to `limit` bytes together with its total byte
    /// length and stored MIME type.
    pub(super) async fn read_content(
        &self,
        blob: &BlobDigest,
        limit: usize,
    ) -> Result<(Vec<u8>, u64, String), Error> {
        let id = blob.clone();
        let blobs = self.clone();
        let (file, mime) = self
            .db
            .read(async move |db| {
                let mime: String =
                    sqlx::query_scalar!("SELECT mime FROM blobs WHERE id = ?1", id.as_str())
                        .fetch_optional(&mut *db)
                        .await?
                        .ok_or_else(|| Error::MissingBlob(id.clone()))?;
                Ok((blobs.open_file(&id)?, mime))
            })
            .await?;
        let (bytes, total) = file.range(0, limit).await?;
        Ok((bytes, total, mime))
    }

    /// Extracts inline base64 payloads from agent-emitted [`Body::Media`]
    /// blocks into the blob store, replacing inline bytes with a [`MediaBlob`]
    /// reference before entries are persisted or broadcast.
    pub(super) async fn extract_media(
        &self,
        entries: &mut [Output],
        live: Option<&mut LiveTurn>,
    ) -> Result<(), Error> {
        for output in entries {
            if let Output::Entry { entry, .. } = output
                && let Body::Media(media) = &mut entry.body
            {
                self.extract_one_media(media).await?;
            }
        }
        if let Some(live) = live {
            for entry in &mut live.entries {
                if let Body::Media(media) = &mut entry.body {
                    self.extract_one_media(media).await?;
                }
            }
        }
        Ok(())
    }

    async fn extract_one_media(&self, media: &mut Media) -> Result<(), Error> {
        if media.blob.is_some() {
            return Ok(());
        }
        let Some((raw_base64, mime)) = inline_media_payload(media) else {
            return Ok(());
        };
        let Ok(bytes) = STANDARD.decode(&raw_base64) else {
            tracing::warn!("skipping invalid base64 payload in agent media block");
            return Ok(());
        };
        if bytes.len() > TOTAL_LIMIT {
            tracing::warn!(
                size = bytes.len(),
                "dropping oversized inline base64 payload in agent media block"
            );
            strip_inline_media_data(media);
            return Ok(());
        }
        let stored = self.put(bytes, &mime).await?;
        strip_inline_media_data(media);
        media.blob = Some(MediaBlob {
            id: stored.id,
            mime,
            size: stored.size,
        });
        Ok(())
    }

    /// Materializes isolated read-only copies of a run's attachments on disk
    /// for an external ACP harness without holding any SQLite lock during file
    /// I/O.
    pub(super) async fn materialize(
        &self,
        dest_root: &Path,
        refs: Vec<PromptAttachment>,
    ) -> Result<Vec<StoredAttachment>, Error> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let blobs = self.clone();
        let resolved = self
            .db
            .read(async move |db| {
                let mut resolved = Vec::with_capacity(refs.len());
                for item in refs {
                    let size = blob_size(db, &item.id)
                        .await?
                        .ok_or_else(|| Error::MissingBlob(item.id.clone()))?;
                    let file = blobs.open_file(&item.id)?;
                    resolved.push((item, file, size));
                }
                Ok(resolved)
            })
            .await?;
        let mut written = HashSet::new();
        let mut saved = Vec::with_capacity(resolved.len());
        for (PromptAttachment { id, name, mime }, blob, size) in resolved {
            validate_name(&name)?;
            let directory = dest_root.join(id.as_str());
            let path = if written.insert((id.clone(), name.clone())) {
                blob.materialize_copy(&directory, &name, size.min(TOTAL_LIMIT as u64))
                    .await?
            } else {
                directory.join(&name)
            };
            saved.push(StoredAttachment {
                id,
                name,
                mime,
                path,
            });
        }
        Ok(saved)
    }
}

/// The digest's canonical path inside the blob store.
pub(crate) fn blob_path(root: &Path, id: &BlobDigest) -> PathBuf {
    root.join("sha256").join(id.shard()).join(id.as_str())
}

pub(super) struct BlobFile {
    id: BlobDigest,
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

    /// Materializes an isolated, read-only (`0400`) copy inside `dest_dir` for
    /// an external harness. Canonical blobs are never hardlinked so a harness
    /// cannot mutate shared content in place.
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
            if dest_path.is_file() {
                return Ok(dest_path);
            }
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

fn blob_error(blob: &BlobDigest, error: FileError) -> Error {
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

fn inline_media_payload(media: &Media) -> Option<(String, String)> {
    match media.block.kind {
        ContentKind::Image | ContentKind::Audio => {
            let obj = media.block.payload.as_object()?;
            let data = obj
                .get("data")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())?;
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            Some((data.to_owned(), mime.to_owned()))
        }
        ContentKind::Resource => {
            let resource = media.block.payload.get("resource")?.as_object()?;
            let data = resource
                .get("blob")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())?;
            let mime = resource
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            Some((data.to_owned(), mime.to_owned()))
        }
        ContentKind::Text | ContentKind::ResourceLink | ContentKind::Other => None,
    }
}

fn strip_inline_media_data(media: &mut Media) {
    match media.block.kind {
        ContentKind::Image | ContentKind::Audio => {
            if let Some(obj) = media.block.payload.as_object_mut() {
                obj.remove("data");
            }
        }
        ContentKind::Resource => {
            if let Some(resource) = media
                .block
                .payload
                .get_mut("resource")
                .and_then(Value::as_object_mut)
            {
                resource.remove("blob");
            }
        }
        ContentKind::Text | ContentKind::ResourceLink | ContentKind::Other => {}
    }
}

/// Validates every attachment referenced by `prompt`: names are safe, every
/// attachment appears inline, every blob digest exists in `blobs`, and total
/// bytes fit within [`TOTAL_LIMIT`].
pub(super) async fn validate_prompt(
    db: &mut SqliteConnection,
    prompt: &Prompt,
) -> Result<(), Error> {
    let mut seen = HashSet::new();
    let mut remaining = TOTAL_LIMIT;
    for anchor in prompt.anchors() {
        if let PromptRef::Attachment { id, name, .. } = anchor.target
            && seen.insert(anchor.index)
        {
            validate_name(name)?;
            let size = blob_size(db, id)
                .await?
                .ok_or_else(|| Error::invalid(format!("attachment blob {id} is not stored")))?;
            let Ok(size) = usize::try_from(size) else {
                return Err(too_large());
            };
            remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        }
    }
    if seen.len() != prompt.attachments().count() {
        return Err(Error::invalid("each attachment needs an inline reference"));
    }
    let bytes = viz_protocol::encoded_len(prompt).map_err(Error::Encode)?;
    if bytes > limits::PROMPT_WIRE_BYTES {
        return Err(Error::invalid(format!(
            "the prompt is {bytes} bytes; at most {} fit",
            limits::PROMPT_WIRE_BYTES
        )));
    }
    Ok(())
}

async fn blob_size(db: &mut SqliteConnection, blob: &BlobDigest) -> Result<Option<u64>, Error> {
    let size: Option<i64> =
        sqlx::query_scalar!("SELECT size FROM blobs WHERE id = ?1", blob.as_str())
            .fetch_optional(db)
            .await?;
    size.map(|size| u64::try_from(size).map_err(Error::corrupt))
        .transpose()
}

pub(super) fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name
            .bytes()
            .any(|ch| matches!(ch, b'/' | b'\\' | 0..=31 | 127))
    {
        return Err(Error::invalid("invalid attachment name"));
    }
    Ok(())
}

fn too_large() -> Error {
    Error::invalid("attachments exceed 20 MiB total")
}
