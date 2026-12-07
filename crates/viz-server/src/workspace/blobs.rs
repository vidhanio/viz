//! Content-addressed blob storage and attachment claims.
//!
//! Blobs live at `$STATE/<env>/blobs/sha256/ab/<hex>` with atomic private
//! writes. Attachments add principal-scoped claim authorization, thread
//! membership, media extraction, prompt byte budgeting, and read-only harness
//! materialization.

use std::{
    collections::HashSet,
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{
    BlobInfo, BlobRef, Body, ContentKind, LiveTurn, Media, MediaBlob, RunId, ThreadId,
};

use super::{
    Workspace,
    db::Database,
    files::{FileError, RegularFile, ensure_private_dir, sync_dir},
    threads,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{PromptAttachment, StoredAttachment},
    workspace::StoredId,
};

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
    pub(super) async fn adopt(&self, db: &mut SqliteConnection, mime: &str) -> Result<(), Error> {
        let removed = sqlx::query("DELETE FROM blob_stages WHERE id = ?1")
            .bind(&self.stage)
            .execute(&mut *db)
            .await?
            .rows_affected();
        if removed == 0 {
            return Err(Error::unavailable("blob stage expired"));
        }
        record_blob(db, &self.id, self.size, mime, super::now()).await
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
            .write(async move |transaction| {
                require_available_digest(transaction, &blob).await?;
                let __sqlx_arg5_0 = stage.clone();
                let __sqlx_arg5_1 = blob;
                let __sqlx_arg5_2 = super::now();
                let __sqlx_arg5_3 = principal;
                sqlx::query!(
                    "INSERT INTO blob_stages \
                     (id, blob, created_at, principal) VALUES (?1, ?2, ?3, ?4)",
                    __sqlx_arg5_0,
                    __sqlx_arg5_1,
                    __sqlx_arg5_2,
                    __sqlx_arg5_3,
                )
                .execute(&mut **transaction)
                .await?;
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
            .write(async move |transaction| {
                let __sqlx_arg6_0 = blob.id.clone();
                let __sqlx_arg6_1 = blob.stage.clone();
                sqlx::query!(
                    "DELETE FROM blob_stages WHERE blob = ?1 AND ready = 1
                     AND principal = (SELECT principal FROM blob_stages WHERE id = ?2)",
                    __sqlx_arg6_0,
                    __sqlx_arg6_1,
                )
                .execute(&mut **transaction)
                .await?;
                let __sqlx_arg7_0 = blob.stage.clone();
                let __sqlx_arg7_1 = super::now();
                let updated = sqlx::query!(
                    "UPDATE blob_stages SET ready = 1, created_at = ?2 WHERE id = ?1",
                    __sqlx_arg7_0,
                    __sqlx_arg7_1,
                )
                .execute(&mut **transaction)
                .await?
                .rows_affected();
                if updated == 0 {
                    return Err(Error::unavailable("blob stage expired"));
                }
                record_blob(transaction, &blob.id, blob.size, &mime, super::now()).await?;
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
            .write(async move |transaction| {
                sqlx::query("DELETE FROM blob_stages WHERE id = ?1")
                    .bind(failed_stage)
                    .execute(&mut **transaction)
                    .await?;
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
            let Some(parent) = path.parent() else {
                return Err(io::Error::other("a blob path has no shard"));
            };
            let parent = parent.to_path_buf();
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

async fn require_available_digest(db: &mut SqliteConnection, id: &str) -> Result<(), Error> {
    let __sqlx_arg8_0 = id;
    let collecting = sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM blob_collections WHERE id = ?1) != 0",
        __sqlx_arg8_0,
    )
    .fetch_one(db)
    .await?;
    if collecting != 0 {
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

/// Records a blob file that a row is about to reference.
pub(super) async fn record_blob(
    db: &mut SqliteConnection,
    id: &str,
    size: u64,
    mime: &str,
    created_at: i64,
) -> Result<(), Error> {
    let Ok(size) = i64::try_from(size) else {
        return Err(too_large());
    };
    let __sqlx_arg0_0 = id;
    let __sqlx_arg0_1 = size;
    let __sqlx_arg0_2 = mime;
    let __sqlx_arg0_3 = created_at;
    sqlx::query!(
        "INSERT OR IGNORE INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, ?3, ?4)",
        __sqlx_arg0_0,
        __sqlx_arg0_1,
        __sqlx_arg0_2,
        __sqlx_arg0_3,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

const TOTAL_LIMIT: usize = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;

/// Agent media with a staged file ready to be linked to its thread.
pub(super) struct ExtractedMedia {
    blob: StagedBlob,
    mime: String,
}

/// Links each referenced blob and charges it against the prompt attachment
/// budget.
pub(super) async fn claim_prompt(
    db: &mut SqliteConnection,
    principal_key: &str,
    thread: ThreadId,
    prompt: &viz_protocol::Prompt,
) -> Result<(), Error> {
    let mut seen = HashSet::new();
    let mut staged = Vec::new();
    let mut stored = Vec::new();
    for anchor in prompt.anchors() {
        if let viz_protocol::PromptRef::Attachment { id, name, mime } = anchor.target
            && seen.insert(anchor.index)
        {
            validate_name(name)?;
            if lookup(db, thread, id).await?.is_some() {
                stored.push(id.clone());
            } else {
                staged.push(BlobRef {
                    blob: digest(id.clone())?,
                    name: name.clone(),
                    mime: mime.clone(),
                });
            }
        }
    }
    if seen.len() != prompt.attachments().count() {
        return Err(Error::invalid("each attachment needs an inline reference"));
    }
    claim_staged(db, principal_key, thread, &staged, &stored).await?;
    Ok(())
}

/// Authorizes and links content-plane staged blobs and thread-owned stored
/// attachment ids into `thread_attachments` under one unified `TOTAL_LIMIT`
/// prompt byte budget.
async fn claim_staged(
    db: &mut SqliteConnection,
    principal_key: &str,
    thread: ThreadId,
    staged: &[BlobRef],
    stored_ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(staged.len() + stored_ids.len());
    for item in staged {
        validate_name(&item.name)?;
        let __sqlx_arg1_0 = item.blob.as_str();
        let __sqlx_arg1_1 = principal_key;
        let __sqlx_arg1_2 = super::reconcile::stage_cutoff();
        let authorized = sqlx::query!(
            "DELETE FROM blob_stages WHERE blob = ?1 AND principal = ?2 AND ready = 1
               AND created_at >= ?3",
            __sqlx_arg1_0,
            __sqlx_arg1_1,
            __sqlx_arg1_2,
        )
        .execute(&mut *db)
        .await?
        .rows_affected()
            != 0
            || lookup(db, thread, item.blob.as_str()).await?.is_some();
        if !authorized {
            return Err(Error::invalid(format!(
                "attachment blob {} is not staged by this client or owned by thread {thread}",
                item.blob
            )));
        }
        let size = blob_size(db, item.blob.as_str()).await?.ok_or_else(|| {
            Error::invalid(format!("attachment blob {} is not stored", item.blob))
        })?;
        let Ok(size) = usize::try_from(size) else {
            return Err(too_large());
        };
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(db, thread, item.blob.as_str(), &item.name, &item.mime).await?;
        attachments.push(PromptAttachment {
            id: item.blob.to_string(),
            name: item.name.clone(),
            mime: item.mime.clone(),
        });
    }
    for id in stored_ids {
        let info = owned(db, thread, id).await?;
        let Ok(size) = usize::try_from(info.size) else {
            return Err(too_large());
        };
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        attachments.push(PromptAttachment {
            id: id.clone(),
            name: info.reference.name,
            mime: info.reference.mime,
        });
    }
    Ok(attachments)
}

/// Extracts inline base64 payloads from agent-emitted [`Body::Media`] blocks
/// into [`super::blobs::BlobStore`], replacing the inline bytes with a
/// [`MediaBlob`] reference before entries are persisted or broadcast.
pub(super) async fn extract_media_blobs(
    workspace: &Workspace,
    entries: &mut [Output],
    live: Option<&mut LiveTurn>,
) -> Result<Vec<ExtractedMedia>, Error> {
    let mut extracted = Vec::new();
    for output in entries {
        if let Output::Entry(entry) = output
            && let Body::Media(media) = &mut entry.body
            && let Some(item) = extract_media(workspace, media).await?
        {
            extracted.push(item);
        }
    }
    if let Some(live) = live {
        for entry in &mut live.entries {
            if let Body::Media(media) = &mut entry.body
                && let Some(item) = extract_media(workspace, media).await?
            {
                extracted.push(item);
            }
        }
    }
    Ok(extracted)
}

#[expect(
    clippy::too_many_lines,
    reason = "media extraction walks nested ACP content while preserving order"
)]
async fn extract_media(
    workspace: &Workspace,
    media: &mut Media,
) -> Result<Option<ExtractedMedia>, Error> {
    if media.blob.is_some() {
        return Ok(None);
    }
    let (raw_base64, mime) = match media.block.kind {
        ContentKind::Image | ContentKind::Audio => {
            let Some(obj) = media.block.payload.as_object() else {
                return Ok(None);
            };
            let Some(data) = obj
                .get("data")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                return Ok(None);
            };
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned();
            (data.to_owned(), mime)
        }
        ContentKind::Resource => {
            let Some(resource) = media
                .block
                .payload
                .get("resource")
                .and_then(Value::as_object)
            else {
                return Ok(None);
            };
            let Some(data) = resource
                .get("blob")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                return Ok(None);
            };
            let mime = resource
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned();
            (data.to_owned(), mime)
        }
        ContentKind::Text | ContentKind::ResourceLink | ContentKind::Other => return Ok(None),
    };
    let Ok(bytes) = STANDARD.decode(&raw_base64) else {
        tracing::warn!("skipping invalid base64 payload in agent media block");
        return Ok(None);
    };
    if bytes.len() > TOTAL_LIMIT {
        tracing::warn!(
            size = bytes.len(),
            "dropping oversized inline base64 payload in agent media block"
        );
        strip_inline_media_data(media);
        return Ok(None);
    }
    let blob = workspace.blobs.put(bytes).await?;
    strip_inline_media_data(media);
    media.blob = Some(MediaBlob {
        id: blob.id.clone(),
        mime: mime.clone(),
        size: blob.size,
    });
    Ok(Some(ExtractedMedia { blob, mime }))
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

/// Commits `blobs` and `thread_attachments` membership rows for agent-emitted
/// media extracted by [`extract_media_blobs`].
pub(super) async fn link_media_blobs(
    db: &mut SqliteConnection,
    thread: ThreadId,
    items: &[ExtractedMedia],
) -> Result<(), Error> {
    for ExtractedMedia { blob, mime } in items {
        blob.adopt(db, mime).await?;
        let __sqlx_arg2_0 = thread.stored();
        let __sqlx_arg2_1 = blob.id.clone();
        let __sqlx_arg2_2 = format!("media-{}", &blob.id[..8]);
        let __sqlx_arg2_3 = mime;
        sqlx::query!(
            "INSERT OR IGNORE INTO thread_attachments (thread, id, blob, name, mime)
             VALUES (?1, ?2, ?2, ?3, ?4)",
            __sqlx_arg2_0,
            __sqlx_arg2_1,
            __sqlx_arg2_2,
            __sqlx_arg2_3,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Gives `child` the attachments `ids` of `parent`, within one prompt's
/// budget, for a task delegated on this environment.
pub(super) async fn share_attachments(
    db: &mut SqliteConnection,
    parent: ThreadId,
    child: ThreadId,
    ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(ids.len());
    for id in ids {
        let info = owned(db, parent, id).await?;
        let Ok(size) = usize::try_from(info.size) else {
            return Err(too_large());
        };
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(
            db,
            child,
            info.reference.blob.as_str(),
            &info.reference.name,
            &info.reference.mime,
        )
        .await?;
        attachments.push(PromptAttachment {
            id: id.clone(),
            name: info.reference.name,
            mime: info.reference.mime,
        });
    }
    Ok(attachments)
}

/// The attachments `ids` of `thread`, for staging on another environment.
pub(super) async fn attachment_infos(
    db: &mut SqliteConnection,
    thread: ThreadId,
    ids: &[String],
) -> Result<Vec<BlobInfo>, Error> {
    let mut infos = Vec::with_capacity(ids.len());
    for id in ids {
        infos.push(owned(db, thread, id).await?);
    }
    Ok(infos)
}

async fn link_attachment(
    db: &mut SqliteConnection,
    thread: ThreadId,
    blob: &str,
    name: &str,
    mime: &str,
) -> Result<(), Error> {
    let __sqlx_arg3_0 = thread.stored();
    let __sqlx_arg3_1 = blob;
    let __sqlx_arg3_2 = name;
    let __sqlx_arg3_3 = mime;
    sqlx::query!(
        "INSERT INTO thread_attachments (thread, id, blob, name, mime) VALUES (?1, ?2, ?2, ?3, ?4)
         ON CONFLICT (thread, id) DO UPDATE SET name = excluded.name, mime = excluded.mime",
        __sqlx_arg3_0,
        __sqlx_arg3_1,
        __sqlx_arg3_2,
        __sqlx_arg3_3,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

async fn blob_size(db: &mut SqliteConnection, blob: &str) -> Result<Option<u64>, Error> {
    let size: Option<i64> = sqlx::query_scalar("SELECT size FROM blobs WHERE id = ?1")
        .bind(blob)
        .fetch_optional(db)
        .await?;
    size.map(|size| u64::try_from(size).map_err(Error::corrupt))
        .transpose()
}

/// Returns thread-scoped attachment metadata without leaking whether a blob
/// exists on any other thread.
pub(super) async fn stat(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: &str,
) -> Result<BlobInfo, Error> {
    threads::require_thread(db, thread).await?;
    lookup(db, thread, id).await?.ok_or_else(|| {
        Error::not_found(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

/// Materializes isolated read-only copies of a run's attachments on disk for
/// an external ACP harness without holding any SQLite lock during file I/O.
pub(super) async fn materialize(
    workspace: &Workspace,
    thread: ThreadId,
    run: RunId,
    refs: Vec<PromptAttachment>,
) -> Result<Vec<StoredAttachment>, Error> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let blobs = workspace.blobs.clone();
    let resolved = workspace
        .db
        .read(async move |db| {
            let mut resolved = Vec::with_capacity(refs.len());
            for item in refs {
                let info = owned(db, thread, &item.id).await?;
                let file = blobs.open_file(info.reference.blob.as_str())?;
                resolved.push((item, file, info.size));
            }
            Ok(resolved)
        })
        .await?;
    let parent = workspace.attachment_dir(thread).join(run.to_string());
    let mut written = HashSet::new();
    let mut saved = Vec::with_capacity(resolved.len());
    for (PromptAttachment { id, name, mime }, blob, size) in resolved {
        validate_name(&name)?;
        let directory = parent.join(&id);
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

async fn owned(db: &mut SqliteConnection, thread: ThreadId, id: &str) -> Result<BlobInfo, Error> {
    lookup(db, thread, id).await?.ok_or_else(|| {
        Error::invalid(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

async fn lookup(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: &str,
) -> Result<Option<BlobInfo>, Error> {
    let __sqlx_arg4_0 = thread.stored();
    let __sqlx_arg4_1 = id;
    let row = sqlx::query!(
        "SELECT a.blob, a.name, a.mime, b.size FROM thread_attachments AS a
         JOIN blobs AS b ON b.id = a.blob WHERE a.thread = ?1 AND a.id = ?2",
        __sqlx_arg4_0,
        __sqlx_arg4_1,
    )
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(BlobInfo {
        reference: BlobRef {
            blob: digest(row.blob)?,
            name: row.name,
            mime: row.mime,
        },
        size: u64::try_from(row.size).map_err(Error::corrupt)?,
    }))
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

fn digest(value: String) -> Result<viz_protocol::BlobDigest, Error> {
    Ok(viz_protocol::BlobDigest::try_from(value)?)
}
