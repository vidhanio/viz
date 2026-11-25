//! Unified convergent reconciliation for external on-disk and Git resources
//! owned by the workspace SQLite database.
//!
//! SQLite is the single source of truth for:
//! - Content-addressed blobs (`$STATE/<env>/blobs/sha256/<ab>/<hex>`)
//!   referenced by `blobs` and `thread_attachments`.
//! - Materialized read-only harness attachment directories
//!   (`$STATE/<env>/attachments/<thread>`), owned by `threads.id`.
//! - Projectless scratch directories (`$STATE/<env>/scratch/<dir>`), owned by
//!   `threads.cwd` or promoted `projects.path`.
//! - Deleted-thread Git checkpoint refs queued in `checkpoint_releases`.
//!
//! Managed worktrees are removed only for explicit deletion intents recorded
//! in `worktree_releases` and only while Git permits clean removal.
//!
//! [`ResourceLeases`] protects in-flight creations (blobs being staged, peer
//! blobs awaiting `task.receive`, and scratch directories prepared outside the
//! database lock) so periodic reconciliation can never race a committing
//! operation.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use rusqlite::OptionalExtension as _;
use viz_fs::{FsError, Root};

use super::{
    Workspace, blobs,
    sql::{Database, exec, immediate, rows},
    worktree,
};
use crate::error::Error;

const PEER_STAGE_TTL: Duration = Duration::from_secs(300);
const CLIENT_STAGE_TTL: Duration = Duration::from_secs(600);

/// In-memory lease registry preventing background reconciliation from removing
/// external resources whose owning SQLite rows have not committed yet.
#[derive(Debug, Default)]
pub(crate) struct ResourceLeases {
    state: Mutex<LeaseState>,
}

#[derive(Debug, Default)]
struct LeaseState {
    blobs: HashMap<String, usize>,
    peer_staged_blobs: HashMap<String, Instant>,
    client_staged_blobs: HashMap<(String, String), Instant>,
    scratch_dirs: HashMap<PathBuf, usize>,
}

impl LeaseState {
    fn expire_stages(&mut self) {
        self.peer_staged_blobs
            .retain(|_, when| when.elapsed() < PEER_STAGE_TTL);
        self.client_staged_blobs
            .retain(|_, when| when.elapsed() < CLIENT_STAGE_TTL);
    }

    fn active_blobs(&self) -> HashSet<&str> {
        self.blobs
            .keys()
            .chain(self.peer_staged_blobs.keys())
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
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Acquires a permit before checking for or publishing the digest on disk.
    pub(crate) fn lease_blob(self: &Arc<Self>, blob_id: &str) -> BlobPermit {
        *self.lock().blobs.entry(blob_id.to_owned()).or_insert(0) += 1;
        BlobPermit {
            blob: blob_id.to_owned(),
            leases: Arc::clone(self),
        }
    }

    /// Keeps a peer upload alive until task admission can claim it.
    pub(crate) fn mark_peer_staged(&self, blob_id: &str) {
        let mut state = self.lock();
        state.expire_stages();
        state
            .peer_staged_blobs
            .insert(blob_id.to_owned(), Instant::now());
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

    fn is_scratch_leased(&self, path: &Path) -> bool {
        self.lock().scratch_dirs.contains_key(path)
    }
}

/// Startup reconciliation executed before serving traffic: removes leftover
/// temp files, orphaned blob files absent from `blobs`, materialized
/// attachment directories for deleted threads, and orphaned scratch
/// directories not referenced by any thread or promoted project.
pub(super) async fn reconcile_startup(
    dir: &Path,
    blobs_root: &Path,
    db: &Database,
) -> anyhow::Result<()> {
    let (known_blobs, live_threads, live_paths) = db
        .read_snapshot(|tx| {
            let known_blobs: HashSet<String> = rows(tx, "SELECT id FROM blobs", [])?
                .map(|mut row| row.str(0))
                .collect::<Result<_, _>>()?;
            let live_threads: HashSet<String> = rows(tx, "SELECT id FROM threads", [])?
                .map(|row| Ok(row.id::<viz_protocol::ThreadId>(0)?.to_string()))
                .collect::<Result<_, Error>>()?;
            let mut live_paths = HashSet::new();
            for mut row in rows(
                tx,
                "SELECT cwd FROM threads UNION SELECT path FROM projects",
                [],
            )? {
                live_paths.insert(PathBuf::from(row.str(0)?));
            }
            Ok((known_blobs, live_threads, live_paths))
        })
        .await?;
    let dir = dir.to_owned();
    let blobs_root = blobs_root.to_owned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        reconcile_blob_dir(&blobs_root.join("sha256"), &known_blobs)?;
        sweep_upload_temps(&blobs_root.join("uploads"));
        sweep_attachment_dirs(&dir.join("attachments"), &live_threads);
        sweep_scratch_dirs(&dir.join("scratch"), &live_paths);
        Ok(())
    })
    .await??;
    Ok(())
}

impl Workspace {
    /// Runs every convergent external-resource cleanup pass in one cycle:
    /// deleted-thread checkpoint refs, unreferenced blobs, orphaned
    /// materialized attachment directories, and orphaned scratch directories.
    pub(super) async fn reconcile_periodic(&self) {
        if let Err(error) = self.release_checkpoints().await {
            tracing::warn!(%error, "releasing deleted thread checkpoints");
        }
        if let Err(error) = self.release_worktrees().await {
            tracing::warn!(%error, "releasing deleted thread worktrees");
        }
        if let Err(error) = self.gc_blobs().await {
            tracing::warn!(%error, "collecting unreferenced attachment blobs");
        }
        if let Err(error) = self.sweep_orphan_directories().await {
            tracing::warn!(%error, "sweeping orphaned workspace directories");
        }
    }

    /// Holds the lease lock across metadata commit and unlink. A publisher
    /// acquires its permit before adopting a file and retains it through
    /// publication.
    async fn gc_blobs(&self) -> Result<(), Error> {
        let leases = Arc::clone(&self.leases);
        let root_path = self.blobs.root().to_owned();
        self.db.write(move |conn| {
            let root = Root::open(&root_path)
                .map_err(|error| Error::unavailable(format!("opening blob store: {error}")))?;
            let mut state = leases.lock();
            state.expire_stages();
            let active = state.active_blobs();
            let tx = immediate(conn)?;
            for _ in 0..2 {
                let candidates = tx.prepare_cached(
                    "SELECT id FROM blobs
                     WHERE NOT EXISTS (SELECT 1 FROM thread_attachments WHERE blob = blobs.id)
                       AND NOT EXISTS (SELECT 1 FROM blobs AS parent WHERE parent.preview = blobs.id)
                       AND NOT EXISTS (SELECT 1 FROM projects WHERE icon_blob = blobs.id OR json_extract(settings, '$.icon.blob') = blobs.id)",
                )?.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut deleted = 0;
                for id in candidates {
                    if active.contains(id.as_str()) {
                        continue;
                    }
                    exec(&tx, "DELETE FROM blobs WHERE id = ?1", [id.as_str().into()])?;
                    exec(
                        &tx,
                        "INSERT OR IGNORE INTO blob_releases (id) VALUES (?1)",
                        [id.into()],
                    )?;
                    deleted += 1;
                }
                if deleted == 0 {
                    break;
                }
            }
            exec(&tx, "DELETE FROM blob_releases WHERE id IN (SELECT id FROM blobs)", [])?;
            tx.commit()?;

            let tx = immediate(conn)?;
            for mut row in rows(&tx, "SELECT id FROM blob_releases", [])? {
                let id = row.str(0)?;
                if active.contains(id.as_str()) {
                    continue;
                }
                let rel = blobs::blob_rel_path(&id)?;
                match root.remove_file(&rel) {
                    Ok(()) => {}
                    Err(FsError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(%id, %error, "unlinking garbage-collected blob");
                        continue;
                    }
                }
                exec(&tx, "DELETE FROM blob_releases WHERE id = ?1", [id.into()])?;
            }
            drop(state);
            tx.commit()?;
            Ok(())
        }).await
    }

    /// Resumes explicit worktree removals left pending by interruption.
    pub(super) async fn release_worktrees(&self) -> Result<(), Error> {
        let paths = self
            .db
            .read(|conn| {
                let mut statement = conn.prepare_cached("SELECT path FROM worktree_releases")?;
                Ok(statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        for path in paths {
            let reservation = self
                .db
                .write({
                    let path = path.clone();
                    let reservations = Arc::clone(&self.reservations);
                    let updates = Arc::clone(&self.updates);
                    let workers = Arc::clone(&self.workers);
                    move |conn| {
                        match Self::require_unused(conn, &path, None) {
                            Ok(()) => {}
                            Err(Error::Placement(viz_core::placement::Rejection::InUse {
                                ..
                            })) => {
                                exec(
                                    conn,
                                    "DELETE FROM worktree_releases WHERE path = ?1",
                                    [path.into()],
                                )?;
                                return Ok(None);
                            }
                            Err(error) => return Err(error),
                        }
                        Ok(Some(reservations.reserve(
                            &updates,
                            &workers,
                            Path::new(&path),
                            super::git::CheckoutAction::RemoveWorktree,
                        )?))
                    }
                })
                .await;
            match reservation {
                Ok(Some(_reservation)) => {
                    if let Err(error) = self.remove_released_worktree(&path).await {
                        tracing::warn!(%path, %error, "removing a deleted thread's worktree");
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::debug!(%path, %error, "reserving a worktree for cleanup"),
            }
        }
        Ok(())
    }

    /// Removes an explicitly released worktree while the caller holds its
    /// exclusive reservation. An already absent checkout completes the intent.
    pub(super) async fn remove_released_worktree(&self, path: &str) -> Result<(), Error> {
        let token = self
            .db
            .read({
                let path = path.to_owned();
                move |conn| {
                    Ok(conn
                        .query_row(
                            "SELECT token FROM worktree_releases WHERE path = ?1",
                            [&path],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?)
                }
            })
            .await?;
        let Some(token) = token else {
            return Ok(());
        };
        worktree::remove_released(&self.worktrees, path, &token).await?;
        let path = path.to_owned();
        self.db
            .write(move |conn| {
                exec(
                    conn,
                    "DELETE FROM worktree_releases WHERE path = ?1",
                    [path.into()],
                )?;
                Ok(())
            })
            .await
    }

    /// Reconciles `attachments/<thread>` and `scratch/<dir>` against SQLite.
    ///
    /// Linearizability proof against concurrent creation:
    /// 1. List disk entries first.
    /// 2. Check in-memory leases (`ScratchPermit` is acquired before
    ///    `create_dir` and dropped only after SQLite commit).
    /// 3. Query SQLite `live_threads` and `live_paths`.
    ///
    /// Any directory that was not leased in step 2 either already committed
    /// before step 3 (so step 3 observes it) or was truly orphaned.
    async fn sweep_orphan_directories(&self) -> Result<(), Error> {
        let attachments_root = self.dir.join("attachments");
        let scratch_root = self.dir.join("scratch");
        let leases = Arc::clone(&self.leases);
        let (attachment_candidates, scratch_candidates) = tokio::task::spawn_blocking(move || {
            let attachments = list_child_entries(&attachments_root);
            let scratch: Vec<PathBuf> = list_child_entries(&scratch_root)
                .into_iter()
                .map(|(_, path)| path)
                .filter(|path| !leases.is_scratch_leased(path))
                .collect();
            (attachments, scratch)
        })
        .await
        .map_err(|error| Error::unavailable(format!("orphan scan failed: {error}")))?;
        if attachment_candidates.is_empty() && scratch_candidates.is_empty() {
            return Ok(());
        }
        let (live_threads, live_paths) = self
            .db
            .read_snapshot(|tx| {
                let live_threads: HashSet<String> = rows(tx, "SELECT id FROM threads", [])?
                    .map(|row| Ok(row.id::<viz_protocol::ThreadId>(0)?.to_string()))
                    .collect::<Result<_, Error>>()?;
                let mut live_paths = HashSet::new();
                for mut row in rows(
                    tx,
                    "SELECT cwd FROM threads UNION SELECT path FROM projects",
                    [],
                )? {
                    live_paths.insert(PathBuf::from(row.str(0)?));
                }
                Ok((live_threads, live_paths))
            })
            .await?;
        let leases = Arc::clone(&self.leases);
        tokio::task::spawn_blocking(move || {
            for (name, path) in attachment_candidates {
                if !live_threads.contains(&name) {
                    remove_path(&path, "orphaned attachment directory");
                }
            }
            for path in scratch_candidates {
                let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if !live_paths.contains(&path)
                    && !live_paths.contains(&canonical)
                    && !leases.is_scratch_leased(&path)
                    && !leases.is_scratch_leased(&canonical)
                {
                    remove_path(&path, "orphaned scratch directory");
                }
            }
        })
        .await
        .map_err(|error| Error::unavailable(format!("orphan sweep failed: {error}")))?;
        Ok(())
    }
}

fn reconcile_blob_dir(sha_dir: &Path, known: &HashSet<String>) -> anyhow::Result<()> {
    let entries = match fs::read_dir(sha_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", sha_dir.display()));
        }
    };
    for shard in entries {
        let shard = shard?;
        if !shard.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(shard.path())? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with(".viz-tmp-") || !known.contains(name_str) {
                let _ = fs::remove_file(entry.path());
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
        if !live_paths.contains(&path) && !live_paths.contains(&canonical) {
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
        tracing::warn!(path = %path.display(), %error, "removing {label}");
    }
}
