//! A local environment's ACP threads, durable run queue, project metadata, and
//! transcript.
//!
//! Each feature module adds the [`Workspace`] methods that serve its rows, so
//! the inherent implementation is deliberately spread across the module tree.

#![expect(
    clippy::multiple_inherent_impl,
    reason = "Workspace is implemented feature by feature across its child modules"
)]

mod blobs;
mod capacity;
pub(crate) mod db;
mod delegations;
mod drafts;
pub(crate) mod files;
mod git;
mod harnesses;
mod ids;
pub(crate) mod journal;
pub(crate) mod projects;
mod receipts;
mod reconcile;
pub(crate) mod requests;
pub(crate) mod reservations;
pub(crate) mod runs;
mod runtime;
mod sessions;
mod state_dir;
mod supervisor;
pub(crate) mod threads;
pub(crate) mod transcript;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Serialize, de::DeserializeOwned};
use tokio::{sync::Notify, time};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{EntryId, RunId, ThreadId};

use self::{db::Database, supervisor::SupervisorMsg};
pub(crate) use self::{
    delegations::{DelegatedRun, Delegation, Dispatch, Outcome},
    files::FileError,
    ids::StoredId,
    journal::{Change, LiveUpdate, WatchLease},
};

pub(crate) fn json<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    Ok(serde_json::to_string(value)?)
}

pub(crate) fn from_json<T: DeserializeOwned>(value: &str) -> Result<T, Error> {
    serde_json::from_str(value).map_err(Error::corrupt)
}

pub(crate) fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

use crate::{
    config::{Config, HarnessConfig},
    error::Error,
    wire::{EntryPage, ThreadState, WaitResult},
    workspace::threads::Checkout,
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
    supervisor: tokio::sync::mpsc::UnboundedSender<SupervisorMsg>,
    catalogue: harnesses::Catalogue,
    /// Which quota group each waiting thread waits in.
    waits: capacity::Waits,
    /// Paths transiently held across filesystem work.
    pub(crate) reservations: reservations::Reservations,
    checks: tokio::sync::mpsc::UnboundedSender<String>,
    /// Woken when a task needs the task supervisor: stopped, or owed to a
    /// thread.
    pub(crate) delegations: Arc<Notify>,
    agent: sessions::AgentContext,
    pub(crate) closing: CancellationToken,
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
    #[expect(
        clippy::too_many_lines,
        reason = "opening the workspace initializes owners in dependency order"
    )]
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
        let (catalogue, catalogue_owner) = harnesses::Catalogue::new();
        let (reservations, reservation_inbox) = reservations::Reservations::new();
        let (capacity, waits) = capacity::Capacity::new(config.quota_groups.clone());
        let journal = Arc::new(journal::Journal::new(
            config.environment.clone(),
            &config.harnesses,
            catalogue.clone(),
            waits.clone(),
        ));
        let writer_journal = Arc::clone(&journal);
        let db = Database::open(&path, writer_journal).await?;
        let identity = state_dir::DbIdentity::of(&path).map_err(|source| OpenError::Resolve {
            path: path.clone(),
            source,
        })?;
        let db = Arc::new(db);
        let blobs = blobs::BlobStore::open(&dir, Arc::clone(&db))?;
        let closing = CancellationToken::new();
        let scratch = threads::root(&dir, &closing).await?;
        if !state.is_fresh() {
            reconcile::reconcile_startup(&dir, blobs.root(), &db).await?;
        }
        // Settlement runs before any thread can be admitted, so attempts left
        // running by a previous process cannot hold quota slots.
        db.write(async |tx| {
            git::refresh_checkouts(tx).await?;
            runs::recover(tx).await
        })
        .await
        .map_err(OpenError::Recover)?;
        let (supervisor, inbox) = tokio::sync::mpsc::unbounded_channel();
        let (checks, check_inbox) = tokio::sync::mpsc::unbounded_channel();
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
            supervisor,
            catalogue,
            waits,
            reservations,
            checks,
            delegations: Arc::new(Notify::new()),
            agent: sessions::AgentContext::new(&config.environment, &config.socket),
            closing,
            jobs: TaskTracker::new(),
            harness_processes: Arc::default(),
        });
        let supervisor = Self::supervise(Arc::downgrade(&workspace), inbox, capacity);
        let catalogue = Arc::clone(&workspace).catalogue(catalogue_owner, check_inbox);
        let reservations = Arc::clone(&workspace).keep_reservations(reservation_inbox);
        let supervisor = async move {
            tokio::join!(supervisor, catalogue, reservations);
        };
        Ok((workspace, supervisor))
    }

    pub(crate) async fn resume(
        self: &Arc<Self>,
        supervisor: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), Error> {
        self.jobs.spawn(supervisor);
        let (configurations, queued) = self
            .db
            .read(async |db| {
                Ok((
                    threads::pending_configurations(db).await?,
                    runs::queued_threads(db).await?,
                ))
            })
            .await?;
        for (thread, id) in configurations {
            self.post(thread, supervisor::ThreadMsg::Configure { id, reply: None });
        }
        self.restore_lines(&queued).await?;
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
            .read(async move |db| {
                Ok((
                    journal.cursor(db).await?.seq,
                    projects::project_rows(db).await?,
                ))
            })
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
            .read(async move |db| Ok((journal.cursor(db).await?, journal.directory(db).await?)))
            .await
    }

    pub(crate) async fn read_project(&self, path: &str) -> Result<crate::wire::Project, Error> {
        let path = path.to_owned();
        self.db
            .read(async move |db| {
                Ok(projects::StoredProject::require(db, &path)
                    .await?
                    .into_project())
            })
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
            .read(async move |db| {
                Ok((
                    journal.cursor(db).await?.seq,
                    threads::thread_rows(db, archived, project.as_deref()).await?,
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
    fn summaries(&self, records: Vec<threads::ThreadRecord>) -> Vec<crate::wire::ThreadSummary> {
        let mut threads: Vec<_> = records
            .into_iter()
            .map(|mut record| {
                record.summary.harness_name = self.harness_name(&record.summary.harness).to_owned();
                (record.summary, record.activity)
            })
            .collect();
        threads.sort_by_cached_key(|(thread, activity)| {
            threads::sort_key(thread.shelf, &thread.lifecycle, activity, thread.id)
        });
        threads.into_iter().map(|(thread, _)| thread).collect()
    }

    pub(crate) async fn state(&self, thread: ThreadId) -> Result<ThreadState, Error> {
        let views = Arc::clone(&self.db);
        let catalogue = self.catalogue.clone();
        let waits = self.waits.clone();
        let mut state = self
            .db
            .read(async move |db| {
                let mut state = threads::state_row(db, thread, &catalogue, &waits).await?;
                state.live = views.live().snapshot(thread).3;
                Ok(state)
            })
            .await?;
        threads::project(&mut state);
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
            viz_protocol::EntryAnchor::Before { .. }
            | viz_protocol::EntryAnchor::After { .. }
            | viz_protocol::EntryAnchor::Around { .. } => viz_protocol::limits::PAGE_WIRE_BYTES,
        };
        self.db
            .read(async move |db| transcript::entries(db, thread, anchor, limit, budget).await)
            .await
    }

    /// Reads one stored transcript entry, bounded to `limit` bytes.
    pub(crate) async fn read_entry(
        &self,
        thread: ThreadId,
        entry: EntryId,
        limit: usize,
    ) -> Result<(Vec<u8>, u64, u64), Error> {
        transcript::read_entry(self, thread, entry, limit).await
    }

    pub(crate) async fn watch_snapshot(
        &self,
        thread: ThreadId,
    ) -> Result<(viz_protocol::JournalCursor, viz_protocol::ThreadSnapshot), Error> {
        let journal = Arc::clone(&self.journal);
        self.db
            .read(async move |db| {
                let cursor = journal.cursor(db).await?;
                let state = journal.state(db, thread).await?;
                let page = transcript::entries(
                    db,
                    thread,
                    viz_protocol::EntryAnchor::Latest,
                    500,
                    viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
                )
                .await?;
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
            .read(async move |db| journal.replay(db, since, thread).await)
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
                .read(async move |db| {
                    let run = runs::read_run(db, thread, requested).await?;
                    let done = match requested {
                        Some(_) => run
                            .as_ref()
                            .is_none_or(|run| !runs::is_open(run.state.status())),
                        None => !runs::is_working(db, thread).await?,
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
            .read(async move |db| blobs::stat(db, thread, &id).await)
            .await
    }

    pub(crate) async fn read_blob(&self, blob_id: &str, max_bytes: u64) -> Result<Vec<u8>, Error> {
        self.blobs
            .open_blob(blob_id)
            .await?
            .read(max_bytes.min(viz_protocol::limits::ATTACHMENT_TOTAL_BYTES as u64))
            .await
    }

    /// Stages one complete principal-owned upload.
    pub(crate) async fn stage_blob(
        &self,
        principal_key: &str,
        name: String,
        mime: String,
        bytes: Vec<u8>,
    ) -> Result<viz_protocol::BlobInfo, Error> {
        blobs::validate_name(&name)?;
        let blob = self.blobs.stage_bytes(principal_key, bytes, &mime).await?;
        Ok(viz_protocol::BlobInfo {
            reference: viz_protocol::BlobRef {
                blob: viz_protocol::BlobDigest::try_from(blob.id)?,
                name,
                mime,
            },
            size: blob.size,
        })
    }

    /// Reads one thread-owned attachment, bounded to `limit` bytes and
    /// serving a persisted preview for oversized raster images.
    pub(crate) async fn read_attachment(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: viz_protocol::ContentVariant,
        limit: usize,
    ) -> Result<(Vec<u8>, u64, String), Error> {
        if let viz_protocol::ContentVariant::Preview { max_px } = variant {
            let info = self.stat_blob(thread, attachment).await?;
            if let Some(chunk) = self
                .preview(
                    files::Source::Blob {
                        id: info.reference.blob.as_str(),
                        size: info.size,
                        mime: &info.reference.mime,
                    },
                    max_px,
                    limit,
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
            .read(async move |db| {
                let info = blobs::stat(db, thread, &attachment).await?;
                Ok((
                    blobs.open_file(info.reference.blob.as_str())?,
                    info.reference.mime,
                ))
            })
            .await?;
        let (bytes, total) = file.range(0, limit).await?;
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
                    .read(async move |db| threads::thread_cwd(db, thread).await)
                    .await?,
            ),
            Some(viz_protocol::FileRoot::Project { project }) => Some(
                self.db
                    .read(async move |db| {
                        Ok(projects::StoredProject::require(db, &project).await?.path)
                    })
                    .await?,
            ),
            None => None,
        };
        files::resolve_path(base.as_deref().map(Path::new), path)
            .map_err(Error::file("resolve the path"))
    }

    /// Reads one regular file on the server, bounded to `limit` bytes and
    /// serving a persisted, revision-keyed preview for oversized raster images.
    pub(crate) async fn read_file(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
        variant: viz_protocol::ContentVariant,
        limit: usize,
    ) -> Result<(Vec<u8>, u64, String), Error> {
        let resolved = self.resolve_file_path(root, path).await?;
        let read_path = resolved.clone();
        let read =
            tokio::task::spawn_blocking(move || read_file_blocking(&read_path, variant, limit))
                .await
                .map_err(Error::worker("file reader"))??;
        let FileRead {
            bytes,
            total,
            mime,
            revision,
            preview_px,
        } = read;
        let Some(clamped) = preview_px else {
            return Ok((bytes, total, mime));
        };
        if let Some((bytes, total, mime)) = self
            .preview(
                files::Source::File {
                    path: &resolved,
                    revision,
                    mime: &mime,
                },
                clamped,
                limit,
            )
            .await?
        {
            return Ok((bytes, total, mime));
        }
        // The source fits once decoded after all; serve its original bytes.
        let (bytes, total) = tokio::task::spawn_blocking(move || {
            let mut file =
                files::RegularFile::open(&resolved).map_err(Error::file("open the image"))?;
            files::verify_revision(file.revision(), revision)
                .map_err(Error::file("open the image"))?;
            file.read_range(0, limit)
                .map_err(Error::file("read the image"))
        })
        .await
        .map_err(Error::worker("file reader"))??;
        Ok((bytes, total, mime))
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
    async fn checkout_for(
        &self,
        db: &mut sqlx::SqliteConnection,
        project: Option<&str>,
    ) -> Result<Checkout, Error> {
        let cwd = match project {
            Some(project) => projects::StoredProject::require(db, project).await?.path,
            None => projects::path_text(&self.cwd)?.to_owned(),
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

/// Reads one bounded regular file, requesting a server-side render when its
/// header says the image is larger than the requested dimension.
fn read_file_blocking(
    read_path: &Path,
    variant: viz_protocol::ContentVariant,
    limit: usize,
) -> Result<FileRead, Error> {
    let mut file = files::RegularFile::open(read_path).map_err(Error::file("open the file"))?;
    let revision = file.revision();
    match variant {
        viz_protocol::ContentVariant::Original => {
            let (bytes, total) = file
                .read_range(0, limit)
                .map_err(Error::file("read the file"))?;
            let mime = files::sniff_mime(read_path, &bytes);
            Ok(FileRead {
                bytes,
                total,
                mime: mime.to_owned(),
                revision,
                preview_px: None,
            })
        }
        viz_protocol::ContentVariant::Preview { max_px } => {
            let clamped = files::clamp_px(max_px);
            let (header, total) = file
                .read_range(0, files::HEADER_PROBE_BYTES)
                .map_err(Error::file("inspect the image"))?;
            let mime = files::sniff_mime(read_path, &header);
            if !files::is_raster_image_mime(mime)
                || files::probe_dimensions(&header)
                    .is_some_and(|(width, height)| width <= clamped && height <= clamped)
            {
                let (bytes, total) = file
                    .read_range(0, limit)
                    .map_err(Error::file("read the image"))?;
                Ok(FileRead {
                    bytes,
                    total,
                    mime: mime.to_owned(),
                    revision,
                    preview_px: None,
                })
            } else {
                Ok(FileRead {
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

/// A bounded file read prepared on the blocking pool, with a render request
/// when the preview needs a server-side downscale.
struct FileRead {
    bytes: Vec<u8>,
    total: u64,
    mime: String,
    revision: u64,
    preview_px: Option<u32>,
}
