//! Reconciliation of the files and checkouts the workspace database owns.
//!
//! SQLite is the single source of truth for:
//! - Content-addressed blobs (`$STATE/<env>/blobs/sha256/<ab>/<hex>`), kept
//!   while `thread_attachments`, a transcript payload or a preview references
//!   them.
//! - Materialized read-only harness attachment directories
//!   (`$STATE/<env>/attachments/<thread>`), owned by `threads.id`.
//! - Projectless scratch directories (`$STATE/<env>/scratch/<dir>`), owned by
//!   `threads.cwd` or a registered `projects.path`.
//!
//! Managed worktrees are removed only for explicit deletion intents recorded
//! in `worktree_releases` and only while Git permits clean removal.
//!
//! [`ResourceLeases`] protects in-flight creations (blobs being written or
//! staged, and scratch directories prepared outside the database) so
//! reconciliation never races an operation that has yet to commit.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension as _};
use tokio::sync::{RwLock, RwLockReadGuard};
use viz_protocol::ThreadId;

use super::{Workspace, db::Database, store, worktree};
use crate::error::Error;

const RECONCILE_EVERY: Duration = Duration::from_mins(1);
const CLIENT_STAGE_TTL: Duration = Duration::from_secs(600);
/// File previews are memoized by a revision that stops being requested once
/// the file changes, so age bounds them. Attachment previews go with their
/// source blob through the foreign key instead.
const FILE_PREVIEW_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Deletes blob rows nothing references and no lease holds, then returns the
/// blobs that remain. A preview goes once the blob it previews has.
fn collect_blob_rows(db: &Connection, active: &HashSet<String>) -> Result<HashSet<String>, Error> {
    db.execute(
        "DELETE FROM previews
         WHERE source_file IS NOT NULL AND created_at < ?1",
        [store::now() - FILE_PREVIEW_TTL_MS],
    )?;
    loop {
        let orphans = db
            .prepare_cached(
                "SELECT id FROM blobs
                 WHERE NOT EXISTS (SELECT 1 FROM thread_attachments WHERE blob = blobs.id)
                   AND NOT EXISTS (SELECT 1 FROM previews WHERE previews.blob = blobs.id)
                   AND NOT EXISTS (SELECT 1 FROM entries WHERE payload_blob = blobs.id)",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut deleted = 0;
        for id in orphans.iter().filter(|id| !active.contains(*id)) {
            deleted += db.execute("DELETE FROM blobs WHERE id = ?1", [id])?;
        }
        if deleted == 0 {
            break;
        }
    }
    known_blobs(db)
}

fn known_blobs(db: &Connection) -> Result<HashSet<String>, Error> {
    Ok(db
        .prepare_cached("SELECT id FROM blobs")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// In-memory lease registry preventing background reconciliation from removing
/// external resources whose owning SQLite rows have not committed yet.
#[derive(Debug, Default)]
pub(crate) struct ResourceLeases {
    state: Mutex<LeaseState>,
    blob_files: Arc<RwLock<()>>,
}

#[derive(Debug, Default)]
struct LeaseState {
    blobs: HashMap<String, usize>,
    client_staged_blobs: HashMap<(String, String), Instant>,
    scratch_dirs: HashMap<PathBuf, usize>,
}

impl LeaseState {
    fn expire_stages(&mut self) {
        self.client_staged_blobs
            .retain(|_, when| when.elapsed() < CLIENT_STAGE_TTL);
    }

    fn active_blobs(&self) -> HashSet<&str> {
        self.blobs
            .keys()
            .chain(self.client_staged_blobs.keys().map(|(_, blob)| blob))
            .map(String::as_str)
            .collect()
    }
}

/// RAII lease keeping a staged blob immune from garbage collection until its
/// referencing SQLite transaction commits or rolls back.
#[derive(Debug)]
pub(crate) struct BlobPermit {
    blob: String,
    leases: Arc<ResourceLeases>,
}

impl Drop for BlobPermit {
    fn drop(&mut self) {
        let mut state = self.leases.lock();
        let map = &mut state.blobs;
        if let Some(count) = map.get_mut(&self.blob) {
            if *count <= 1 {
                map.remove(&self.blob);
            } else {
                *count -= 1;
            }
        }
        drop(state);
    }
}

/// RAII lease keeping a newly created scratch directory immune from background
/// orphan sweeping until its thread commits to SQLite or is discarded.
#[derive(Debug)]
pub(crate) struct ScratchPermit {
    path: PathBuf,
    leases: Arc<ResourceLeases>,
}

impl Drop for ScratchPermit {
    fn drop(&mut self) {
        let mut state = self.leases.lock();
        let map = &mut state.scratch_dirs;
        if let Some(count) = map.get_mut(&self.path) {
            if *count <= 1 {
                map.remove(&self.path);
            } else {
                *count -= 1;
            }
        }
        drop(state);
    }
}

impl ResourceLeases {
    fn lock(&self) -> MutexGuard<'_, LeaseState> {
        self.state.lock().expect("workspace lock poisoned")
    }

    /// Keeps files reachable from a transcript snapshot openable until the
    /// snapshot's reader has finished using them.
    pub(super) async fn read_blob_files(&self) -> RwLockReadGuard<'_, ()> {
        self.blob_files.read().await
    }

    /// Acquires a permit before checking for or publishing the digest on disk.
    pub(crate) async fn lease_blob(self: &Arc<Self>, blob_id: &str) -> BlobPermit {
        let _files = self.blob_files.read().await;
        *self.lock().blobs.entry(blob_id.to_owned()).or_insert(0) += 1;
        BlobPermit {
            blob: blob_id.to_owned(),
            leases: Arc::clone(self),
        }
    }

    /// Keeps a content-plane stage alive for the authenticated principal.
    pub(crate) fn mark_client_staged(&self, principal_key: &str, blob_id: &str) {
        let mut state = self.lock();
        state.expire_stages();
        state.client_staged_blobs.insert(
            (principal_key.to_owned(), blob_id.to_owned()),
            Instant::now(),
        );
    }

    /// Returns whether the principal holds an unexpired stage lease.
    pub(crate) fn has_client_stage(&self, principal_key: &str, blob_id: &str) -> bool {
        let mut state = self.lock();
        state.expire_stages();
        state
            .client_staged_blobs
            .contains_key(&(principal_key.to_owned(), blob_id.to_owned()))
    }

    /// Acquires an orphan-sweep lease before creating a scratch directory.
    pub(crate) fn lease_scratch(self: &Arc<Self>, path: PathBuf) -> ScratchPermit {
        *self.lock().scratch_dirs.entry(path.clone()).or_insert(0) += 1;
        ScratchPermit {
            path,
            leases: Arc::clone(self),
        }
    }

    /// Blobs a lease protects: being written, or staged by a client.
    fn active_blobs(&self) -> HashSet<String> {
        let mut state = self.lock();
        state.expire_stages();
        state
            .active_blobs()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn is_scratch_leased(&self, path: &Path) -> bool {
        self.lock().scratch_dirs.contains_key(path)
    }
}

fn live_workspace_paths(db: &Connection) -> Result<(HashSet<String>, HashSet<PathBuf>), Error> {
    let mut live_threads = HashSet::new();
    let mut live_paths: HashSet<PathBuf> = db
        .prepare_cached("SELECT path FROM projects")?
        .query_map([], |row| row.get::<_, String>(0))?
        .map(|path| path.map(PathBuf::from))
        .collect::<rusqlite::Result<_>>()?;
    let mut threads = db.prepare_cached("SELECT id, cwd FROM threads")?;
    for row in threads.query_map([], |row| {
        Ok((row.get::<_, ThreadId>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, cwd) = row?;
        live_threads.insert(id.to_string());
        live_paths.insert(PathBuf::from(cwd));
    }
    Ok((live_threads, live_paths))
}

/// A blob directory that could not be read while sweeping.
#[derive(Debug, thiserror::Error)]
#[error("reading {path}")]
pub struct SweepError {
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

/// Why startup reconciliation stopped.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error("reading what the database references")]
    Read(#[source] Error),
    #[error(transparent)]
    Sweep(#[from] SweepError),
    #[error("the startup sweep panicked")]
    Panicked(#[source] tokio::task::JoinError),
}

/// Startup reconciliation, before serving traffic: removes leftover temp
/// files, blob files with no row, materialized attachment directories of
/// deleted threads, and scratch directories no thread or project uses.
pub(super) async fn reconcile_startup(
    dir: &Path,
    blobs_root: &Path,
    db: &Database,
) -> Result<(), ReconcileError> {
    let (known, live_threads, live_paths) = db
        .read(|db| {
            let (live_threads, live_paths) = live_workspace_paths(db)?;
            Ok((known_blobs(db)?, live_threads, live_paths))
        })
        .await
        .map_err(ReconcileError::Read)?;
    let dir = dir.to_owned();
    let blobs_root = blobs_root.to_owned();
    tokio::task::spawn_blocking(move || {
        reconcile_blob_dir(&blobs_root.join("sha256"), &known, None)?;
        sweep_upload_temps(&blobs_root.join("uploads"));
        sweep_attachment_dirs(&dir.join("attachments"), &live_threads);
        sweep_scratch_dirs(&dir.join("scratch"), &live_paths);
        Ok(())
    })
    .await
    .map_err(ReconcileError::Panicked)?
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

    /// Runs every periodic cleanup: released worktrees, unreferenced blobs, and
    /// orphaned attachment and scratch directories.
    pub(super) async fn reconcile_periodic(&self) {
        if let Err(error) = self.release_worktrees().await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "releasing deleted thread worktrees"
            );
        }
        if !self.identity.matches(self.state.database()) {
            tracing::error!(
                database = %self.state.database().display(),
                "the workspace database is no longer the file opened at startup; \
                 skipping cleanup until the server restarts"
            );
            return;
        }
        if let Err(error) = self.gc_blobs().await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "collecting unreferenced attachment blobs"
            );
        }
        if let Err(error) = self.sweep_orphan_directories().await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "sweeping orphaned workspace directories"
            );
        }
    }

    /// Deletes blobs nothing references, rows first and then their files.
    ///
    /// Readers hold the file gate while they open blobs, and may record a new
    /// preview meanwhile, so collection takes the gate only when it is free and
    /// otherwise waits for the next pass. A file written under a lease is
    /// spared until the lease ends, whether or not its reference committed.
    async fn gc_blobs(&self) -> Result<(), Error> {
        let Ok(files) = Arc::clone(&self.leases.blob_files).try_write_owned() else {
            return Ok(());
        };
        // The gate keeps new leases out, so leases can only end from here on:
        // one taken before collection also spares a blob whose row commits
        // after collection read the rest.
        let active = Arc::new(self.leases.active_blobs());
        let rows = Arc::clone(&active);
        let known = self
            .db
            .write(move |tx| collect_blob_rows(tx, &rows))
            .await?;
        let root = self.blobs.root().join("sha256");
        tokio::task::spawn_blocking(move || {
            let _files = files;
            reconcile_blob_dir(&root, &known, Some(&active))
        })
        .await
        .map_err(Error::worker("blob collector"))?
        .map_err(Error::from)
    }

    /// Resumes explicit worktree removals left pending by interruption.
    pub(super) async fn release_worktrees(&self) -> Result<(), Error> {
        let paths = self
            .db
            .read(|db| {
                Ok(db
                    .prepare("SELECT path FROM worktree_releases")?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        for path in paths {
            let reservations = Arc::clone(&self.reservations);
            let workers = Arc::clone(&self.workers);
            let unused = path.clone();
            let reservation = self
                .db
                .write(move |tx| {
                    match Self::require_unused(tx, &unused, None) {
                        Ok(()) => {}
                        Err(Error::Placement(
                            crate::workspace::decisions::placement::Rejection::InUse { .. },
                        )) => {
                            tx.execute("DELETE FROM worktree_releases WHERE path = ?1", [&unused])?;
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    }
                    Ok(Some(reservations.reserve(&workers, Path::new(&unused))?))
                })
                .await;
            match reservation {
                Ok(Some(_reservation)) => {
                    if let Err(error) = self.remove_released_worktree(&path).await {
                        tracing::warn!(%path, error = &error as &dyn std::error::Error, "removing a deleted thread's worktree");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%path, error = &error as &dyn std::error::Error, "reserving a worktree for cleanup");
                }
            }
        }
        Ok(())
    }

    /// Removes an explicitly released worktree while the caller holds its
    /// exclusive reservation. An already absent checkout completes the intent.
    pub(super) async fn remove_released_worktree(&self, path: &str) -> Result<(), Error> {
        let path = path.to_owned();
        let read = path.clone();
        let token = self
            .db
            .read(move |db| {
                Ok(db
                    .query_row(
                        "SELECT token FROM worktree_releases WHERE path = ?1",
                        [read],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?)
            })
            .await?;
        let Some(token) = token else {
            return Ok(());
        };
        worktree::remove_released(&self.worktrees, &path, &token).await?;
        self.db
            .write(move |tx| {
                tx.execute("DELETE FROM worktree_releases WHERE path = ?1", [path])?;
                Ok(())
            })
            .await
    }

    /// Reconciles `attachments/<thread>` and `scratch/<dir>` against SQLite.
    ///
    /// Disk is listed first and leases checked before SQLite is read, so a
    /// directory created concurrently is either leased or already committed
    /// when the database is read.
    async fn sweep_orphan_directories(&self) -> Result<(), Error> {
        let attachments_root = self.dir.join("attachments");
        let scratch_root = self.dir.join("scratch");
        let leases = Arc::clone(&self.leases);
        let (attachment_candidates, scratch_candidates) = tokio::task::spawn_blocking(move || {
            let attachments = list_child_entries(&attachments_root);
            let scratch: Vec<PathBuf> = list_child_entries(&scratch_root)
                .into_iter()
                .map(|(_, path)| path)
                .filter(|path| {
                    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                    !leases.is_scratch_leased(&canonical)
                })
                .collect();
            (attachments, scratch)
        })
        .await
        .map_err(Error::worker("orphan scan"))?;
        if attachment_candidates.is_empty() && scratch_candidates.is_empty() {
            return Ok(());
        }
        let (live_threads, live_paths) = self.db.read(live_workspace_paths).await?;
        let leases = Arc::clone(&self.leases);
        tokio::task::spawn_blocking(move || {
            for (name, path) in attachment_candidates {
                if !live_threads.contains(&name) {
                    remove_path(&path, "orphaned attachment directory");
                }
            }
            for path in scratch_candidates {
                let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if !live_paths
                    .iter()
                    .any(|live| live.starts_with(&path) || live.starts_with(&canonical))
                    && !leases.is_scratch_leased(&canonical)
                {
                    remove_path(&path, "orphaned scratch directory");
                }
            }
        })
        .await
        .map_err(Error::worker("orphan sweep"))?;
        Ok(())
    }
}

/// Unlinks blob files with no row, and temporary files, except what `active`
/// leases protect. At startup (`active` absent) nothing is in flight.
fn reconcile_blob_dir(
    sha_dir: &Path,
    known: &HashSet<String>,
    active: Option<&HashSet<String>>,
) -> Result<(), SweepError> {
    let failed = |path: &Path| {
        let path = path.to_owned();
        move |source| SweepError { path, source }
    };
    let entries = match fs::read_dir(sha_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(failed(sha_dir)(source)),
    };
    for shard in entries {
        let shard = shard.map_err(failed(sha_dir))?;
        let shard_path = shard.path();
        if !shard.file_type().map_err(failed(&shard_path))?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&shard_path).map_err(failed(&shard_path))? {
            let entry = entry.map_err(failed(&shard_path))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let removable = if name.starts_with(".viz-tmp-") {
                active.is_none()
            } else {
                !known.contains(name) && active.is_none_or(|active| !active.contains(name))
            };
            if removable {
                remove_path(&entry.path(), "unreferenced blob");
            }
        }
    }
    Ok(())
}

fn sweep_upload_temps(root: &Path) {
    for (_, path) in list_child_entries(root) {
        remove_path(&path, "orphaned startup upload temporary file");
    }
}

fn sweep_attachment_dirs(root: &Path, live_threads: &HashSet<String>) {
    for (name, path) in list_child_entries(root) {
        if !live_threads.contains(&name) {
            remove_path(&path, "orphaned startup attachment directory");
        }
    }
}

fn sweep_scratch_dirs(root: &Path, live_paths: &HashSet<PathBuf>) {
    for (_, path) in list_child_entries(root) {
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !live_paths
            .iter()
            .any(|live| live.starts_with(&path) || live.starts_with(&canonical))
        {
            remove_path(&path, "orphaned startup scratch directory");
        }
    }
}

fn list_child_entries(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if let Ok(name) = entry.file_name().into_string() {
            out.push((name, entry.path()));
        }
    }
    out
}

fn remove_path(path: &Path, label: &str) {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(error) = result
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = &error as &dyn std::error::Error, "removing {label}");
    }
}
