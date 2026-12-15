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
pub(crate) mod bots;
pub(crate) mod broadcast;
mod columns;
pub(crate) mod db;
mod delegations;
mod delivery;
mod dirty;
mod drafts;
mod entry_store;
pub(crate) mod files;
mod git;
mod harnesses;
mod ids;
pub(crate) mod projects;
mod receipts;
mod reconcile;
pub(crate) mod requests;
pub(crate) mod reservations;
pub(crate) mod runs;
mod runtime;
mod segments;
mod sessions;
mod state_dir;
mod supervisor;
pub(crate) mod threads;
mod tools;
pub(crate) use tools::ToolCall;
#[cfg(feature = "test-util")]
pub mod test_util;
pub(crate) mod transcript;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use tokio::time;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{
    EntryId, EnvironmentId, RunId, ThreadId, ThreadWait, ThreadWaitEnd, ThreadWaited,
};

pub(crate) use self::{
    broadcast::{Change, WatchLease},
    delegations::{
        DelegatedRun, Delegation, Dispatch, Outcome, RecordedDelegation, Target, TaskState,
    },
    dirty::Work,
    files::FileError,
    ids::StoredId,
};
use self::{db::Database, supervisor::SupervisorMsg};

pub(crate) fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

use crate::{
    config::{Config, HarnessConfig},
    error::Error,
    wire::{EntryPage, ThreadState, WaitEnd, WaitResult, WaitUntil},
};

pub(crate) type DirectoryEvents = tokio::sync::broadcast::Receiver<Change>;

pub(crate) struct DirectoryBaseline {
    pub(crate) updates: tokio::sync::broadcast::Receiver<Change>,
    pub(crate) seq: u64,
    pub(crate) changes: Vec<viz_protocol::WorkspaceChange>,
}

pub(crate) struct Workspace {
    /// Concurrent WAL readers paired with one serialized writer.
    pub(crate) db: Arc<Database>,
    pub(crate) broadcast: Arc<broadcast::Publication>,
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
    catalog: harnesses::Catalogs,
    /// Paths transiently held across filesystem work.
    pub(crate) reservations: reservations::Reservations,
    checks: tokio::sync::mpsc::UnboundedSender<String>,
    pub(crate) tools: tools::ThreadTools,
    pub(crate) bots: bots::Bots,
    pub(crate) platforms: bots::platforms::Platforms,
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
    /// Opens the workspace in `config`'s state directory. Its threads' tool
    /// calls over ACP go to `tool_calls`, for the server to answer.
    #[expect(
        clippy::too_many_lines,
        reason = "opening the workspace initializes owners in dependency order"
    )]
    pub(crate) async fn open(
        config: &Config,
        tool_calls: tokio::sync::mpsc::UnboundedSender<ToolCall>,
    ) -> Result<(Arc<Self>, impl Future<Output = ()> + Send + use<>), OpenError> {
        let dir = config.state.environment(&config.environment);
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
        let (catalog, catalog_owner) = harnesses::Catalogs::new(config.harnesses.keys());
        let (reservations, reservation_owner) = reservations::Reservations::new();
        tokio::spawn(reservation_owner);
        let broadcast = Arc::new(broadcast::Publication::new(
            config.environment.clone(),
            &config.harnesses,
        ));
        let db = Database::open(&path, Arc::clone(&broadcast)).await?;
        let identity = state_dir::DbIdentity::of(&path).map_err(|source| OpenError::Resolve {
            path: path.clone(),
            source,
        })?;
        let db = Arc::new(db);
        let blobs = blobs::BlobStore::open(&dir, Arc::clone(&db), reservations.clone())?;
        let closing = CancellationToken::new();
        let scratch = threads::root(&dir, &closing).await?;
        if !state.is_fresh() {
            reconcile::Collection {
                dir: &dir,
                scratch: &scratch,
                blobs: &blobs,
                db: &db,
                reservations: &reservations,
                #[cfg(feature = "test-util")]
                blob_find_gate: None,
            }
            .run()
            .await
            .map_err(reconcile::ReconcileError::Read)?;
        }
        let bots = bots::Bots::open(&dir, config, closing.clone())
            .await
            .map_err(OpenError::Recover)?;
        // Settlement runs before any thread can claim a run, so attempts left
        // running by a previous process cannot block their threads. Their
        // checked commits are already in Git; read those first so recovery
        // keeps the evidence SQLite had not committed yet.
        let checkpoints = {
            let rows = db
                .read(async |db| {
                    Ok(sqlx::query!(
                        "SELECT r.id AS \"id!\", t.bot AS \"bot!\"
                         FROM runs r JOIN threads t ON t.id = r.thread
                         WHERE r.status = 'running' AND t.bot IS NOT NULL
                           AND r.kind <> 'repo'"
                    )
                    .fetch_all(&mut *db)
                    .await?)
                })
                .await
                .map_err(OpenError::Recover)?;
            let mut checkpoints = std::collections::HashMap::new();
            for row in rows {
                let Ok(run) = RunId::from_stored(&row.id) else {
                    continue;
                };
                let Ok(bot) = row.bot.parse::<viz_protocol::BotHandle>() else {
                    continue;
                };
                if let Some(commit) = bots
                    .find_run_commit(&bot, run, &closing)
                    .await
                    .map_err(OpenError::Recover)?
                {
                    checkpoints.insert(run, viz_protocol::RunCheckpoint::Committed { commit });
                }
            }
            checkpoints
        };
        let declared_bots = Arc::clone(&config.bots);
        db.write(move |mut tx| async move {
            tx.reconcile_membership().await?;
            runs::recover_with(&mut tx, &declared_bots, &checkpoints).await?;
            tx.commit(())
        })
        .await
        .map_err(OpenError::Recover)?;
        let (platforms, platform_asks) = bots::platforms::Platforms::new();
        let (supervisor, inbox) = tokio::sync::mpsc::unbounded_channel();
        let (checks, check_inbox) = tokio::sync::mpsc::unbounded_channel();
        let workspace = Arc::new(Self {
            db,
            broadcast,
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
            catalog,
            reservations,
            checks,
            tools: tools::ThreadTools::new(&config.environment, &config.socket, tool_calls),
            bots,
            platforms,
            closing,
            jobs: TaskTracker::new(),
            harness_processes: Arc::default(),
        });
        if let Err(error) = workspace.cleanup_integrated_dreams().await {
            tracing::warn!(%error, "cleaning up integrated dreams");
        }
        workspace
            .recover_unbound()
            .await
            .map_err(OpenError::Recover)?;
        let changes = workspace.subscribe();
        let supervisor = Self::supervise(Arc::downgrade(&workspace), inbox, changes);
        let catalog = Arc::clone(&workspace).catalog(catalog_owner, check_inbox);
        let timers = Arc::clone(&workspace).run_timers(workspace.subscribe());
        let platforms = Arc::clone(&workspace).run_platforms(platform_asks);
        let supervisor = async move {
            tokio::join!(supervisor, catalog, timers, platforms);
        };
        Ok((workspace, supervisor))
    }

    pub(crate) fn resume(self: &Arc<Self>, supervisor: impl Future<Output = ()> + Send + 'static) {
        self.jobs.spawn(supervisor);
        self.jobs.spawn(Arc::clone(self).reconcile_forever());
        self.jobs.spawn(Arc::clone(self).watch_branches());
    }

    /// The environment's persistent identity, minted with its database.
    pub(crate) fn environment_id(&self) -> EnvironmentId {
        self.db.environment_id()
    }

    pub(crate) async fn list_projects(&self) -> Result<viz_protocol::ProjectList, Error> {
        let mut pinned = self.db.pin().await?;
        let at = pinned.snapshot();
        let projects = projects::project_rows(at.db, &at.live.checkouts).await?;
        Ok(viz_protocol::ProjectList {
            rev: pinned.rev(),
            projects,
        })
    }

    /// The whole directory at one revision, with every change after it.
    pub(crate) async fn snapshot(&self) -> Result<DirectoryBaseline, Error> {
        let mut pinned = self.db.pin().await?;
        let changes = self.broadcast.directory(&mut pinned.snapshot()).await?;
        Ok(DirectoryBaseline {
            seq: pinned.rev(),
            changes,
            updates: pinned.updates,
        })
    }

    pub(crate) async fn read_project(&self, path: &str) -> Result<crate::wire::Project, Error> {
        let mut pinned = self.db.pin().await?;
        let at = pinned.snapshot();
        Ok(projects::StoredProject::require(at.db, path)
            .await?
            .into_project(&at.live.checkouts))
    }

    pub(crate) async fn list_threads(
        &self,
        archived: Option<bool>,
        project: Option<&str>,
    ) -> Result<viz_protocol::ThreadList, Error> {
        let mut pinned = self.db.pin().await?;
        let at = pinned.snapshot();
        let rows = threads::thread_rows(at.db, archived, project).await?;
        let threads = rows
            .into_iter()
            .map(|row| self.broadcast.summary(row, &at.live.checkouts))
            .collect();
        Ok(viz_protocol::ThreadList {
            rev: pinned.rev(),
            threads,
        })
    }

    /// `thread`'s whole state, never trimmed to a subscription's budget.
    pub(crate) async fn state(&self, thread: ThreadId) -> Result<ThreadState, Error> {
        let mut pinned = self.db.pin().await?;
        let mut state = pinned.snapshot().thread_state(thread).await?;
        state.live = pinned.live.preview(thread);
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

    /// Reads one stored transcript entry whole, with its encoded size and
    /// revision.
    pub(crate) async fn read_entry(
        &self,
        thread: ThreadId,
        entry: EntryId,
    ) -> Result<(viz_protocol::EntryContent, u64), Error> {
        transcript::read_entry(self, thread, entry).await
    }

    pub(crate) async fn watch_snapshot(
        &self,
        thread: ThreadId,
        stream: viz_protocol::WatchGeneration,
    ) -> Result<
        (
            DirectoryEvents,
            viz_protocol::Snapshot<viz_protocol::ThreadSnapshot>,
        ),
        Error,
    > {
        let mut pinned = self.db.pin().await?;
        let mut at = pinned.snapshot();
        let mut state = self.broadcast.state(&mut at, thread).await?;
        let page = transcript::entries(
            at.db,
            thread,
            viz_protocol::EntryAnchor::Latest,
            500,
            viz_protocol::limits::FIRST_PAGE_WIRE_BYTES,
        )
        .await?;
        state.live = pinned.live.preview(thread);
        let seq = pinned.rev();
        Ok((
            pinned.updates,
            viz_protocol::Snapshot {
                stream,
                seq,
                state: viz_protocol::ThreadSnapshot { page, state },
            },
        ))
    }

    /// Waits for run `requested` to end, or without one for the thread to go
    /// idle: no run open. With [`WaitUntil::DoneOrQuestion`] a question open
    /// on that work also ends the wait. Returns the run waited for, or the
    /// latest.
    pub(crate) async fn wait_run(
        &self,
        thread: ThreadId,
        requested: Option<RunId>,
        until: WaitUntil,
        timeout: Duration,
    ) -> Result<WaitResult, Error> {
        let mut changes = self.subscribe();
        let deadline = time::Instant::now() + timeout;
        let watched = [Work::Thread(thread)];
        loop {
            let (run, end) = self
                .db
                .read(async move |db| {
                    let (run, done) = if let Some(requested) = requested {
                        let run = runs::require_run(db, thread, requested).await?;
                        let done = run.state.status().is_settled();
                        (Some(run), done)
                    } else {
                        let run = runs::latest_run(db, thread).await?;
                        (run, !runs::Pending::Work.exists(db, thread).await?)
                    };
                    if done {
                        return Ok((run, Some(WaitEnd::Done)));
                    }
                    let question = match until {
                        WaitUntil::Done => None,
                        WaitUntil::DoneOrQuestion => requests::first_pending(db, thread, requested)
                            .await?
                            .map(threads::request),
                    };
                    Ok((run, question.map(WaitEnd::Question)))
                })
                .await?;
            if let Some(end) = end {
                return Ok(WaitResult { run, end });
            }
            if time::Instant::now() >= deadline || self.closing.is_cancelled() {
                return Ok(WaitResult {
                    run,
                    end: WaitEnd::TimedOut,
                });
            }
            tokio::select! {
                () = time::sleep_until(deadline) => {},
                () = self.closing.cancelled() => {},
                () = Change::next_touching(&mut changes, &watched) => {},
            }
        }
    }

    /// Waits for each of `waits` to end, as [`Self::wait_run`] would, and
    /// returns once any has: with every wait ended by then, or with none at
    /// the timeout.
    pub(crate) async fn wait_runs(
        &self,
        waits: Vec<ThreadWait>,
        timeout: Duration,
    ) -> Vec<ThreadWaited> {
        let mut pending: FuturesUnordered<_> = waits
            .into_iter()
            .map(|wait| async move {
                let end = match self
                    .wait_run(wait.thread, wait.run, WaitUntil::Done, timeout)
                    .await
                {
                    Ok(WaitResult {
                        end: WaitEnd::TimedOut | WaitEnd::Question(_),
                        ..
                    }) => None,
                    Ok(WaitResult {
                        run,
                        end: WaitEnd::Done,
                    }) => Some(ThreadWaitEnd::Done(run)),
                    Err(error) => Some(ThreadWaitEnd::Failed(crate::wire::rpc_error(&error))),
                };
                end.map(|end| ThreadWaited { wait, end })
            })
            .collect();
        let mut ended = Vec::new();
        while let Some(end) = pending.next().await {
            ended.extend(end);
            if !ended.is_empty() {
                break;
            }
        }
        // Waits that ended alongside the first are returned with it.
        while let Some(Some(end)) = pending.next().now_or_never() {
            ended.extend(end);
        }
        ended
    }

    /// Stores one whole content-addressed blob and returns its metadata.
    pub(crate) async fn put_blob(
        &self,
        name: String,
        mime: String,
        bytes: Vec<u8>,
    ) -> Result<viz_protocol::BlobInfo, Error> {
        blobs::validate_name(&name)?;
        let limit = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;
        if bytes.len() > limit {
            return Err(Error::invalid(format!(
                "blob too large to transfer ({} MiB > {} MiB)",
                (bytes.len() as u64).div_ceil(viz_protocol::limits::MIB as u64),
                (limit as u64).div_ceil(viz_protocol::limits::MIB as u64),
            )));
        }
        let stored = self.blobs.put(bytes, &mime).await?;
        Ok(viz_protocol::BlobInfo {
            reference: viz_protocol::BlobRef {
                blob: stored.id,
                name,
                mime,
            },
            size: stored.size,
        })
    }

    /// Reads one content-addressed blob, bounded to `limit` bytes.
    pub(crate) async fn read_blob_content(
        &self,
        blob: &viz_protocol::BlobDigest,
        limit: usize,
    ) -> Result<FileRead, Error> {
        self.blobs.read_content(blob, limit).await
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

    /// Reads one regular file on the server, bounded to `limit` bytes.
    pub(crate) async fn read_file(
        &self,
        root: Option<viz_protocol::FileRoot>,
        path: &str,
        limit: usize,
    ) -> Result<FileRead, Error> {
        let read_path = self.resolve_file_path(root, path).await?;
        tokio::task::spawn_blocking(move || read_file_blocking(&read_path, limit))
            .await
            .map_err(Error::worker("file reader"))?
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

    fn default_cwd(&self) -> &Path {
        &self.cwd
    }
}

/// Bytes read from one file or attachment, with its total size and media type.
type FileRead = (Vec<u8>, u64, String);

/// Reads one bounded regular file and sniffs its media type.
fn read_file_blocking(read_path: &Path, limit: usize) -> Result<FileRead, Error> {
    let mut file = files::RegularFile::open(read_path).map_err(Error::file("open the file"))?;
    let (bytes, total) = file
        .read_range(0, limit)
        .map_err(Error::file("read the file"))?;
    let mime = files::sniff_mime(read_path, &bytes);
    Ok((bytes, total, mime.to_owned()))
}
