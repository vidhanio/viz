//! Content-addressed on-disk blob storage
//! (`$STATE/<env>/blobs/sha256/ab/<hex>`) with atomic private writes, streamed
//! disk uploads, and non-hardlinked read-only harness materialization.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use bytes::Bytes;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use viz_fs::{FsError, RelPath, Root};

use super::reconcile::{BlobPermit, ResourceLeases};
use crate::error::Error;

/// On-disk content-addressed blob directory backed by [`ResourceLeases`] so
/// background garbage collection never unlinks a blob before its SQLite
/// reference commits.
#[derive(Debug)]
pub(crate) struct BlobStore {
    root: PathBuf,
    leases: Arc<ResourceLeases>,
}

/// Active content-plane upload streamed directly to a private temporary file on
/// disk while hashing incrementally, avoiding 20 MiB per-upload RAM buffers.
#[derive(Debug)]
pub(crate) struct StagedUpload {
    blobs_root: PathBuf,
    leases: Arc<ResourceLeases>,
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
            .map_err(|error| Error::unavailable(format!("writing upload chunk: {error}")))?;
        self.hasher.update(&payload);
        self.written = next;
        Ok(next)
    }

    /// Flushes and atomically adopts the streamed file under its SHA-256
    /// digest.
    pub(crate) async fn finish(mut self) -> Result<(String, u64, BlobPermit), Error> {
        use tokio::io::AsyncWriteExt as _;

        let mut file = self.file.take().expect("open upload");
        file.flush()
            .await
            .map_err(|error| Error::unavailable(format!("flushing upload: {error}")))?;
        drop(file);
        tokio::task::spawn_blocking(move || {
            let blob_id = format_hex(&self.hasher.finalize_reset());
            let permit = self.leases.lease_blob(&blob_id);
            let shard_dir = self.blobs_root.join("sha256").join(&blob_id[..2]);
            ensure_private_dir(&shard_dir)
                .map_err(|error| Error::unavailable(format!("creating blob shard dir: {error}")))?;
            let target = shard_dir.join(&blob_id);
            if !target.exists() {
                let temp_path = self.temp_path.as_ref().expect("upload temp path");
                fs::rename(temp_path, &target).map_err(|error| {
                    Error::unavailable(format!("committing blob file: {error}"))
                })?;
                self.temp_path = None;
            }
            Ok((blob_id, self.written, permit))
        })
        .await
        .map_err(|error| Error::unavailable(format!("upload finalizer failed: {error}")))?
    }
}

/// Computes the canonical lowercase 64-character SHA-256 hex digest of `bytes`.
#[must_use]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format_hex(&Sha256::digest(bytes))
}

fn format_hex(digest: &[u8]) -> String {
    digest
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Returns whether `id` is a valid canonical lowercase SHA-256 hex digest.
#[must_use]
pub(crate) fn is_valid_blob_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Maps a validated SHA-256 hex digest to its confined `sha256/<ab>/<hex>`
/// relative path inside the blob root.
pub(crate) fn blob_rel_path(blob_id: &str) -> Result<RelPath, Error> {
    if !is_valid_blob_id(blob_id) {
        return Err(Error::invalid("invalid blob identifier"));
    }
    RelPath::parse(&format!("sha256/{}/{}", &blob_id[..2], blob_id))
        .map_err(|error| Error::invalid(error.to_string()))
}

/// Synchronous atomic blob write used during SQLite startup migrations.
pub(crate) fn write_blob_sync(blobs_dir: &Path, bytes: &[u8]) -> anyhow::Result<String> {
    ensure_private_dir(blobs_dir)?;
    let blob_id = sha256_hex(bytes);
    let rel = RelPath::parse(&format!("sha256/{}/{}", &blob_id[..2], blob_id))?;
    let root = Root::open(blobs_dir)?;
    if !root.exists(&rel) {
        root.write_atomic_private(&rel, bytes)?;
    }
    Ok(blob_id)
}

impl BlobStore {
    /// Opens or creates the private (`0700`) blob root under `workspace_dir`.
    pub(crate) fn open(workspace_dir: &Path, leases: Arc<ResourceLeases>) -> anyhow::Result<Self> {
        let root = workspace_dir.join("blobs");
        ensure_private_dir(&root)?;
        ensure_private_dir(&root.join("uploads"))?;
        Ok(Self { root, leases })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Marks `blob_id` as recently pushed by a peer (`PUT /v2/blobs/{sha}`)
    /// so background GC preserves it while `task.receive` links it.
    pub(crate) fn mark_peer_staged(&self, blob_id: &str) {
        self.leases.mark_peer_staged(blob_id);
    }

    /// Starts a streamed disk-backed upload into `$STATE/<env>/blobs/uploads/`.
    pub(crate) async fn begin_upload(&self) -> Result<StagedUpload, Error> {
        let blobs_root = self.root.clone();
        let leases = Arc::clone(&self.leases);
        tokio::task::spawn_blocking(move || {
            let uploads_dir = blobs_root.join("uploads");
            ensure_private_dir(&uploads_dir)
                .map_err(|error| Error::unavailable(format!("creating uploads dir: {error}")))?;
            let temp_path = uploads_dir.join(format!("upload-{}.tmp", Uuid::new_v4()));
            let file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp_path)
                .map_err(|error| {
                    Error::unavailable(format!("opening upload temp file: {error}"))
                })?;
            Ok(StagedUpload {
                blobs_root,
                leases,
                temp_path: Some(temp_path),
                file: Some(tokio::fs::File::from_std(file)),
                hasher: Sha256::new(),
                written: 0,
            })
        })
        .await
        .map_err(|error| Error::unavailable(format!("upload initializer failed: {error}")))?
    }

    /// Persists `bytes` into the content-addressed store without holding any
    /// SQLite lock, returning `(blob_id, size, permit)`.
    pub(crate) async fn put(&self, bytes: Vec<u8>) -> Result<(String, u64, BlobPermit), Error> {
        let size = u64::try_from(bytes.len())
            .map_err(|_| Error::invalid("blob exceeds supported byte size"))?;
        let blob_id = sha256_hex(&bytes);
        let leases = Arc::clone(&self.leases);
        let root_path = self.root.clone();
        let rel = blob_rel_path(&blob_id)?;
        let digest = blob_id.clone();
        let permit = tokio::task::spawn_blocking(move || -> Result<_, FsError> {
            let permit = leases.lease_blob(&digest);
            let root = Root::open(&root_path)?;
            if !root.exists(&rel) {
                root.write_atomic_private(&rel, &bytes)?;
            }
            Ok(permit)
        })
        .await
        .map_err(|error| Error::unavailable(format!("blob writer failed: {error}")))?
        .map_err(|error| Error::unavailable(format!("writing blob: {error}")))?;
        Ok((blob_id, size, permit))
    }

    /// Reads a byte range `[offset, offset + len)` from an immutable blob on
    /// disk without buffering the entire file in memory or holding any SQLite
    /// lock. Returns `(chunk_bytes, total_size)`.
    pub(crate) async fn read_range(
        &self,
        blob_id: &str,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64), Error> {
        let rel = blob_rel_path(blob_id)?;
        let root_path = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let root = Root::open(&root_path)?;
            let file = root.open_regular_nofollow(&rel, false)?;
            file.read_range(offset, len)
        })
        .await
        .map_err(|error| Error::unavailable(format!("blob reader failed: {error}")))?
        .map_err(|error| match error {
            FsError::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound => {
                Error::not_found(format!("blob {blob_id} is missing from disk"))
            }
            other => Error::unavailable(format!("reading blob {blob_id}: {other}")),
        })
    }

    /// Reads an immutable blob from disk with a strict byte ceiling, outside
    /// any SQLite lock.
    pub(crate) async fn read(&self, blob_id: &str, max_bytes: u64) -> Result<Vec<u8>, Error> {
        let rel = blob_rel_path(blob_id)?;
        let root_path = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let root = Root::open(&root_path)?;
            let file = root.open_regular_nofollow(&rel, false)?;
            file.read_exact_bounded(max_bytes)
        })
        .await
        .map_err(|error| Error::unavailable(format!("blob reader failed: {error}")))?
        .map_err(|error| match error {
            FsError::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound => {
                Error::not_found(format!("blob {blob_id} is missing from disk"))
            }
            FsError::TooLarge { limit } => {
                Error::invalid(format!("blob exceeds {limit}-byte limit"))
            }
            other => Error::unavailable(format!("reading blob {blob_id}: {other}")),
        })
    }

    /// Materializes an isolated, read-only (`0400`) copy of `blob_id` inside
    /// `dest_dir` for an external harness. Canonical blobs are never
    /// hardlinked so a harness cannot mutate shared content in place.
    pub(crate) async fn materialize_copy(
        &self,
        blob_id: &str,
        dest_dir: &Path,
        dest_name: &str,
        max_bytes: u64,
    ) -> Result<PathBuf, Error> {
        let bytes = self.read(blob_id, max_bytes).await?;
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
        .map_err(|error| Error::unavailable(format!("materializing blob failed: {error}")))?
        .map_err(|error| Error::unavailable(format!("materializing attachment: {error}")))
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}
