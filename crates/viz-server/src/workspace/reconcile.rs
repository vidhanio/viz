//! Reconciliation of the files and checkouts the workspace database owns.
//!
//! SQLite is the single source of truth for:
//! - Content-addressed blobs (`$STATE/<env>/blobs/sha256/<ab>/<hex>`), kept
//!   while `thread_attachments`, a transcript payload or a preview references
//!   them.
//! - Materialized read-only harness attachment directories
//!   (`$STATE/<env>/attachments/<thread>`), owned by `threads.id`.
//! - Projectless scratch directories (`$STATE/<env>/scratch/<thread>`), owned
//!   by `threads.cwd` or a registered `projects.path`. An unowned one is swept
//!   only once its modification time is older than the staging TTL, which
//!   covers a launch between creating the directory and committing its row.
//!
//! Managed worktrees are never swept: `.git` is their source of truth, and an
//! explicit deletion removes one once its database change commits.
//!
//! Blob stages protect uploads until a transaction adopts them or their TTL
//! expires.
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::SqliteConnection;
use viz_protocol::{BlobDigest, ThreadId};

use super::{Workspace, blobs::blob_path, db::Database};
use crate::{error::Error, workspace::StoredId};

const RECONCILE_EVERY: Duration = Duration::from_mins(1);
const STAGE_TTL_MS: i64 = 10 * 60 * 1000;
const STAGE_TTL: Duration = Duration::from_millis(STAGE_TTL_MS.unsigned_abs());

pub(super) fn stage_cutoff() -> i64 {
    super::now() - STAGE_TTL_MS
}
/// File previews are memoized by a revision that stops being requested once
/// the file changes, so age bounds them. Attachment previews go with their
/// source blob through the foreign key instead.
const FILE_PREVIEW_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Plans deletion of unreferenced digests, including files that never acquired
/// a blob row. Removing a source cascades to its previews and can release
/// further blobs in the same transaction.
async fn plan_collection(
    db: &mut SqliteConnection,
    on_disk: &[String],
) -> Result<Vec<String>, Error> {
    let cutoff = stage_cutoff();
    sqlx::query!("DELETE FROM blob_stages WHERE created_at < ?1", cutoff)
        .execute(&mut *db)
        .await?;
    let preview_cutoff = super::now() - FILE_PREVIEW_TTL_MS;
    sqlx::query!(
        "DELETE FROM previews WHERE source_file IS NOT NULL AND created_at < ?1",
        preview_cutoff,
    )
    .execute(&mut *db)
    .await?;
    loop {
        let ids: Vec<String> = sqlx::query_scalar!(
            "DELETE FROM blobs
             WHERE NOT EXISTS (SELECT 1 FROM thread_attachments WHERE blob = blobs.id)
               AND NOT EXISTS (SELECT 1 FROM previews WHERE previews.blob = blobs.id)
               AND NOT EXISTS (SELECT 1 FROM entries WHERE payload_blob = blobs.id)
               AND NOT EXISTS (SELECT 1 FROM blob_stages WHERE blob = blobs.id)
             RETURNING id",
        )
        .fetch_all(&mut *db)
        .await?;
        if ids.is_empty() {
            break;
        }
        for id in ids {
            let id_value = id;
            sqlx::query!("INSERT INTO blob_collections (id) VALUES (?1)", id_value,)
                .execute(&mut *db)
                .await?;
        }
    }
    let on_disk_json = super::json(on_disk)?;
    sqlx::query!(
        "INSERT OR IGNORE INTO blob_collections (id)
         SELECT value FROM json_each(?1) AS disk
         WHERE NOT EXISTS (SELECT 1 FROM blobs WHERE id = disk.value)
           AND NOT EXISTS (SELECT 1 FROM blob_stages WHERE blob = disk.value)",
        on_disk_json,
    )
    .execute(&mut *db)
    .await?;
    Ok(sqlx::query_scalar!("SELECT id FROM blob_collections")
        .fetch_all(db)
        .await?)
}

/// What the database still references, read after blob collection.
struct References {
    /// Upload stages a transaction has not adopted yet.
    stages: HashSet<String>,
    /// Every thread id, which owns its attachment directory.
    threads: HashSet<String>,
    /// Every project path and thread `cwd`, which keep scratch directories.
    paths: HashSet<PathBuf>,
}

impl References {
    async fn read(db: &mut SqliteConnection) -> Result<Self, Error> {
        let stages: Vec<String> = sqlx::query_scalar!("SELECT id FROM blob_stages")
            .fetch_all(&mut *db)
            .await?;
        let projects: Vec<String> = sqlx::query_scalar!("SELECT path FROM projects")
            .fetch_all(&mut *db)
            .await?;
        let mut references = Self {
            stages: stages.into_iter().collect(),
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

/// What a collection pass lists on disk before reading any references.
struct OnDisk {
    /// Well-formed blob digests; SQLite decides which are unreferenced.
    digests: Vec<String>,
    /// Old scratch directories, checked against references during the sweep.
    scratch: Vec<ScratchDir>,
    /// Everything else swept unless [`References`] keeps it.
    candidates: Candidates,
}

/// Files and directories swept unless the database references them.
struct Candidates {
    /// Files in the blob shards that are not a well-formed digest.
    orphans: Vec<PathBuf>,
    /// Staged uploads, by stage id.
    uploads: Vec<(String, PathBuf)>,
    /// Materialized attachment directories, by thread id.
    attachments: Vec<(String, PathBuf)>,
}

impl OnDisk {
    /// Lists the workspace's blob, upload, attachment, and scratch files.
    fn scan(dir: &Path, blobs: &Path) -> io::Result<Self> {
        let mut digests = Vec::new();
        let mut orphans = Vec::new();
        for (prefix, shard) in list_child_entries(&blobs.join("sha256"))? {
            if shard.is_dir() {
                Self::scan_shard(&prefix, &shard, &mut digests, &mut orphans)?;
            }
        }
        Ok(Self {
            digests,
            scratch: ScratchDir::list_stale(&dir.join("scratch"))?,
            candidates: Candidates {
                orphans,
                uploads: list_child_entries(&blobs.join("uploads"))?,
                attachments: list_child_entries(&dir.join("attachments"))?,
            },
        })
    }

    /// Sorts one `sha256/<prefix>` shard into digests and stray files.
    fn scan_shard(
        prefix: &str,
        shard: &Path,
        digests: &mut Vec<String>,
        orphans: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        for (id, path) in list_child_entries(shard)? {
            if BlobDigest::is_valid(&id) && prefix == &id[..2] {
                digests.push(id);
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
            sweep(&path, "orphaned blob temporary");
        }
        for (name, path) in self.uploads {
            if !references.stages.contains(&name) {
                sweep(&path, "unreferenced upload");
            }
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

/// Reused digest paths need an intent to exclude a new publisher while the
/// unlink runs. Unique paths are listed before taking their reference snapshot.
async fn collect(
    dir: &Path,
    blobs: &Path,
    db: &Database,
    reservations: Option<&super::reservations::Reservations>,
) -> Result<(), Error> {
    let scan_dir = dir.to_owned();
    let scan_blobs = blobs.to_owned();
    let OnDisk {
        digests,
        scratch,
        candidates,
    } = tokio::task::spawn_blocking(move || OnDisk::scan(&scan_dir, &scan_blobs))
        .await
        .map_err(Error::worker("orphan scan"))?
        .map_err(Error::storage("listing files for collection"))?;
    let intents = db
        .write(async move |tx| plan_collection(tx, &digests).await)
        .await?;
    finish_collection(blobs, db, intents).await?;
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

async fn finish_collection(root: &Path, db: &Database, intents: Vec<String>) -> Result<(), Error> {
    if intents.is_empty() {
        return Ok(());
    }
    let root = root.to_owned();
    let completed = tokio::task::spawn_blocking(move || {
        let mut completed = Vec::new();
        for id in intents {
            let path = blob_path(&root, &id)?;
            match remove_path(&path) {
                Ok(()) => completed.push(id),
                Err(error) => tracing::warn!(%id, %error, "collecting blob"),
            }
        }
        Ok::<_, Error>(completed)
    })
    .await
    .map_err(Error::worker("blob collection"))??;
    if !completed.is_empty() {
        db.write(async move |tx| {
            let completed_json = super::json(&completed)?;
            sqlx::query!(
                "DELETE FROM blob_collections
                 WHERE id IN (SELECT value FROM json_each(?1))",
                completed_json,
            )
            .execute(&mut **tx)
            .await?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// A scratch directory old enough to sweep if nothing uses it.
struct ScratchDir {
    path: PathBuf,
    /// The resolved path, so a symlinked state directory still matches the
    /// `cwd` a thread recorded.
    canonical: PathBuf,
}

impl ScratchDir {
    /// The directories under `root` last modified before the staging TTL.
    fn list_stale(root: &Path) -> io::Result<Vec<Self>> {
        let cutoff = SystemTime::now()
            .checked_sub(STAGE_TTL)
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
