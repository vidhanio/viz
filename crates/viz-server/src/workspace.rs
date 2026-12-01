//! A local environment's ACP threads, durable run queue, project metadata, and
//! transcript.

mod admission;
mod attachments;
mod blobs;
mod checkouts;
mod clones;
pub(crate) mod decisions;
mod drafts;
mod files;
mod folders;
mod follow_ups;
mod fork;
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
pub(crate) mod sql;
mod store;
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

use anyhow::Context as _;
use tokio::{sync::Notify, time};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{EntryId, Lifecycle, RunId, TaskId, ThreadId};

pub(crate) use self::{
    admission::LocalDelegation,
    blobs::StagedUpload,
    notifications::{Change, EntityChange, LiveUpdate, WatchLease, capture_revision},
    runs::active_run_from,
};
use self::{
    notifications::Updates, reconcile::ResourceLeases, requests::Requests, runs::NewRun,
    sql::Database, worker::Workers,
};
use crate::{
    acp::Mcp,
    config::{Config, HarnessConfig},
    error::Error,
    wire::{Entry, EntryPage, NewEntry, ThreadState, WaitResult},
    workspace::decisions::{
        placement::Checkout,
        tasks::{self, Wake, WakeMode, WakeSource},
    },
};

pub(crate) struct Workspace {
    /// Concurrent WAL reader pool paired with a serialized synchronous SQLite
    /// writer thread.
    pub(crate) db: Database,
    pub(crate) environment: String,
    cwd: PathBuf,
    dir: PathBuf,
    leases: Arc<ResourceLeases>,
    blobs: blobs::BlobStore,
    /// Canonical parent of the worktrees viz creates. A checkout below it
    /// also needs a matching ownership marker before viz can remove it.
    worktrees: PathBuf,
    default_harness: Option<String>,
    harnesses: BTreeMap<String, HarnessConfig>,
    updates: Arc<Updates>,
    /// Asks [`Self::keep_time`] for a new look at the clock.
    due: Notify,
    workers: Arc<Workers>,
    clones: clones::Clones,
    reservations: Arc<git::Reservations>,
    requests: Arc<Requests>,
    /// PTYs owned by threads: the commands agents run, and later the user's
    /// own shells.
    checks: harnesses::Checks,
    mcp: Mcp,
    closing: CancellationToken,
    runtime: tokio::runtime::Handle,
    jobs: TaskTracker,
    harness_processes: Arc<viz_acp::Harnesses>,
}

/// A task's news for its parent thread.
#[derive(Debug, Clone)]
pub(crate) struct NewWake {
    pub(crate) thread: ThreadId,
    pub(crate) task: TaskId,
    pub(crate) source: WakeSource,
    pub(crate) text: String,
    pub(crate) mode: WakeMode,
}

/// What became of a wake.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Woken {
    Run(RunId),
    Entry,
    /// The thread is gone.
    Deleted,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("environment", &self.environment)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Workspace {
    pub(crate) async fn open(config: &Config, mcp: Mcp) -> anyhow::Result<Arc<Self>> {
        let dir = config.state_dir.join(&config.environment);
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .await
            .with_context(|| format!("creating workspace directory {}", dir.display()))?;
        let dir = tokio::fs::canonicalize(&dir).await?;
        let worktrees = dir.join("worktrees");
        tokio::fs::create_dir_all(&worktrees)
            .await
            .with_context(|| format!("creating worktree directory {}", worktrees.display()))?;
        let worktrees = tokio::fs::canonicalize(&worktrees).await?;
        let cwd = tokio::fs::canonicalize(&config.cwd)
            .await
            .unwrap_or_else(|_| config.cwd.clone());
        let leases = Arc::new(ResourceLeases::default());
        let blobs = blobs::BlobStore::open(&dir, Arc::clone(&leases))?;
        let db = Database::open(dir.join("workspace.sqlite3")).await?;
        reconcile::reconcile_startup(&dir, blobs.root(), &db).await?;
        let env_for_recover = config.environment.clone();
        db.orm_write_tx(move |tx| {
            Box::pin(async move { runs::recover(tx, &env_for_recover).await })
        })
        .await?;
        Ok(Arc::new(Self {
            db,
            environment: config.environment.clone(),
            cwd,
            dir,
            leases,
            blobs,
            worktrees,
            default_harness: config.default_harness.clone(),
            harnesses: config.harnesses.clone(),
            updates: Arc::new(Updates::default()),
            due: Notify::new(),
            workers: Arc::new(Workers::default()),
            clones: clones::Clones::default(),
            reservations: Arc::new(git::Reservations::default()),
            requests: Arc::new(Requests::default()),
            checks: harnesses::Checks::default(),
            mcp,
            closing: CancellationToken::new(),
            runtime: tokio::runtime::Handle::current(),
            jobs: TaskTracker::new(),
            harness_processes: Arc::default(),
        }))
    }

    pub(crate) async fn resume(self: &Arc<Self>) -> Result<(), Error> {
        self.release_worktrees().await?;
        let queued = self
            .db
            .orm_read(move |db| Box::pin(async move { runs::queued_threads(db).await }))
            .await?;
        for thread in queued {
            self.kick(thread, false);
        }
        self.jobs.spawn(Arc::clone(self).keep_time());
        Ok(())
    }

    pub(crate) async fn list_projects(&self) -> Result<Vec<crate::wire::Project>, Error> {
        let rows = self
            .db
            .orm_read(move |db| Box::pin(async move { store::project_rows(db).await }))
            .await?;
        let mut projects: Vec<_> =
            futures_util::future::join_all(rows.into_iter().map(store::project_at)).await;
        projects.sort_by_key(|project| {
            (
                !project.settings.pinned,
                project.settings.order.unwrap_or(i64::MAX),
            )
        });
        Ok(projects)
    }

    pub(crate) async fn read_project(&self, path: &str) -> Result<crate::wire::Project, Error> {
        let path = path.to_owned();
        let row = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    {
                        store::StoredProject::require(db, &path)
                            .await?
                            .into_project_row()
                    }
                })
            })
            .await?;
        Ok(store::project_at(row).await)
    }

    pub(crate) async fn read_project_opt(
        &self,
        path: &str,
    ) -> Result<Option<crate::wire::Project>, Error> {
        match self.read_project(path).await {
            Ok(project) => Ok(Some(project)),
            Err(Error::NoProject(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Reads one thread's projected summary in `O(1)` for incremental
    /// `workspace.delta` delivery, returning `None` if deleted.
    pub(crate) async fn read_thread_summary(
        &self,
        thread: ThreadId,
    ) -> Result<Option<crate::wire::ThreadSummary>, Error> {
        let Some(mut record) = self
            .db
            .orm_snapshot(move |tx| Box::pin(async move { store::thread_row(tx, thread).await }))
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
            .orm_snapshot(move |tx| {
                Box::pin(async move { store::thread_rows(tx, archived, project.as_deref()).await })
            })
            .await?;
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
        Ok(threads.into_iter().map(|(thread, _)| thread).collect())
    }

    pub(crate) async fn state(&self, thread: ThreadId) -> Result<ThreadState, Error> {
        let updates = Arc::clone(&self.updates);
        let (mut state, worktree_path) = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    {
                        let (mut state, worktree_path) = store::state_row(tx, thread).await?;
                        state.live = updates.latest(thread);
                        Ok((state, worktree_path))
                    }
                })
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
            .orm_snapshot(move |tx| {
                Box::pin(async move { store::entries(tx, thread, anchor, limit, budget).await })
            })
            .await
    }

    /// Reads a single stored entry without wire projection trimming for MCP
    /// `thread_read`.
    pub(crate) async fn read_entry_raw(
        &self,
        thread: ThreadId,
        entry: EntryId,
    ) -> Result<Entry, Error> {
        store::read_entry_raw(self, thread, entry).await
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
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    let page = store::entries(
                        tx,
                        thread,
                        viz_protocol::EntryAnchor::Latest,
                        limit,
                        viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
                    )
                    .await?;
                    let last = store::latest_entry_id(tx, thread).await?;
                    let (mut state, worktree_path) = store::state_row(tx, thread).await?;
                    let (revision, version, live) = updates.live_snapshot(thread);
                    state.live = live;
                    Ok((page, last, state, worktree_path, (revision, version)))
                })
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
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    let (entries, has_more) =
                        store::entries_after(tx, thread, after, limit).await?;
                    if has_more {
                        return Ok((entries, None));
                    }
                    let (mut state, worktree_path) = store::state_row(tx, thread).await?;
                    let (revision, version, live) = updates.live_snapshot(thread);
                    state.live = live;
                    Ok((entries, Some((state, worktree_path, (revision, version)))))
                })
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

    pub(crate) async fn wait_run(
        &self,
        thread: ThreadId,
        requested: Option<RunId>,
        timeout: Duration,
    ) -> Result<WaitResult, Error> {
        let mut changes = self.subscribe();
        let deadline = time::Instant::now() + timeout;
        let timer = time::sleep_until(deadline);
        tokio::pin!(timer);
        let mut id = requested;
        loop {
            let run = self
                .db
                .orm_read(move |db| Box::pin(async move { runs::read_run(db, thread, id).await }))
                .await?;
            let Some(run) = run else {
                return Ok(WaitResult {
                    run: None,
                    timed_out: false,
                });
            };
            if !crate::workspace::decisions::runs::is_open(run.state.status()) {
                return Ok(WaitResult {
                    run: Some(run),
                    timed_out: false,
                });
            }
            if time::Instant::now() >= deadline || self.closing.is_cancelled() {
                return Ok(WaitResult {
                    run: Some(run),
                    timed_out: true,
                });
            }
            id = Some(run.id);
            tokio::select! {
                () = &mut timer => {},
                () = self.closing.cancelled() => {},
                () = async {
                    loop {
                        match changes.recv().await {
                            Ok(event) if !matches!(event, Change::Settled(id) if id == thread) => {},
                            _ => break,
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
            .orm_snapshot(move |tx| {
                Box::pin(async move { attachments::stat(tx, thread, &id).await })
            })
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

    pub(crate) async fn prepare_delegated_attachments(
        &self,
        principal_key: &str,
        parent: ThreadId,
        refs: Vec<viz_protocol::DelegateAttachment>,
    ) -> Result<Vec<viz_protocol::peer::PeerAttachment>, Error> {
        attachments::prepare_delegated(self, principal_key, parent, refs).await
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
                    .orm_read(move |db| {
                        Box::pin(async move { store::thread_cwd(db, thread).await })
                    })
                    .await?,
            ),
            Some(viz_protocol::FileRoot::Project { project }) => Some(
                self.db
                    .orm_read(move |db| {
                        Box::pin(async move {
                            Ok(store::StoredProject::require(db, &project).await?.path)
                        })
                    })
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

    /// Records a task wake and the caller's resulting state transition in a
    /// single transaction. `resolve` re-checks the durable wake mode under the
    /// write transaction so a concurrent thread stop cannot race a stale prompt
    /// wake; returning `Ok(None)` skips appending the wake altogether.
    pub(crate) async fn wake<T: Send + 'static>(
        self: &Arc<Self>,
        wake: NewWake,
        resolve: impl for<'a> FnOnce(
            &'a mut dyn toasty::Executor,
        ) -> futures_util::future::BoxFuture<
            'a,
            Result<Option<WakeMode>, Error>,
        > + Send
        + 'static,
        then: impl for<'a> FnOnce(
            &'a mut dyn toasty::Executor,
            Option<Woken>,
        ) -> futures_util::future::BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
        publish: impl FnOnce(&Self, &T) + Send + 'static,
    ) -> Result<T, Error> {
        let ws = Arc::clone(self);
        self.db
            .orm_write(async move |mut db| {
                let entry = NewEntry::TaskResult {
                    task: wake.task,
                    text: wake.text.clone(),
                };
                let prepared = store::PreparedEntry::stage(&ws.blobs, &entry).await?;
                let committed = sql::orm_transaction(&mut db, async |tx| {
                    let woken = if let Some(mode) = resolve(tx).await? {
                        let resolved = NewWake {
                            mode,
                            ..wake.clone()
                        };
                        Some(ws.append_wake(tx, &resolved, &entry, &prepared).await?)
                    } else {
                        None
                    };
                    let result = then(tx, woken).await?;
                    Ok((result, woken))
                })
                .await;
                let (result, woken) = attachments::release_failed_adoption(
                    &mut db,
                    prepared.blob_id().as_slice(),
                    committed,
                )
                .await?;
                publish(&ws, &result);
                if matches!(woken, Some(Woken::Run(_) | Woken::Entry)) {
                    ws.relist(wake.thread);
                }
                if matches!(woken, Some(Woken::Run(_))) {
                    ws.kick(wake.thread, false);
                }
                Ok(result)
            })
            .await
    }

    async fn append_wake(
        &self,
        db: &mut dyn toasty::Executor,
        wake: &NewWake,
        entry: &NewEntry,
        prepared: &store::PreparedEntry,
    ) -> Result<Woken, Error> {
        use crate::tasks::store::StoredWake;

        let NewWake {
            thread,
            task,
            source,
            text,
            mode,
        } = wake;
        let key = thread.as_uuid().as_bytes().to_vec();
        let task_key = task.as_uuid().as_bytes().to_vec();
        let sequence = source
            .sequence()
            .map_or_else(Vec::new, |run| run.as_uuid().as_bytes().to_vec());
        let previous =
            StoredWake::filter_by_thread_and_task_and_sequence(&key, &task_key, &sequence)
                .select(StoredWake::fields().run())
                .first()
                .exec(db)
                .await?
                .map(|run| {
                    run.as_deref()
                        .map(uuid::Uuid::from_slice)
                        .transpose()
                        .map(|run| run.map(RunId::from_uuid))
                })
                .transpose()
                .map_err(Error::corrupt)?;
        let mut record = match store::StoredThread::require(db, *thread).await {
            Ok(record) => Some(record),
            Err(Error::NoThread(_)) => None,
            Err(error) => return Err(error),
        };
        let mode = match tasks::wake(previous, record.is_some(), *mode) {
            Wake::Replay(Some(run)) => return Ok(Woken::Run(run)),
            Wake::Replay(None) => return Ok(Woken::Entry),
            Wake::MissingThread => return Ok(Woken::Deleted),
            Wake::Append(mode) => mode,
        };
        let entry = store::append_entry(db, *thread, entry, prepared).await?;
        let run = if mode == WakeMode::Prompt {
            let prompt = viz_protocol::Prompt::new(text);
            let run = NewRun {
                existing_entry: Some(entry),
                by_agent: true,
                ..NewRun::new(&prompt)
            };
            Some(runs::enqueue(db, *thread, run).await?)
        } else {
            let watched = self.is_watched(*thread);
            record
                .as_mut()
                .ok_or(Error::NoThread(*thread))?
                .touch(db, |current| Lifecycle {
                    unread: current.unread || !watched,
                    ..current.clone()
                })
                .await?;
            None
        };
        StoredWake::create()
            .thread(key)
            .task(task_key)
            .sequence(sequence)
            .run(run.map(|run| run.as_uuid().as_bytes().to_vec()))
            .exec(db)
            .await?;
        Ok(run.map_or(Woken::Entry, Woken::Run))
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
    async fn checkout_for(
        &self,
        db: &mut dyn toasty::Executor,
        project: Option<&str>,
    ) -> Result<Checkout, Error> {
        let cwd = match project {
            Some(project) => store::StoredProject::require(db, project).await?.path,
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
