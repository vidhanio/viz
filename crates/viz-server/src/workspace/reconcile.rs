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
use toasty::{Executor, Model};
use tokio::sync::{RwLock, RwLockReadGuard};
use viz_fs::{FsError, Root};

use super::{
    Workspace,
    attachments::StoredBlob,
    blobs,
    sql::{self, Database},
    store::{StoredProject, StoredThread},
    worktree,
};
use crate::error::Error;

#[derive(Debug, Model)]
#[table = "worktree_releases"]
pub(super) struct StoredWorktreeRelease {
    #[key]
    path: String,
    token: String,
}

const CLIENT_STAGE_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Model)]
#[table = "blob_releases"]
pub(super) struct StoredBlobRelease {
    #[key]
    id: String,
}

async fn collect_blob_metadata(
    tx: &mut dyn Executor,
    active: &HashSet<String>,
) -> Result<(), Error> {
    for _ in 0..2 {
        let candidates = orphaned_blobs(tx).await?;
        let mut deleted = 0;
        for StoredBlobRelease { id } in candidates
            .into_iter()
            .filter(|row| !active.contains(&row.id))
        {
            StoredBlob::delete_by_id(tx, &id).await?;
            StoredBlobRelease::upsert_by_id(id)
                .or_ignore()
                .exec(tx)
                .await?;
            deleted += 1;
        }
        if deleted == 0 {
            break;
        }
    }
    let existing = StoredBlob::all().select(StoredBlob::fields().id());
    StoredBlobRelease::filter(StoredBlobRelease::fields().id().in_query(existing))
        .delete()
        .exec(tx)
        .await?;
    Ok(())
}

/// Prompt and transcript media references are indexed by thread membership
/// when committed or forked, so collecting them needs no payload parsing.
/// Toasty 29e06a6 can drop sibling negated subqueries from a conjunction.
async fn orphaned_blobs(db: &mut dyn Executor) -> Result<Vec<StoredBlobRelease>, Error> {
    use toasty::stmt::Value;

    toasty::sql::query(
        "SELECT id FROM blobs
         WHERE NOT EXISTS (SELECT 1 FROM thread_attachments WHERE blob = blobs.id)
           AND NOT EXISTS (SELECT 1 FROM blobs AS parent WHERE parent.preview = blobs.id)
           AND NOT EXISTS (SELECT 1 FROM entries WHERE payload_blob = blobs.id)",
    )
    .exec(db)
    .await?
    .into_iter()
    .map(|row| {
        let Value::Record(row) = row else {
            return Err(Error::corrupt("expected a blob candidate record"));
        };
        let [Value::String(id)] = <[Value; 1]>::try_from(row.fields)
            .map_err(|_| Error::corrupt("unexpected blob candidate width"))?
        else {
            return Err(Error::corrupt("unexpected blob candidate type"));
        };
        Ok(StoredBlobRelease { id })
    })
    .collect()
}

fn unlink_blobs(root: &Path, candidates: Vec<String>) -> Result<Vec<String>, Error> {
    let root = Root::open(root)
        .map_err(|error| Error::unavailable(format!("opening blob store: {error}")))?;
    let mut removed = Vec::with_capacity(candidates.len());
    for id in candidates {
        let rel = blobs::blob_rel_path(&id)?;
        match root.remove_file(&rel) {
            Ok(()) => {}
            Err(FsError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%id, %error, "unlinking garbage-collected blob");
                continue;
            }
        }
        removed.push(id);
    }
    Ok(removed)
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

    fn is_scratch_leased(&self, path: &Path) -> bool {
        self.lock().scratch_dirs.contains_key(path)
    }
}

async fn live_workspace_paths(
    tx: &mut dyn Executor,
) -> Result<(HashSet<String>, HashSet<PathBuf>), Error> {
    let fields = StoredThread::fields();
    let threads = StoredThread::all()
        .select((fields.id(), fields.cwd()))
        .exec(tx)
        .await?;
    let projects = StoredProject::all()
        .select(StoredProject::fields().path())
        .exec(tx)
        .await?;
    let mut live_threads = HashSet::with_capacity(threads.len());
    let mut live_paths: HashSet<_> = projects.into_iter().map(PathBuf::from).collect();
    for (id, cwd) in threads {
        let id = uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?;
        live_threads.insert(viz_protocol::ThreadId::from_uuid(id).to_string());
        live_paths.insert(PathBuf::from(cwd));
    }
    Ok((live_threads, live_paths))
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
        .orm_snapshot(move |tx| {
            Box::pin(async move {
                {
                    let known_blobs = StoredBlob::all()
                        .select(StoredBlob::fields().id())
                        .exec(tx)
                        .await?
                        .into_iter()
                        .collect();
                    let (live_threads, live_paths) = live_workspace_paths(tx).await?;
                    Ok((known_blobs, live_threads, live_paths))
                }
            })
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
    /// unreferenced blobs, orphaned
    /// materialized attachment directories, and orphaned scratch directories.
    pub(super) async fn reconcile_periodic(&self) {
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

    /// Readers may save a generated preview while holding the file gate.
    /// Waiting for that gate on the SQLite writer would deadlock their commits,
    /// so a busy gate defers collection to the next reconciliation.
    async fn gc_blobs(&self) -> Result<(), Error> {
        let leases = Arc::clone(&self.leases);
        let root = self.blobs.root().to_owned();
        self.db
            .orm_write(async move |mut db| {
                let Ok(files) = leases.blob_files.clone().try_write_owned() else {
                    return Ok(());
                };
                let active = {
                    let mut state = leases.lock();
                    state.expire_stages();
                    state
                        .active_blobs()
                        .into_iter()
                        .map(str::to_owned)
                        .collect()
                };
                sql::orm_transaction(&mut db, async |tx| collect_blob_metadata(tx, &active).await)
                    .await?;

                let ids = StoredBlobRelease::all()
                    .select(StoredBlobRelease::fields().id())
                    .exec(&mut db)
                    .await?;
                let candidates = {
                    let state = leases.lock();
                    let active = state.active_blobs();
                    let candidates = ids
                        .into_iter()
                        .filter(|id| !active.contains(id.as_str()))
                        .collect();
                    drop(state);
                    candidates
                };
                let removed = tokio::task::spawn_blocking(move || {
                    let _files = files;
                    unlink_blobs(&root, candidates)
                })
                .await
                .map_err(|error| {
                    Error::unavailable(format!("blob unlink worker failed: {error}"))
                })??;
                if !removed.is_empty() {
                    sql::orm_transaction(&mut db, async |tx| {
                        for id in removed {
                            StoredBlobRelease::delete_by_id(tx, id).await?;
                        }
                        Ok(())
                    })
                    .await?;
                }
                Ok(())
            })
            .await
    }

    /// Resumes explicit worktree removals left pending by interruption.
    pub(super) async fn release_worktrees(&self) -> Result<(), Error> {
        let paths = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    {
                        Ok(StoredWorktreeRelease::all()
                            .select(StoredWorktreeRelease::fields().path())
                            .exec(db)
                            .await?)
                    }
                })
            })
            .await?;
        for path in paths {
            let reservation = self
                .db
                .orm_write({
                    let path = path.clone();
                    let reservations = Arc::clone(&self.reservations);
                    let workers = Arc::clone(&self.workers);
                    async move |mut db| {
                        match Self::require_unused(&mut db, &path, None).await {
                            Ok(()) => {}
                            Err(Error::Placement(
                                crate::workspace::decisions::placement::Rejection::InUse { .. },
                            )) => {
                                StoredWorktreeRelease::delete_by_path(&mut db, path).await?;
                                return Ok(None);
                            }
                            Err(error) => return Err(error),
                        }
                        Ok(Some(reservations.reserve(&workers, Path::new(&path))?))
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
        let path_for_read = path.to_owned();
        let token = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    {
                        Ok(StoredWorktreeRelease::filter_by_path(path_for_read)
                            .select(StoredWorktreeRelease::fields().token())
                            .first()
                            .exec(db)
                            .await?)
                    }
                })
            })
            .await?;
        let Some(token) = token else {
            return Ok(());
        };
        worktree::remove_released(&self.worktrees, path, &token).await?;
        let path = path.to_owned();
        self.db
            .orm_write(async move |mut db| {
                StoredWorktreeRelease::delete_by_path(&mut db, path).await?;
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
                .filter(|path| {
                    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                    !leases.is_scratch_leased(&canonical)
                })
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
            .orm_snapshot(move |tx| Box::pin(async move { live_workspace_paths(tx).await }))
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
        tracing::warn!(path = %path.display(), %error, "removing {label}");
    }
}
