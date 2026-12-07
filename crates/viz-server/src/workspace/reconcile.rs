//! Reconciliation of the files and checkouts the workspace database owns.
//!
//! SQLite is the single source of truth for:
//! - Content-addressed blobs (`$STATE/<env>/blobs/sha256/<ab>/<hex>`), swept by
//!   mark-and-sweep GC once older than one hour and unreferenced by
//!   `entries.payload_blob`, `drafts.prompt`, `runs.prompt`, `entries.data`, or
//!   `delegated_runs.input`.
//! - Materialized read-only harness attachment directories
//!   (`$STATE/<env>/attachments/<thread>`), owned by `threads.id`.
//! - Projectless scratch directories (`$STATE/<env>/scratch/<thread>`), owned
//!   by `threads.cwd` or a registered `projects.path`, swept once older than
//!   the scratch grace window.
//!
//! Managed worktrees are never swept: `.git` is their source of truth, and an
//! explicit deletion removes one once its database change commits.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::SqliteConnection;
use viz_protocol::{BlobDigest, Body, EntryData, Prompt, ThreadId};

use super::{Workspace, blobs::blob_path, db::Database, delegations::Delegation};
use crate::{error::Error, workspace::StoredId};

const RECONCILE_EVERY: Duration = Duration::from_mins(1);
const BLOB_GC_AGE_MS: i64 = 60 * 60 * 1000;
const BLOB_GC_AGE: Duration = Duration::from_millis(BLOB_GC_AGE_MS.unsigned_abs());
const SCRATCH_TTL: Duration = Duration::from_mins(10);

/// Collects every blob digest referenced by SQLite rows.
async fn referenced_blobs(db: &mut SqliteConnection) -> Result<HashSet<String>, Error> {
    let mut referenced = HashSet::new();

    let payload_blobs: Vec<String> = sqlx::query_scalar!(
        r#"SELECT payload_blob AS "payload_blob!" FROM entries WHERE payload_blob IS NOT NULL"#
    )
    .fetch_all(&mut *db)
    .await?;
    referenced.extend(payload_blobs);

    let draft_prompts: Vec<String> = sqlx::query_scalar!("SELECT prompt FROM drafts")
        .fetch_all(&mut *db)
        .await?;
    for raw in draft_prompts {
        collect_prompt_blobs(&raw, &mut referenced)?;
    }

    let run_prompts: Vec<String> = sqlx::query_scalar!("SELECT prompt FROM runs")
        .fetch_all(&mut *db)
        .await?;
    for raw in run_prompts {
        collect_prompt_blobs(&raw, &mut referenced)?;
    }

    let entry_rows: Vec<String> =
        sqlx::query_scalar!("SELECT data FROM entries WHERE kind IN ('prompt', 'transcript')")
            .fetch_all(&mut *db)
            .await?;
    for raw in entry_rows {
        collect_entry_blobs(&raw, &mut referenced)?;
    }

    let delegation_inputs: Vec<String> = sqlx::query_scalar!(
        r#"SELECT input AS "input!" FROM delegated_runs WHERE input IS NOT NULL"#
    )
    .fetch_all(&mut *db)
    .await?;
    for raw in delegation_inputs {
        let delegation: Delegation = super::from_json(&raw)?;
        referenced.extend(delegation.attachments);
    }

    Ok(referenced)
}

fn collect_prompt_blobs(raw: &str, out: &mut HashSet<String>) -> Result<(), Error> {
    let prompt: Prompt = super::from_json(raw)?;
    for attachment in prompt.attachments() {
        out.insert(attachment.id);
    }
    Ok(())
}

fn collect_entry_blobs(raw: &str, out: &mut HashSet<String>) -> Result<(), Error> {
    match super::from_json::<EntryData>(raw)? {
        EntryData::Prompt { prompt } => {
            for attachment in prompt.attachments() {
                out.insert(attachment.id);
            }
        }
        EntryData::Transcript(entry) => {
            if let Body::Media(media) = entry.body
                && let Some(blob) = media.blob
            {
                out.insert(blob.id);
            }
        }
        EntryData::ToolUpdate { .. }
        | EntryData::Run(_)
        | EntryData::Continued
        | EntryData::Resumed
        | EntryData::TaskResult { .. } => {}
    }
    Ok(())
}

/// Deletes `blobs` rows older than `cutoff` that have no references anywhere in
/// SQLite, and returns the digest paths to unlink from disk (both swept rows
/// and stale orphan files missing from `blobs`).
async fn sweep_unreferenced_blobs(
    db: &mut SqliteConnection,
    blobs_root: &Path,
    on_disk: &[DiskBlob],
    cutoff: i64,
) -> Result<Vec<PathBuf>, Error> {
    let all_blobs: HashSet<String> = sqlx::query_scalar!("SELECT id FROM blobs")
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();

    let mut unlink: Vec<PathBuf> = on_disk
        .iter()
        .filter(|disk| disk.stale && !all_blobs.contains(&disk.id))
        .map(|disk| disk.path.clone())
        .collect();

    let old_blobs: Vec<String> =
        sqlx::query_scalar!("SELECT id FROM blobs WHERE created_at < ?1", cutoff)
            .fetch_all(&mut *db)
            .await?;
    if old_blobs.is_empty() {
        return Ok(unlink);
    }

    let referenced = referenced_blobs(db).await?;
    for id in old_blobs {
        if referenced.contains(&id) {
            continue;
        }
        sqlx::query!("DELETE FROM blobs WHERE id = ?1", id)
            .execute(&mut *db)
            .await?;
        unlink.push(blob_path(blobs_root, &id)?);
    }
    Ok(unlink)
}

/// Live workspace references for sweeping attachment and scratch directories.
struct References {
    /// Every thread id, which owns its attachment directory.
    threads: HashSet<String>,
    /// Every project path and thread `cwd`, which keep scratch directories.
    paths: HashSet<PathBuf>,
}

impl References {
    async fn read(db: &mut SqliteConnection) -> Result<Self, Error> {
        let projects: Vec<String> = sqlx::query_scalar!("SELECT path FROM projects")
            .fetch_all(&mut *db)
            .await?;
        let mut references = Self {
            threads: HashSet::new(),
            paths: projects.into_iter().map(PathBuf::from).collect(),
        };
        let threads = sqlx::query!("SELECT id, cwd FROM threads")
            .fetch_all(&mut *db)
            .await?;
        for row in threads {
            references
                .threads
                .insert(ThreadId::from_stored(&row.id)?.to_string());
            references.paths.insert(PathBuf::from(row.cwd));
        }
        Ok(references)
    }
}

/// One well-formed digest file found under `blobs/sha256/`.
struct DiskBlob {
    id: String,
    path: PathBuf,
    /// Whether the file's modification time is older than [`BLOB_GC_AGE`].
    stale: bool,
}

/// What a reconciliation pass lists on disk before reading SQLite references.
struct OnDisk {
    /// Well-formed blob digests on disk.
    blobs: Vec<DiskBlob>,
    /// Old scratch directories, checked against references during the sweep.
    scratch: Vec<ScratchDir>,
    /// Everything else swept unless [`References`] keeps it.
    candidates: Candidates,
}

/// Files and directories swept unless the database references them.
struct Candidates {
    /// Stray files in the blob shards that are not a well-formed digest.
    orphans: Vec<PathBuf>,
    /// Stale temporary upload files older than [`BLOB_GC_AGE`].
    stale_uploads: Vec<PathBuf>,
    /// Materialized attachment directories, by thread id.
    attachments: Vec<(String, PathBuf)>,
}

impl OnDisk {
    /// Lists the workspace's blob, upload, attachment, and scratch files.
    fn scan(dir: &Path, blobs_root: &Path, blob_cutoff: SystemTime) -> io::Result<Self> {
        let mut blobs = Vec::new();
        let mut orphans = Vec::new();
        for (prefix, shard) in list_child_entries(&blobs_root.join("sha256"))? {
            if shard.is_dir() {
                Self::scan_shard(&prefix, &shard, blob_cutoff, &mut blobs, &mut orphans)?;
            }
        }
        let mut stale_uploads = Vec::new();
        for (_, path) in list_child_entries(&blobs_root.join("uploads"))? {
            if is_older_than(&path, blob_cutoff)? {
                stale_uploads.push(path);
            }
        }
        Ok(Self {
            blobs,
            scratch: ScratchDir::list_stale(&dir.join("scratch"))?,
            candidates: Candidates {
                orphans,
                stale_uploads,
                attachments: list_child_entries(&dir.join("attachments"))?,
            },
        })
    }

    /// Sorts one `sha256/<prefix>` shard into digests and stray files.
    fn scan_shard(
        prefix: &str,
        shard: &Path,
        blob_cutoff: SystemTime,
        blobs: &mut Vec<DiskBlob>,
        orphans: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        for (id, path) in list_child_entries(shard)? {
            if BlobDigest::is_valid(&id) && prefix == &id[..2] {
                let stale = is_older_than(&path, blob_cutoff)?;
                blobs.push(DiskBlob { id, path, stale });
            } else {
                orphans.push(path);
            }
        }
        Ok(())
    }
}

impl Candidates {
    /// Removes every candidate the database does not reference.
    fn sweep(self, references: &References) {
        for path in self.orphans {
            sweep(&path, "orphaned blob file");
        }
        for path in self.stale_uploads {
            sweep(&path, "stale temporary upload");
        }
        for (name, path) in self.attachments {
            if !references.threads.contains(&name) {
                sweep(&path, "orphaned attachment directory");
            }
        }
    }
}

/// Why startup reconciliation stopped.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error("collecting unreferenced files")]
    Read(#[source] Error),
}

/// Uses the same rows and collection rules before and after restart.
pub(super) async fn reconcile_startup(
    dir: &Path,
    blobs_root: &Path,
    db: &Database,
) -> Result<(), ReconcileError> {
    collect(dir, blobs_root, db, None)
        .await
        .map_err(ReconcileError::Read)
}

impl Workspace {
    /// Reconciles the workspace's files and checkouts until shutdown.
    pub(super) async fn reconcile_forever(self: Arc<Self>) {
        loop {
            self.reconcile_periodic().await;
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = tokio::time::sleep(RECONCILE_EVERY) => {},
            }
        }
    }

    /// Collects unreferenced blobs and orphaned directories.
    pub(super) async fn reconcile_periodic(&self) {
        if !self.identity.matches(self.state.database()) {
            tracing::error!(
                database = %self.state.database().display(),
                "the workspace database is no longer the file opened at startup; \
                 skipping cleanup until the server restarts"
            );
            return;
        }
        if let Err(error) = collect(
            &self.dir,
            self.blobs.root(),
            &self.db,
            Some(&self.reservations),
        )
        .await
        {
            tracing::warn!(error = %viz_rpc::Report(&error), "collecting workspace files");
        }
    }
}

async fn collect(
    dir: &Path,
    blobs_root: &Path,
    db: &Database,
    reservations: Option<&super::reservations::Reservations>,
) -> Result<(), Error> {
    let blob_cutoff_time = SystemTime::now()
        .checked_sub(BLOB_GC_AGE)
        .unwrap_or(UNIX_EPOCH);
    let blob_cutoff_ms = super::now() - BLOB_GC_AGE_MS;

    let scan_dir = dir.to_owned();
    let scan_blobs = blobs_root.to_owned();
    let OnDisk {
        blobs,
        scratch,
        candidates,
    } = tokio::task::spawn_blocking(move || OnDisk::scan(&scan_dir, &scan_blobs, blob_cutoff_time))
        .await
        .map_err(Error::worker("orphan scan"))?
        .map_err(Error::storage("listing files for collection"))?;

    let gc_root = blobs_root.to_owned();
    let unlink_blobs = db
        .write(async move |tx| sweep_unreferenced_blobs(tx, &gc_root, &blobs, blob_cutoff_ms).await)
        .await?;

    let references = db.read(async |db| References::read(db).await).await?;
    let mut scratch = scratch;
    let mut held = Vec::new();
    if let Some(reservations) = reservations {
        let mut retained = Vec::with_capacity(scratch.len());
        for dir in scratch {
            match reservations.acquire(dir.path.clone()).await {
                Ok(reservation) => {
                    held.push(reservation);
                    retained.push(dir);
                }
                Err(super::reservations::ReservationError::Busy(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        scratch = retained;
    }

    tokio::task::spawn_blocking(move || {
        // Re-check mtime before unlinking so a concurrent PutBlob that
        // refreshed the same digest with a new file is never removed.
        for path in unlink_blobs {
            match is_older_than(&path, blob_cutoff_time) {
                Ok(true) => sweep(&path, "unreferenced blob"),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "checking blob age before unlink");
                }
            }
        }
        candidates.sweep(&references);
        for dir in scratch {
            if !dir.is_used(&references.paths) {
                sweep(&dir.path, "orphaned scratch directory");
            }
        }
        drop(held);
    })
    .await
    .map_err(Error::worker("orphan sweep"))
}

/// A scratch directory old enough to sweep if nothing uses it.
struct ScratchDir {
    path: PathBuf,
    /// The resolved path, so a symlinked state directory still matches the
    /// `cwd` a thread recorded.
    canonical: PathBuf,
}

impl ScratchDir {
    /// The directories under `root` last modified before [`SCRATCH_TTL`].
    fn list_stale(root: &Path) -> io::Result<Vec<Self>> {
        let cutoff = SystemTime::now()
            .checked_sub(SCRATCH_TTL)
            .unwrap_or(UNIX_EPOCH);
        let mut stale = Vec::new();
        for (_, path) in list_child_entries(root)? {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.file_type().is_dir() || metadata.modified()? >= cutoff {
                continue;
            }
            let canonical = match fs::canonicalize(&path) {
                Ok(canonical) => canonical,
                Err(error) if error.kind() == io::ErrorKind::NotFound => path.clone(),
                Err(error) => return Err(error),
            };
            stale.push(Self { path, canonical });
        }
        Ok(stale)
    }

    /// Whether a thread or project runs in or below this directory.
    fn is_used(&self, live_paths: &HashSet<PathBuf>) -> bool {
        live_paths
            .iter()
            .any(|live| live.starts_with(&self.path) || live.starts_with(&self.canonical))
    }
}

fn is_older_than(path: &Path, cutoff: SystemTime) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.modified()? < cutoff),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn list_child_entries(root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Ok(name) = entry.file_name().into_string() {
            out.push((name, entry.path()));
        }
    }
    Ok(out)
}

fn remove_path(path: &Path) -> io::Result<()> {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sweep(path: &Path, label: &str) {
    if let Err(error) = remove_path(path) {
        tracing::warn!(path = %path.display(), %error, "removing {label}");
    }
}
