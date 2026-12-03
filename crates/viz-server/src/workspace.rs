//! A local environment's ACP threads, durable run queue, project metadata, and
//! transcript.

mod agent;
mod attachments;
mod blobs;
mod checkouts;
pub(crate) mod db;
pub(crate) mod decisions;
mod drafts;
mod files;
mod folders;
mod git;
mod harnesses;
mod import;
mod notifications;
mod projects;
mod reconcile;
mod requests;
pub(crate) mod rpc;
pub(crate) mod runs;
mod runtime;
mod scratch;
mod sessions;
mod state_dir;
pub(crate) mod store;
mod tasks;
mod thread;
mod thumbs;
mod triage;
mod worker;
mod worktree;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{sync::Notify, time};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{EntryId, RunId, ThreadId};

pub(crate) use self::{
    blobs::StagedUpload,
    notifications::{Change, EntityChange, LiveUpdate, WatchLease},
    reconcile::SweepError,
    tasks::{Delegation, Outcome, StoredTask},
};
use self::{
    db::Database, notifications::Updates, reconcile::ResourceLeases, requests::Requests,
    worker::Workers,
};
use crate::{
    config::{Config, HarnessConfig},
    error::Error,
    wire::{Entry, EntryPage, ThreadState, WaitResult},
    workspace::decisions::placement::Checkout,
};

pub(crate) struct Workspace {
    /// Concurrent WAL reader pool paired with a serialized synchronous SQLite
    /// writer thread.
    pub(crate) db: Database,
    /// The lock on the state directory, held for the server's lifetime.
    state: state_dir::StateDir,
    /// The database file opened at startup; cleanup refuses to run against
    /// any other.
    identity: state_dir::DbIdentity,
    pub(crate) environment: String,
    cwd: PathBuf,
    dir: PathBuf,
    /// Where projectless threads get their private folders.
    scratch: PathBuf,
    leases: Arc<ResourceLeases>,
    blobs: blobs::BlobStore,
    /// Canonical parent of the worktrees viz creates. A checkout below it
    /// also needs a matching ownership marker before viz can remove it.
    worktrees: PathBuf,
    default_harness: Option<String>,
    harnesses: BTreeMap<String, HarnessConfig>,
    updates: Arc<Updates>,
    workers: Arc<Workers>,
    reservations: Arc<git::Reservations>,
    requests: Arc<Requests>,
    checks: harnesses::Checks,
    /// Woken when a task needs the task supervisor: stopped, or owed to a
    /// thread.
    pub(crate) tasks: Arc<Notify>,
    agent: agent::AgentContext,
    closing: CancellationToken,
    runtime: tokio::runtime::Handle,
    jobs: TaskTracker,
    harness_processes: Arc<viz_acp::Harnesses>,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("environment", &self.environment)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Why the workspace cannot be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("creating {path}")]
    CreateDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("resolving {path}")]
    Resolve {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    StateDir(#[from] state_dir::StateDirError),
    #[error(transparent)]
    Database(#[from] db::DatabaseError),
    #[error("the state directory {0} must be outside Git, where scratch threads run")]
    StateInGit(PathBuf),
    #[error("checking whether {path} is in a Git repository")]
    Git {
        path: PathBuf,
        #[source]
        source: viz_git::Error,
    },
    #[error(transparent)]
    Reconcile(#[from] reconcile::ReconcileError),
    #[error("recovering interrupted runs")]
    Recover(#[source] Error),
    #[error("a blocking startup step panicked")]
    Panicked(#[from] tokio::task::JoinError),
}

/// `path`, resolved, for startup.
async fn canonical(path: &Path) -> Result<PathBuf, OpenError> {
    tokio::fs::canonicalize(path)
        .await
        .map_err(|source| OpenError::Resolve {
            path: path.to_owned(),
            source,
        })
}

impl Workspace {
    pub(crate) async fn open(config: &Config) -> Result<Arc<Self>, OpenError> {
        let dir = config.state_dir.join(&config.environment);
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .await
            .map_err(|source| OpenError::CreateDirectory {
                path: dir.clone(),
                source,
            })?;
        let dir = canonical(&dir).await?;
        let state = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || state_dir::StateDir::claim(&dir)).await??
        };
        let worktrees = dir.join("worktrees");
        tokio::fs::create_dir_all(&worktrees)
            .await
            .map_err(|source| OpenError::CreateDirectory {
                path: worktrees.clone(),
                source,
            })?;
        let worktrees = canonical(&worktrees).await?;
        let cwd = tokio::fs::canonicalize(&config.cwd)
            .await
            .unwrap_or_else(|_| config.cwd.clone());
        let leases = Arc::new(ResourceLeases::default());
        let blobs = blobs::BlobStore::open(&dir, Arc::clone(&leases))?;
        let path = state.database().to_owned();
        let (db, identity) = tokio::task::spawn_blocking(move || {
            let db = Database::open(&path)?;
            let identity =
                state_dir::DbIdentity::of(&path).map_err(|source| OpenError::Resolve {
                    path: path.clone(),
                    source,
                })?;
            Ok::<_, OpenError>((db, identity))
        })
        .await??;
        let closing = CancellationToken::new();
        let scratch = scratch::root(&dir, &closing).await?;
        if !state.is_fresh() {
            reconcile::reconcile_startup(&dir, blobs.root(), &db).await?;
        }
        db.write(|tx| runs::recover(tx))
            .await
            .map_err(OpenError::Recover)?;
        Ok(Arc::new(Self {
            db,
            state,
            identity,
            environment: config.environment.clone(),
            cwd,
            dir,
            scratch,
            leases,
            blobs,
            worktrees,
            default_harness: config.default_harness.clone(),
            harnesses: config.harnesses.clone(),
            updates: Arc::new(Updates::default()),
            workers: Arc::new(Workers::default()),
            reservations: Arc::new(git::Reservations::default()),
            requests: Arc::new(Requests::default()),
            checks: harnesses::Checks::default(),
            tasks: Arc::new(Notify::new()),
            agent: agent::AgentContext::new(&config.environment, &config.socket),
            closing,
            runtime: tokio::runtime::Handle::current(),
            jobs: TaskTracker::new(),
            harness_processes: Arc::default(),
        }))
    }

    pub(crate) async fn resume(self: &Arc<Self>) -> Result<(), Error> {
        self.release_worktrees().await?;
        let queued = self.db.read(runs::queued_threads).await?;
        for thread in queued {
            self.kick(thread, false);
        }
        self.jobs.spawn(Arc::clone(self).reconcile_forever());
        Ok(())
    }

    pub(crate) async fn list_projects(&self) -> Result<Vec<crate::wire::Project>, Error> {
        let rows = self.db.read(store::project_rows).await?;
        Ok(projects(rows).await)
    }

    /// Everything a workspace watch starts from, read in one snapshot, and the
    /// revision it covers.
    pub(crate) async fn snapshot(&self) -> Result<WorkspaceState, Error> {
        let rev = self.revision();
        let (rows, drafts, records, tasks) = self
            .db
            .read(|db| {
                Ok((
                    store::project_rows(db)?,
                    drafts::list_drafts(db)?,
                    store::thread_rows(db, None, None)?,
                    tasks::all_tasks(db)?,
                ))
            })
            .await?;
        Ok(WorkspaceState {
            rev,
            projects: projects(rows).await,
            drafts,
            threads: self.summaries(records).await,
            tasks,
        })
    }

    pub(crate) async fn read_project(&self, path: &str) -> Result<crate::wire::Project, Error> {
        let path = path.to_owned();
        let row = self
            .db
            .read(move |db| Ok(store::StoredProject::require(db, &path)?.into_project_row()))
            .await?;
        Ok(store::project_at(row).await)
    }

    /// Reads one thread's projected summary in `O(1)` for incremental
    /// `workspace.delta` delivery, returning `None` if deleted.
    pub(crate) async fn read_thread_summary(
        &self,
        thread: ThreadId,
    ) -> Result<Option<crate::wire::ThreadSummary>, Error> {
        let Some(mut record) = self
            .db
            .read(move |db| store::thread_row(db, thread))
            .await?
        else {
            return Ok(None);
        };
        record.summary.harness_name = self.harness_name(&record.summary.harness).to_owned();
        if let Some(path) = record.worktree_path {
            record.summary.worktree = store::thread_worktree(Some(path)).await;
        }
        Ok(Some(record.summary))
    }

    pub(crate) async fn list_threads(
        &self,
        archived: Option<bool>,
        project: Option<&str>,
    ) -> Result<Vec<crate::wire::ThreadSummary>, Error> {
        let project = project.map(str::to_owned);
        let records = self
            .db
            .read(move |db| store::thread_rows(db, archived, project.as_deref()))
            .await?;
        Ok(self.summaries(records).await)
    }

    /// Summaries for thread records, with their harness names and worktree
    /// branches, in list order.
    async fn summaries(
        &self,
        records: Vec<store::ThreadRecord>,
    ) -> Vec<crate::wire::ThreadSummary> {
        let mut unique_worktrees: Vec<String> = records
            .iter()
            .filter_map(|record| record.worktree_path.clone())
            .collect();
        unique_worktrees.sort_unstable();
        unique_worktrees.dedup();
        let resolved: std::collections::HashMap<String, crate::wire::ThreadWorktree> =
            futures_util::future::join_all(unique_worktrees.into_iter().map(|path| async move {
                store::thread_worktree(Some(path.clone()))
                    .await
                    .map(|wt| (path, wt))
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
        let mut threads: Vec<_> = records
            .into_iter()
            .map(|mut record| {
                record.summary.harness_name = self.harness_name(&record.summary.harness).to_owned();
                if let Some(path) = record.worktree_path.as_deref() {
                    record.summary.worktree = resolved.get(path).cloned();
                }
                (record.summary, record.activity)
            })
            .collect();
        threads.sort_by_cached_key(|(thread, activity)| {
            crate::workspace::decisions::lifecycle::sort_key(
                thread.shelf,
                &thread.lifecycle,
                activity,
                thread.id,
            )
        });
        threads.into_iter().map(|(thread, _)| thread).collect()
    }

    pub(crate) async fn state(&self, thread: ThreadId) -> Result<ThreadState, Error> {
        let updates = Arc::clone(&self.updates);
        let (mut state, worktree_path) = self
            .db
            .read(move |db| {
                let (mut state, worktree_path) = store::state_row(db, thread)?;
                state.live = updates.latest(thread);
                Ok((state, worktree_path))
            })
            .await?;
        state.worktree = store::thread_worktree(worktree_path).await;
        Ok(state)
    }

    pub(crate) async fn entries(
        &self,
        thread: ThreadId,
        anchor: viz_protocol::EntryAnchor,
        limit: usize,
    ) -> Result<EntryPage, Error> {
        let budget = match anchor {
            viz_protocol::EntryAnchor::Latest => viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
            _ => viz_protocol::limits::PAGE_WIRE_BYTES,
        };
        self.db
            .read(move |db| store::entries(db, thread, anchor, limit, budget))
            .await
    }

    /// Reads one binary chunk of a stored transcript entry.
    pub(crate) async fn read_entry_chunk(
        &self,
        thread: ThreadId,
        entry: EntryId,
        rev: Option<u64>,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64, u64), Error> {
        store::read_entry_chunk(self, thread, entry, rev, offset, len).await
    }

    /// Captures the initial transcript page, cursor head, and live baseline
    /// together in one WAL read snapshot, resolving worktree branch metadata
    /// outside SQLite.
    pub(crate) async fn watch_snapshot(
        &self,
        thread: ThreadId,
        limit: usize,
    ) -> Result<(EntryPage, Option<EntryId>, ThreadState, (u64, u64)), Error> {
        let updates = Arc::clone(&self.updates);
        let (page, last, mut state, worktree_path, live_cursor) = self
            .db
            .read(move |db| {
                let page = store::entries(
                    db,
                    thread,
                    viz_protocol::EntryAnchor::Latest,
                    limit,
                    viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
                )?;
                let last = store::latest_entry_id(db, thread)?;
                let (mut state, worktree_path) = store::state_row(db, thread)?;
                let (revision, version, live) = updates.live_snapshot(thread);
                state.live = live;
                Ok((page, last, state, worktree_path, (revision, version)))
            })
            .await?;
        state.worktree = store::thread_worktree(worktree_path).await;
        Ok((page, last, state, live_cursor))
    }

    /// Reads the next append batch and captures its baseline once caught up,
    /// resolving worktree branch metadata outside SQLite.
    pub(crate) async fn watch_changes(
        &self,
        thread: ThreadId,
        after: Option<EntryId>,
        limit: usize,
    ) -> Result<(Vec<Entry>, Option<(ThreadState, (u64, u64))>), Error> {
        let updates = Arc::clone(&self.updates);
        let (entries, state) = self
            .db
            .read(move |db| {
                let (entries, has_more) = store::entries_after(db, thread, after, limit)?;
                if has_more {
                    return Ok((entries, None));
                }
                let (mut state, worktree_path) = store::state_row(db, thread)?;
                let (revision, version, live) = updates.live_snapshot(thread);
                state.live = live;
                Ok((entries, Some((state, worktree_path, (revision, version)))))
            })
            .await?;
        let state = match state {
            Some((mut state, worktree_path, live_cursor)) => {
                state.worktree = store::thread_worktree(worktree_path).await;
                Some((state, live_cursor))
            }
            None => None,
        };
        Ok((entries, state))
    }

    /// Waits for run `requested` to end, or without one for the thread to go
    /// idle: no run open. Returns the run waited for, or the latest.
    pub(crate) async fn wait_run(
        &self,
        thread: ThreadId,
        requested: Option<RunId>,
        timeout: Duration,
    ) -> Result<WaitResult, Error> {
        let mut changes = self.subscribe();
        let deadline = time::Instant::now() + timeout;
        loop {
            let (run, done) = self
                .db
                .read(move |db| {
                    let run = runs::read_run(db, thread, requested)?;
                    let done = match requested {
                        Some(_) => run
                            .as_ref()
                            .is_none_or(|run| !decisions::runs::is_open(run.state.status())),
                        None => !runs::is_working(db, thread)?,
                    };
                    Ok((run, done))
                })
                .await?;
            if done {
                return Ok(WaitResult {
                    run,
                    timed_out: false,
                });
            }
            if time::Instant::now() >= deadline || self.closing.is_cancelled() {
                return Ok(WaitResult {
                    run,
                    timed_out: true,
                });
            }
            tokio::select! {
                () = time::sleep_until(deadline) => {},
                () = self.closing.cancelled() => {},
                () = async {
                    loop {
                        match changes.recv().await {
                            Ok(Change::Settled(id) | Change::Thread(id)) if id == thread => break,
                            Ok(Change::Entity { change: EntityChange::ThreadUpsert(id), .. })
                                if id == thread => break,
                            Ok(_) => {},
                            Err(_) => break,
                        }
                    }
                } => {},
            }
        }
    }

    pub(crate) async fn stat_blob(
        &self,
        thread: ThreadId,
        id: &str,
    ) -> Result<viz_protocol::BlobInfo, Error> {
        let id = id.to_owned();
        self.db
            .read(move |db| attachments::stat(db, thread, &id))
            .await
    }

    pub(crate) async fn read_blob(&self, blob_id: &str, max_bytes: u64) -> Result<Vec<u8>, Error> {
        self.blobs
            .read(
                blob_id,
                max_bytes.min(viz_protocol::limits::ATTACHMENT_TOTAL_BYTES as u64),
            )
            .await
    }

    /// Begins a disk-streamed upload into `$STATE/<env>/blobs/uploads/`.
    pub(crate) async fn begin_upload(&self) -> Result<StagedUpload, Error> {
        self.blobs.begin_upload().await
    }

    /// Commits a disk-streamed upload under a principal-scoped stage lease.
    pub(crate) async fn stage_committed_blob(
        &self,
        principal_key: &str,
        name: String,
        mime: String,
        upload: Option<StagedUpload>,
        expected_size: u64,
    ) -> Result<viz_protocol::BlobInfo, Error> {
        attachments::validate_name(&name)?;
        let (blob_id, size, permit) = match upload {
            Some(upload) => upload.finish(expected_size).await?,
            None if expected_size == 0 => self.blobs.put(Vec::new()).await?,
            None => return Err(Error::invalid("upload handle is missing")),
        };
        attachments::stage_committed(self, principal_key, name, mime, blob_id, size, permit).await
    }

    /// Reads one content-plane chunk for a thread-owned attachment, serving
    /// originals and persisted 1024 px previews directly via `read_range`
    /// without an in-RAM thumbnail cache.
    pub(crate) async fn read_attachment_chunk(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: viz_protocol::ContentVariant,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64, String), Error> {
        let _files = self.leases.read_blob_files().await;
        let info = self.stat_blob(thread, attachment).await?;
        match variant {
            viz_protocol::ContentVariant::Original => {
                let (bytes, total) = self
                    .blobs
                    .read_range(info.reference.blob.as_str(), offset, len)
                    .await?;
                Ok((bytes, total, info.reference.mime))
            }
            viz_protocol::ContentVariant::Preview { max_px } => {
                let clamped = thumbs::clamp_px(max_px);
                if clamped == thumbs::ATTACHMENT_PREVIEW_PX {
                    if let Some((preview_blob, preview_mime)) = attachments::ensure_preview(
                        self,
                        info.reference.blob.as_str(),
                        &info.reference.mime,
                        info.size,
                    )
                    .await?
                        && let Ok((bytes, total)) =
                            self.blobs.read_range(&preview_blob, offset, len).await
                    {
                        return Ok((bytes, total, preview_mime));
                    }
                    let (bytes, total) = self
                        .blobs
                        .read_range(info.reference.blob.as_str(), offset, len)
                        .await?;
                    return Ok((bytes, total, info.reference.mime));
                }
                if !thumbs::is_raster_image_mime(&info.reference.mime) {
                    let (bytes, total) = self
                        .blobs
                        .read_range(info.reference.blob.as_str(), offset, len)
                        .await?;
                    return Ok((bytes, total, info.reference.mime));
                }
                let (header, _) = self
                    .blobs
                    .read_range(info.reference.blob.as_str(), 0, thumbs::HEADER_PROBE_BYTES)
                    .await?;
                if let Some((width, height)) = thumbs::probe_dimensions(&header)
                    && width <= clamped
                    && height <= clamped
                {
                    let (bytes, total) = self
                        .blobs
                        .read_range(info.reference.blob.as_str(), offset, len)
                        .await?;
                    return Ok((bytes, total, info.reference.mime));
                }
                let raw = self
                    .blobs
                    .read(
                        info.reference.blob.as_str(),
                        info.size
                            .min(viz_protocol::limits::ATTACHMENT_TOTAL_BYTES as u64),
                    )
                    .await?;
                let original_mime = info.reference.mime.clone();
                let rendered = tokio::task::spawn_blocking(move || {
                    thumbs::render_if_larger(&original_mime, &raw, clamped)
                })
                .await
                .map_err(|error| {
                    Error::unavailable(format!("thumbnail worker failed: {error}"))
                })??;
                if let Some(preview) = rendered {
                    Ok(slice_preview(&preview, offset, len))
                } else {
                    let (bytes, total) = self
                        .blobs
                        .read_range(info.reference.blob.as_str(), offset, len)
                        .await?;
                    Ok((bytes, total, info.reference.mime))
                }
            }
        }
    }

    /// Resolves a client file path against an optional thread or project root.
    pub(super) async fn resolve_file_path(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
    ) -> Result<PathBuf, Error> {
        if Path::new(path).is_absolute() || path.starts_with('~') {
            return files::resolve_path(None, path)
                .map_err(|error| Error::invalid(error.to_string()));
        }
        let base = match root {
            Some(viz_protocol::FileRoot::Thread { thread }) => Some(
                self.db
                    .read(move |db| store::thread_cwd(db, thread))
                    .await?,
            ),
            Some(viz_protocol::FileRoot::Project { project }) => Some(
                self.db
                    .read(move |db| Ok(store::StoredProject::require(db, &project)?.path))
                    .await?,
            ),
            None => None,
        };
        files::resolve_path(base.as_deref().map(Path::new), path)
            .map_err(|error| Error::invalid(error.to_string()))
    }

    /// Reads one content-plane chunk for a regular file on the server. Mutable
    /// images probe header dimensions first and pass through via `read_range`
    /// when already within `max_px`, without an in-RAM cache.
    pub(crate) async fn read_file_chunk(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
        variant: viz_protocol::ContentVariant,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64, String, u64), Error> {
        let resolved = self.resolve_file_path(root, path).await?;
        tokio::task::spawn_blocking(move || {
            let mut file = files::RegularFile::open(&resolved)
                .map_err(|error| Error::invalid(format!("couldn't open file: {error}")))?;
            let rev = file.revision();
            match variant {
                viz_protocol::ContentVariant::Original => {
                    let (bytes, total) = file
                        .read_range(offset, len)
                        .map_err(|error| Error::invalid(format!("couldn't read file: {error}")))?;
                    let mime = if offset == 0 {
                        files::sniff_mime(&resolved, &bytes)
                    } else {
                        mime_guess::from_path(&resolved)
                            .first_raw()
                            .unwrap_or("application/octet-stream")
                    };
                    Ok((bytes, total, mime.to_owned(), rev))
                }
                viz_protocol::ContentVariant::Preview { max_px } => {
                    let clamped = thumbs::clamp_px(max_px);
                    let (header, total) =
                        file.read_range(0, thumbs::HEADER_PROBE_BYTES)
                            .map_err(|error| {
                                Error::invalid(format!("couldn't inspect image: {error}"))
                            })?;
                    let mime = files::sniff_mime(&resolved, &header);
                    if !thumbs::is_raster_image_mime(mime)
                        || thumbs::probe_dimensions(&header)
                            .is_some_and(|(w, h)| w <= clamped && h <= clamped)
                    {
                        let end = offset.saturating_add(len as u64);
                        if end <= header.len() as u64 {
                            let start = usize::try_from(offset).unwrap_or(header.len());
                            let finish = usize::try_from(end).unwrap_or(header.len());
                            return Ok((
                                header[start..finish].to_vec(),
                                total,
                                mime.to_owned(),
                                rev,
                            ));
                        }
                        let (bytes, total) = file.read_range(offset, len).map_err(|error| {
                            Error::invalid(format!("couldn't read image: {error}"))
                        })?;
                        return Ok((bytes, total, mime.to_owned(), rev));
                    }
                    let raw = file
                        .read_exact_bounded(viz_protocol::limits::PREVIEW_IMAGE_BYTES as u64)
                        .map_err(|error| Error::invalid(format!("couldn't read image: {error}")))?;
                    let (bytes, total, mime) = thumbs::render_if_larger(mime, &raw, clamped)?
                        .map_or_else(
                            || slice_bytes(&raw, mime.to_owned(), offset, len),
                            |preview| slice_preview(&preview, offset, len),
                        );
                    Ok((bytes, total, mime, rev))
                }
            }
        })
        .await
        .map_err(|error| Error::unavailable(format!("file reader failed: {error}")))?
    }

    fn attachment_dir(&self, thread: ThreadId) -> PathBuf {
        self.dir.join("attachments").join(thread.to_string())
    }

    fn harness(&self, name: Option<&str>) -> Result<(&str, &HarnessConfig), Error> {
        let name = name.or(self.default_harness.as_deref()).ok_or_else(|| {
            Error::invalid(if self.harnesses.is_empty() {
                "no ACP harness configured"
            } else {
                "no default ACP harness configured"
            })
        })?;
        self.harnesses
            .get_key_value(name)
            .map(|(name, cfg)| (name.as_str(), cfg))
            .ok_or_else(|| Error::invalid(format!("ACP harness {name} is not configured")))
    }

    /// Resolve presentation from current config, not from the saved thread.
    fn harness_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.harnesses
            .get(id)
            .and_then(|harness| harness.name.as_deref())
            .unwrap_or(id)
    }

    /// The checkout of `project`, or the default directory (pure SQLite check;
    /// zero Git or filesystem I/O).
    fn checkout_for(
        &self,
        db: &rusqlite::Connection,
        project: Option<&str>,
    ) -> Result<Checkout, Error> {
        let cwd = match project {
            Some(project) => store::StoredProject::require(db, project)?.path,
            None => store::path_text(&self.cwd)?.to_owned(),
        };
        Ok(Checkout {
            cwd,
            worktree: None,
        })
    }

    fn default_cwd(&self) -> &Path {
        &self.cwd
    }
}

/// The workspace as a watch starts from it.
pub(crate) struct WorkspaceState {
    pub(crate) rev: u64,
    pub(crate) projects: Vec<crate::wire::Project>,
    pub(crate) drafts: Vec<viz_protocol::Draft>,
    pub(crate) threads: Vec<crate::wire::ThreadSummary>,
    pub(crate) tasks: Vec<StoredTask>,
}

/// Projects with their checkouts' Git state, in the user's order.
async fn projects(rows: Vec<store::ProjectRow>) -> Vec<crate::wire::Project> {
    let mut projects: Vec<_> =
        futures_util::future::join_all(rows.into_iter().map(store::project_at)).await;
    projects.sort_by_key(|project| project.settings.order.unwrap_or(i64::MAX));
    projects
}

fn slice_preview(
    rendered: &thumbs::RenderedPreview,
    offset: u64,
    len: usize,
) -> (Vec<u8>, u64, String) {
    slice_bytes(&rendered.bytes, rendered.mime.clone(), offset, len)
}

fn slice_bytes(bytes: &[u8], mime: String, offset: u64, len: usize) -> (Vec<u8>, u64, String) {
    let total = bytes.len() as u64;
    let start = usize::try_from(offset)
        .unwrap_or(bytes.len())
        .min(bytes.len());
    let end = start.saturating_add(len).min(bytes.len());
    (bytes[start..end].to_vec(), total, mime)
}
