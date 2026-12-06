//! A local environment's ACP threads, durable run queue, project metadata, and
//! transcript.

mod admission;
mod agent;
mod attachments;
mod blobs;
mod checkouts;
pub(crate) mod db;
pub(crate) mod decisions;
mod delegations;
mod drafts;
mod files;
mod folders;
mod git;
mod harnesses;
mod import;
pub(crate) mod journal;
mod notifications;
mod previews;
mod project_wire;
mod projects;
mod receipts;
mod reconcile;
mod requests;
pub(crate) mod rpc;
pub(crate) mod runs;
mod runtime;
mod scratch;
mod sessions;
mod state_dir;
mod state_wire;
pub(crate) mod store;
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
    delegations::{DelegatedRun, Delegation, Dispatch, Outcome},
    files::FileError,
    notifications::{Change, WatchLease},
};
use self::{db::Database, worker::SupervisorMsg};
use crate::{
    config::{Config, HarnessConfig},
    error::Error,
    wire::{EntryPage, ThreadState, WaitResult},
    workspace::decisions::placement::Checkout,
};

pub(crate) struct Workspace {
    /// Concurrent WAL reader pool paired with a serialized synchronous SQLite
    /// writer thread.
    pub(crate) db: Arc<Database>,
    pub(crate) journal: Arc<journal::Journal>,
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
    blobs: blobs::BlobStore,
    /// Canonical parent of the worktrees viz creates. A checkout below it
    /// also needs a matching ownership marker before viz can remove it.
    worktrees: PathBuf,
    default_harness: Option<String>,
    harnesses: BTreeMap<String, HarnessConfig>,
    quota_groups: BTreeMap<String, i64>,
    supervisor: tokio::sync::mpsc::UnboundedSender<SupervisorMsg>,
    checks: tokio::sync::mpsc::UnboundedSender<String>,
    /// Woken when a task needs the task supervisor: stopped, or owed to a
    /// thread.
    pub(crate) delegations: Arc<Notify>,
    agent: agent::AgentContext,
    closing: CancellationToken,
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
    pub(crate) async fn open(
        config: &Config,
    ) -> Result<(Arc<Self>, impl Future<Output = ()> + Send + use<>), OpenError> {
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
        let path = state.database().to_owned();
        let journal = Arc::new(journal::Journal::new(
            config.environment.clone(),
            &config.harnesses,
        ));
        let writer_journal = Arc::clone(&journal);
        let (db, identity) = tokio::task::spawn_blocking(move || {
            let db = Database::open(&path, writer_journal)?;
            let identity =
                state_dir::DbIdentity::of(&path).map_err(|source| OpenError::Resolve {
                    path: path.clone(),
                    source,
                })?;
            Ok::<_, OpenError>((db, identity))
        })
        .await??;
        let db = Arc::new(db);
        let blobs = blobs::BlobStore::open(&dir, Arc::clone(&db))?;
        let closing = CancellationToken::new();
        let scratch = scratch::root(&dir, &closing).await?;
        if !state.is_fresh() {
            reconcile::reconcile_startup(&dir, blobs.root(), &db).await?;
        }
        // Settlement, and removal of waits without queued work, run before any
        // worker can admit queued work, so attempts and dead waits left by a
        // previous process cannot consume capacity.
        db.write(|tx| {
            git::refresh_checkouts(tx)?;
            runs::recover(tx)
        })
        .await
        .map_err(OpenError::Recover)?;
        let (supervisor, inbox) = tokio::sync::mpsc::unbounded_channel();
        let (checks, catalogue) = tokio::sync::mpsc::unbounded_channel();
        let workspace = Arc::new(Self {
            db,
            journal,
            state,
            identity,
            environment: config.environment.clone(),
            cwd,
            dir,
            scratch,
            blobs,
            worktrees,
            default_harness: config.default_harness.clone(),
            harnesses: config.harnesses.clone(),
            quota_groups: config.quota_groups.clone(),
            supervisor,
            checks,
            delegations: Arc::new(Notify::new()),
            agent: agent::AgentContext::new(&config.environment, &config.socket),
            closing,
            jobs: TaskTracker::new(),
            harness_processes: Arc::default(),
        });
        let worker = Self::supervise(Arc::downgrade(&workspace), inbox);
        let catalogue = Arc::clone(&workspace).catalogue(catalogue);
        let supervisor = async move {
            tokio::join!(worker, catalogue);
        };
        Ok((workspace, supervisor))
    }

    pub(crate) async fn resume(
        self: &Arc<Self>,
        supervisor: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), Error> {
        self.recover_worktree_removals().await?;
        self.jobs.spawn(supervisor);
        let (configurations, queued) = self
            .db
            .read(|db| {
                Ok((
                    store::pending_configurations(db)?,
                    runs::queued_threads(db)?,
                ))
            })
            .await?;
        for (thread, id) in configurations {
            self.post(thread, worker::ThreadMsg::Configure { id, reply: None });
        }
        for thread in queued {
            self.wake(thread);
        }
        self.jobs.spawn(Arc::clone(self).reconcile_forever());
        self.jobs.spawn(Arc::clone(self).watch_branches());
        Ok(())
    }

    pub(crate) async fn list_projects(&self) -> Result<viz_protocol::ProjectList, Error> {
        let journal = Arc::clone(&self.journal);
        let (rev, mut projects) = self
            .db
            .read(move |db| Ok((journal.cursor(db)?.seq, store::project_rows(db)?)))
            .await?;
        projects.sort_by_key(|project| project.settings.order.unwrap_or(i64::MAX));
        Ok(viz_protocol::ProjectList { rev, projects })
    }

    /// The frozen directory and its cursor are read in the same WAL snapshot.
    pub(crate) async fn snapshot(
        &self,
    ) -> Result<
        (
            viz_protocol::JournalCursor,
            Vec<viz_protocol::WorkspaceChange>,
        ),
        Error,
    > {
        let journal = Arc::clone(&self.journal);
        self.db
            .read(move |db| Ok((journal.cursor(db)?, journal.directory(db)?)))
            .await
    }

    pub(crate) async fn read_project(&self, path: &str) -> Result<crate::wire::Project, Error> {
        let path = path.to_owned();
        self.db
            .read(move |db| Ok(store::StoredProject::require(db, &path)?.into_project()))
            .await
    }

    pub(crate) async fn list_threads(
        &self,
        archived: Option<bool>,
        project: Option<&str>,
    ) -> Result<viz_protocol::ThreadList, Error> {
        let project = project.map(str::to_owned);
        let journal = Arc::clone(&self.journal);
        let (rev, records) = self
            .db
            .read(move |db| {
                Ok((
                    journal.cursor(db)?.seq,
                    store::thread_rows(db, archived, project.as_deref())?,
                ))
            })
            .await?;
        Ok(viz_protocol::ThreadList {
            rev,
            threads: self.summaries(records),
        })
    }

    /// Summaries for thread records, with their harness names and worktree
    /// branches, in list order.
    fn summaries(&self, records: Vec<store::ThreadRecord>) -> Vec<crate::wire::ThreadSummary> {
        let mut threads: Vec<_> = records
            .into_iter()
            .map(|mut record| {
                record.summary.harness_name = self.harness_name(&record.summary.harness).to_owned();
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
        let views = Arc::clone(&self.db);
        let mut state = self
            .db
            .read(move |db| {
                let mut state = store::state_row(db, thread)?;
                state.live = views.live().snapshot(thread).3;
                Ok(state)
            })
            .await?;
        state_wire::project(&mut state);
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

    pub(crate) async fn watch_snapshot(
        &self,
        thread: ThreadId,
    ) -> Result<(viz_protocol::JournalCursor, viz_protocol::ThreadSnapshot), Error> {
        let journal = Arc::clone(&self.journal);
        self.db
            .read(move |db| {
                let cursor = journal.cursor(db)?;
                let state = journal::Journal::state(db, thread)?;
                let page = store::entries(
                    db,
                    thread,
                    viz_protocol::EntryAnchor::Latest,
                    500,
                    viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
                )?;
                Ok((
                    cursor,
                    viz_protocol::ThreadSnapshot {
                        page,
                        state,
                        resumed: false,
                    },
                ))
            })
            .await
    }

    pub(crate) async fn replay(
        &self,
        since: viz_protocol::JournalCursor,
        thread: Option<ThreadId>,
    ) -> Result<Option<(viz_protocol::JournalCursor, Vec<journal::Payload>, bool)>, Error> {
        let journal = Arc::clone(&self.journal);
        self.db
            .read(move |db| journal.replay(db, since, thread))
            .await
    }

    pub(crate) fn live_snapshot(
        &self,
        thread: ThreadId,
    ) -> (u64, u64, u64, Option<viz_protocol::LiveTurn>) {
        self.db.live().snapshot(thread)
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
            .open_blob(blob_id)
            .await?
            .read(max_bytes.min(viz_protocol::limits::ATTACHMENT_TOTAL_BYTES as u64))
            .await
    }

    /// Begins a disk-streamed upload into `$STATE/<env>/blobs/uploads/`.
    pub(crate) async fn begin_upload(&self, principal: &str) -> Result<StagedUpload, Error> {
        self.blobs.begin_upload(principal.to_owned()).await
    }

    /// Commits a disk-streamed upload under a principal-scoped stage.
    pub(crate) async fn stage_committed_blob(
        &self,
        principal_key: &str,
        name: String,
        mime: String,
        upload: Option<StagedUpload>,
        expected_size: u64,
    ) -> Result<viz_protocol::BlobInfo, Error> {
        attachments::validate_name(&name)?;
        let blob = self
            .blobs
            .stage_upload(
                upload,
                expected_size,
                principal_key.to_owned(),
                mime.clone(),
            )
            .await?;
        Ok(viz_protocol::BlobInfo {
            reference: viz_protocol::BlobRef {
                blob: viz_protocol::BlobDigest::try_from(blob.id)?,
                name,
                mime,
            },
            size: blob.size,
        })
    }

    /// Reads one content-plane chunk for a thread-owned attachment, serving a
    /// persisted preview for oversized raster images.
    pub(crate) async fn read_attachment_chunk(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: viz_protocol::ContentVariant,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64, String), Error> {
        if let viz_protocol::ContentVariant::Preview { max_px } = variant {
            let info = self.stat_blob(thread, attachment).await?;
            if let Some(chunk) = self
                .preview_chunk(
                    previews::Source::Blob {
                        id: info.reference.blob.as_str(),
                        size: info.size,
                        mime: &info.reference.mime,
                    },
                    max_px,
                    offset,
                    len,
                )
                .await?
            {
                return Ok(chunk);
            }
        }
        let attachment = attachment.to_owned();
        let blobs = self.blobs.clone();
        let (file, mime) = self
            .db
            .read(move |db| {
                let info = attachments::stat(db, thread, &attachment)?;
                Ok((
                    blobs.open_file(info.reference.blob.as_str())?,
                    info.reference.mime,
                ))
            })
            .await?;
        let (bytes, total) = file.range(offset, len).await?;
        Ok((bytes, total, mime))
    }

    /// Resolves a client file path against an optional thread or project root.
    pub(super) async fn resolve_file_path(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
    ) -> Result<PathBuf, Error> {
        if Path::new(path).is_absolute() || path.starts_with('~') {
            return files::resolve_path(None, path).map_err(Error::file("resolve the path"));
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
            .map_err(Error::file("resolve the path"))
    }

    /// Reads one content-plane chunk for a regular file on the server, serving
    /// a persisted, revision-keyed preview for oversized raster images.
    pub(crate) async fn read_file_chunk(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
        variant: viz_protocol::ContentVariant,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64, String, u64), Error> {
        let resolved = self.resolve_file_path(root, path).await?;
        let read_path = resolved.clone();
        let chunk = tokio::task::spawn_blocking(move || {
            read_file_chunk_blocking(&read_path, variant, offset, len)
        })
        .await
        .map_err(Error::worker("file reader"))??;
        let FileChunk {
            bytes,
            total,
            mime,
            revision,
            preview_px,
        } = chunk;
        let Some(clamped) = preview_px else {
            return Ok((bytes, total, mime, revision));
        };
        if let Some((bytes, total, mime)) = self
            .preview_chunk(
                previews::Source::File {
                    path: &resolved,
                    revision,
                    mime: &mime,
                },
                clamped,
                offset,
                len,
            )
            .await?
        {
            return Ok((bytes, total, mime, revision));
        }
        // The source fits once decoded after all; serve its original bytes.
        let (bytes, total) = tokio::task::spawn_blocking(move || {
            let mut file =
                files::RegularFile::open(&resolved).map_err(Error::file("open the image"))?;
            previews::verify_revision(file.revision(), revision)
                .map_err(Error::file("open the image"))?;
            file.read_range(offset, len)
                .map_err(Error::file("read the image"))
        })
        .await
        .map_err(Error::worker("file reader"))??;
        Ok((bytes, total, mime, revision))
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

/// Reads one chunk of a regular file, requesting a server-side render when
/// its header says the image is larger than the requested dimension.
fn read_file_chunk_blocking(
    read_path: &Path,
    variant: viz_protocol::ContentVariant,
    offset: u64,
    len: usize,
) -> Result<FileChunk, Error> {
    let mut file = files::RegularFile::open(read_path).map_err(Error::file("open the file"))?;
    let revision = file.revision();
    match variant {
        viz_protocol::ContentVariant::Original => {
            let (bytes, total) = file
                .read_range(offset, len)
                .map_err(Error::file("read the file"))?;
            let mime = if offset == 0 {
                files::sniff_mime(read_path, &bytes)
            } else {
                mime_guess::from_path(read_path)
                    .first_raw()
                    .unwrap_or("application/octet-stream")
            };
            Ok(FileChunk {
                bytes,
                total,
                mime: mime.to_owned(),
                revision,
                preview_px: None,
            })
        }
        viz_protocol::ContentVariant::Preview { max_px } => {
            let clamped = thumbs::clamp_px(max_px);
            let (header, total) = file
                .read_range(0, thumbs::HEADER_PROBE_BYTES)
                .map_err(Error::file("inspect the image"))?;
            let mime = files::sniff_mime(read_path, &header);
            if !thumbs::is_raster_image_mime(mime)
                || thumbs::probe_dimensions(&header)
                    .is_some_and(|(w, h)| w <= clamped && h <= clamped)
            {
                let end = offset.saturating_add(len as u64);
                if end <= header.len() as u64 {
                    let start = usize::try_from(offset).unwrap_or(header.len());
                    let finish = usize::try_from(end).unwrap_or(header.len());
                    return Ok(FileChunk {
                        bytes: header[start..finish].to_vec(),
                        total,
                        mime: mime.to_owned(),
                        revision,
                        preview_px: None,
                    });
                }
                let (bytes, total) = file
                    .read_range(offset, len)
                    .map_err(Error::file("read the image"))?;
                Ok(FileChunk {
                    bytes,
                    total,
                    mime: mime.to_owned(),
                    revision,
                    preview_px: None,
                })
            } else {
                Ok(FileChunk {
                    bytes: Vec::new(),
                    total,
                    mime: mime.to_owned(),
                    revision,
                    preview_px: Some(clamped),
                })
            }
        }
    }
}

/// A file chunk prepared on the blocking pool, with a render request when the
/// preview needs a server-side downscale.
struct FileChunk {
    bytes: Vec<u8>,
    total: u64,
    mime: String,
    revision: u64,
    preview_px: Option<u32>,
}
