//! Test seams for driving the real workspace from `tests/`.
//!
//! Compiled only with the `test-util` feature. The facade opens the workspace
//! against an isolated state directory, exposes the operations and internal
//! state simulations need, and keeps every internal type private.

#![expect(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "the test harness returns one TestError and panics only on broken harness fixtures"
)]

use std::{
    collections::BTreeMap,
    fmt, fs,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use sqlx::SqliteConnection;
use tokio::sync::broadcast::{self, error::TryRecvError};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AnsweredBy, BlobDigest, BlobInfo, ChildThread, ConfigOption, Draft, DraftBody, DraftId,
    DraftSummary, EntryAnchor, EntryPage, HarnessRequestId, LiveTurn, OptionChange, OptionChoice,
    OptionControl, Project, ProjectList, Prompt, RequestAnswer, RequestBody, RunId, SendInput,
    SlashCommand, StopThread, Stopped, ThreadChange, ThreadDeleted, ThreadId, ThreadState,
    ThreadSummary, WaitEnd, WaitResult, WaitUntil, WorkspaceChange,
};

use super::{
    Change, Work, Workspace,
    broadcast::{Record, RecordChange},
    columns::ObservedSession,
    db::{Tx, TxCommit},
    delegations,
    delivery::{ClaimInput, Draft as ClaimDraft, Preamble},
    drafts, git,
    projects::StoredProject,
    reconcile, requests,
    reservations::{Reservation, ReservationError},
    runs::{self, BoundAttempt, Head},
    segments::OpenSegment,
    supervisor::Turn,
    threads, transcript,
};
pub use super::{
    reservations::{Gate, Gated},
    runs::Configuration as PendingConfiguration,
};
use crate::{
    config::{Config, HarnessConfig},
    error::Error,
    rpc::{CallCtx, Principal},
};

/// Whether deleting a thread also removes its worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeRemoval {
    /// Keep the checkout.
    Keep,
    /// Remove the checkout.
    Remove,
}

/// A harness failure carrying the server's real error.
#[derive(Debug)]
pub struct TestError(Error);

impl TestError {
    /// An invalid request.
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self(Error::Invalid(message.into()))
    }

    /// A missing resource.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self(Error::NotFound(message.into()))
    }

    /// An unavailable resource or operation.
    #[must_use]
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self(Error::Unavailable(message.into()))
    }

    /// A harness fixture failure.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self(Error::corrupt(message.into()))
    }

    /// Whether the request was invalid.
    #[must_use]
    pub fn is_invalid(&self) -> bool {
        self.0.kind() == crate::error::Kind::Invalid
    }

    /// Whether a path was busy.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(&self.0, Error::Reservation(ReservationError::Busy(_)))
    }
}

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for TestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl From<Error> for TestError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

impl From<TestError> for Error {
    fn from(error: TestError) -> Self {
        error.0
    }
}

impl From<ReservationError> for TestError {
    fn from(error: ReservationError) -> Self {
        Self(Error::Reservation(error))
    }
}

impl From<viz_acp::Error> for TestError {
    fn from(error: viz_acp::Error) -> Self {
        Self(Error::Harness(error))
    }
}

impl From<sqlx::Error> for TestError {
    fn from(error: sqlx::Error) -> Self {
        Self(Error::Database(error))
    }
}

impl From<serde_json::Error> for TestError {
    fn from(error: serde_json::Error) -> Self {
        Self(Error::Json(error))
    }
}

impl From<std::io::Error> for TestError {
    fn from(error: std::io::Error) -> Self {
        Self(Error::Io(error))
    }
}

/// A stream of committed workspace changes, decoded into protocol values.
#[derive(Debug)]
pub struct ChangeStream(broadcast::Receiver<Change>);

/// Why a change stream stopped delivering changes.
#[derive(Debug)]
pub enum ChangeStreamError {
    Closed,
    Lagged(u64),
}

impl fmt::Display for ChangeStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("the change stream closed"),
            Self::Lagged(skipped) => write!(f, "the change stream lagged by {skipped}"),
        }
    }
}

impl std::error::Error for ChangeStreamError {}

/// One decoded committed change batch.
#[derive(Debug)]
pub struct ChangeBatch {
    pub records: Vec<SequencedRecord>,
}

impl ChangeBatch {
    fn decode(change: &Change) -> Self {
        match change {
            Change::Committed(batch) => Self {
                records: batch
                    .records
                    .iter()
                    .map(|record| SequencedRecord {
                        seq: record.seq,
                        record: TestRecord::from_record(record),
                    })
                    .collect(),
            },
            Change::Harnesses => Self {
                records: Vec::new(),
            },
        }
    }
}

/// One decoded record and its revision.
#[derive(Debug)]
pub struct SequencedRecord {
    pub seq: u64,
    pub record: TestRecord,
}

/// A published record in protocol form.
#[derive(Debug)]
pub enum TestRecord {
    Directory(WorkspaceChange),
    Thread {
        thread: ThreadId,
        change: ThreadChange,
    },
}

impl TestRecord {
    fn decoded<T: serde::de::DeserializeOwned>(encoded: &viz_protocol::Encoded<T>) -> T {
        let bytes = viz_protocol::encode(encoded).expect("encode a published record");
        viz_protocol::decode(&bytes).expect("decode a published record")
    }

    fn from_record(record: &Record) -> Self {
        match &record.change {
            RecordChange::Directory(encoded) => Self::Directory(Self::decoded(encoded)),
            RecordChange::Thread(encoded) => Self::Thread {
                thread: record.thread.expect("a thread record names its thread"),
                change: Self::decoded(encoded),
            },
        }
    }
}

impl ChangeStream {
    /// Begins a stream from the raw receiver.
    const fn from_receiver(receiver: broadcast::Receiver<Change>) -> Self {
        Self(receiver)
    }

    /// Takes the next published batch if one is ready.
    pub fn try_next(&mut self) -> Result<Option<ChangeBatch>, ChangeStreamError> {
        match self.0.try_recv() {
            Ok(change) => Ok(Some(ChangeBatch::decode(&change))),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Lagged(skipped)) => Err(ChangeStreamError::Lagged(skipped)),
            Err(TryRecvError::Closed) => Err(ChangeStreamError::Closed),
        }
    }

    /// Waits for the next published batch.
    pub async fn next(&mut self) -> Result<ChangeBatch, ChangeStreamError> {
        self.0
            .recv()
            .await
            .map(|change| ChangeBatch::decode(&change))
            .map_err(|error| match error {
                broadcast::error::RecvError::Lagged(skipped) => ChangeStreamError::Lagged(skipped),
                broadcast::error::RecvError::Closed => ChangeStreamError::Closed,
            })
    }

    /// Waits for the next change that names `thread`'s work.
    pub async fn next_touching(&mut self, thread: ThreadId) {
        Change::next_touching(&mut self.0, &[Work::Thread(thread)]).await;
    }
}

/// A fresh baseline of the directory projections and their change stream.
#[derive(Debug)]
pub struct Baseline {
    pub seq: u64,
    pub projects: Vec<Project>,
    pub threads: Vec<ThreadSummary>,
    pub children: Vec<ChildThread>,
    pub drafts: Vec<DraftSummary>,
    pub states: BTreeMap<ThreadId, ThreadState>,
    pub changes: ChangeStream,
}

/// A path held by the test harness for the lifetime of this guard.
#[derive(Debug)]
pub struct ReservationGuard {
    _reservation: Reservation,
}

/// Holds the production collector between finding stale blob candidates and
/// rechecking them.
#[derive(Debug, Default)]
pub struct BlobFindGate {
    found: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl BlobFindGate {
    /// Resolves once the collector has found its stale candidates.
    pub async fn found(&self) {
        self.found.notified().await;
    }

    /// Lets the collector recheck its candidates.
    pub fn resume(&self) {
        self.resume.notify_one();
    }

    pub(crate) async fn pause(&self) {
        self.found.notify_one();
        self.resume.notified().await;
    }
}

/// A running attempt bound to a test turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunAttempt(BoundAttempt);

/// A claimed running turn for the output-fencing simulation.
pub struct TestTurn {
    _lifetime: CancellationToken,
    inner: Turn,
}

impl fmt::Debug for TestTurn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestTurn")
            .field("run", &self.inner.run)
            .finish_non_exhaustive()
    }
}

impl TestTurn {
    /// The cancellation token a turn prompt watches.
    #[must_use]
    pub fn cancel(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    /// The steering token a turn prompt watches.
    #[must_use]
    pub fn steer(&self) -> CancellationToken {
        self.inner.steer.clone()
    }

    /// The bound attempt this turn settles.
    #[must_use]
    pub const fn attempt(&self) -> RunAttempt {
        RunAttempt(self.inner.attempt())
    }
}

/// A checkout created without binding it to a thread.
#[derive(Debug)]
pub struct PlacedCheckout {
    placement: git::Placement,
}

impl PlacedCheckout {
    /// The worktree path this placement created, if any.
    #[must_use]
    pub fn worktree(&self) -> Option<String> {
        self.placement.checkout.worktree.clone()
    }
}

/// A listed worktree of a Git repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedWorktree {
    pub path: String,
    pub branch: Option<String>,
    pub main: bool,
}

/// A single real workspace, opened on an isolated state directory.
#[derive(Clone)]
pub struct Sim {
    config: Arc<Config>,
    ws: Arc<Workspace>,
}

impl fmt::Debug for Sim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sim")
            .field("environment", &self.config.environment)
            .field("cwd", &self.config.cwd)
            .finish_non_exhaustive()
    }
}

impl Sim {
    /// Opens the workspace rooted at `root` with `harnesses`.
    pub async fn open(root: &Path, harnesses: BTreeMap<String, HarnessConfig>) -> Self {
        let cwd = root.join("cwd");
        fs::create_dir_all(&cwd).expect("create simulation cwd");
        let default_harness = harnesses.keys().next().cloned();
        let config = Config {
            tailnet: None,
            environment: "test".to_owned(),
            cwd,
            state: viz_config::StateRoot::new(Some(root.join("state"))).expect("state root"),
            root: viz_config::ConfigRoot::resolve(Some(&root.join("config.toml")))
                .expect("config root"),
            bots: Arc::default(),
            socket: viz_config::SocketPath::new(root.join("viz.sock")).expect("socket path"),
            default_harness,
            harnesses,
            environments: BTreeMap::new(),
        };
        let (ws, _supervisor) = Workspace::open(&config, tokio::sync::mpsc::unbounded_channel().0)
            .await
            .expect("open simulation workspace");
        Self {
            config: Arc::new(config),
            ws,
        }
    }

    /// The workspace's configured working directory.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.config.cwd
    }

    /// The workspace's scratch root.
    #[must_use]
    pub fn scratch(&self) -> &Path {
        &self.ws.scratch
    }

    /// The workspace's SQLite database file.
    #[must_use]
    pub fn database_path(&self) -> &Path {
        self.ws.state.database()
    }

    /// Stops the workspace and opens it again from its database.
    pub async fn restart(self) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let Self { config, ws } = self;
        ws.shutdown().await;
        let last = Arc::downgrade(&ws);
        drop(ws);
        tokio::time::timeout(Duration::from_secs(10), async {
            while last.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the workspace outlived its shutdown");
        let (ws, supervisor) = Workspace::open(&config, tokio::sync::mpsc::unbounded_channel().0)
            .await
            .expect("reopen workspace");
        (Self { config, ws }, supervisor)
    }

    /// Starts the workspace's background supervisor.
    pub fn resume(&self, supervisor: impl Future<Output = ()> + Send + 'static) {
        self.ws.resume(supervisor);
    }

    /// Stops the workspace and closes its database.
    pub async fn shutdown(&self) {
        self.ws.shutdown().await;
    }

    /// Waits for `thread` to go idle under the real supervisor.
    pub async fn settle(&self, thread: ThreadId) {
        let waited = self
            .wait_run(thread, None, WaitUntil::Done, Duration::from_secs(30))
            .await
            .expect("wait for the thread");
        assert_eq!(waited.end, WaitEnd::Done, "thread {thread} did not settle");
    }

    /// Waits for a run or for the thread to go idle.
    pub async fn wait_run(
        &self,
        thread: ThreadId,
        run: Option<RunId>,
        until: WaitUntil,
        timeout: Duration,
    ) -> Result<WaitResult, TestError> {
        Ok(self.ws.wait_run(thread, run, until, timeout).await?)
    }

    /// Opens the workspace's database snapshot for a read.
    pub async fn read<T, F>(&self, read: F) -> Result<T, TestError>
    where
        F: for<'a> AsyncFnOnce(&'a mut SqliteConnection) -> Result<T, TestError> + Send,
    {
        self.ws
            .db
            .read(async move |db| read(db).await.map_err(Error::from))
            .await
            .map_err(TestError::from)
    }

    /// Runs one write transaction through the real writer.
    pub async fn write<T, F, Fut>(&self, write: F) -> Result<T, TestError>
    where
        T: Send + 'static,
        F: FnOnce(TestTx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TestCommit<T>, TestError>> + Send + 'static,
    {
        self.ws
            .db
            .write(move |tx| async move {
                let commit = write(TestTx { inner: tx }).await.map_err(Error::from)?;
                Ok(commit.inner)
            })
            .await
            .map_err(TestError::from)
    }

    /// Subscribes to committed workspace changes.
    #[must_use]
    pub fn subscribe(&self) -> ChangeStream {
        ChangeStream::from_receiver(self.ws.subscribe())
    }

    /// Reads a fresh baseline and change subscription pinned together.
    pub async fn baseline(&self) -> Result<Baseline, TestError> {
        let mut pinned = self.ws.db.pin().await?;
        let broadcast = &self.ws.broadcast;
        let seq = pinned.rev();
        let mut projects = Vec::new();
        let mut threads = Vec::new();
        let mut children = Vec::new();
        let mut drafts = Vec::new();
        let mut states = BTreeMap::new();
        let mut at = pinned.snapshot();
        for change in broadcast.directory(&mut at).await? {
            match change {
                WorkspaceChange::ProjectUpsert { project } => projects.push(*project),
                WorkspaceChange::ThreadUpsert { thread } => threads.push(*thread),
                WorkspaceChange::ChildUpsert { child } => children.push(*child),
                WorkspaceChange::DraftSummaryUpsert { draft } => drafts.push(*draft),
                WorkspaceChange::ProjectRemoved { .. }
                | WorkspaceChange::ThreadRemoved { .. }
                | WorkspaceChange::ChildRemoved { .. }
                | WorkspaceChange::DraftRemoved { .. } => {}
                WorkspaceChange::Resync => {
                    return Err(TestError::internal("a baseline carried a resync"));
                }
            }
        }
        let ids: Vec<ThreadId> = threads.iter().map(|thread| thread.id).collect();
        for thread in ids {
            states.insert(thread, broadcast.state(&mut at, thread).await?);
        }
        let changes = pinned.updates;
        Ok(Baseline {
            seq,
            projects,
            threads,
            children,
            drafts,
            states,
            changes: ChangeStream::from_receiver(changes),
        })
    }

    /// Sends user input as the local operator.
    pub async fn send(&self, input: SendInput) -> Result<viz_protocol::Sent, TestError> {
        let ctx = CallCtx::operator(Principal::Local);
        Ok(self.ws.send(&ctx, input).await?)
    }

    /// Configures `thread`'s harness or options as the local operator.
    pub async fn configure(
        &self,
        thread: ThreadId,
        harness: Option<String>,
        changes: Vec<OptionChange>,
    ) -> Result<(), TestError> {
        Ok(self.ws.configure(thread, harness, changes).await?)
    }

    /// Stops `thread` as the local operator.
    pub async fn stop(&self, request: StopThread) -> Result<Stopped, TestError> {
        Ok(self.ws.stop(request).await?)
    }

    /// Launches a thread as a peer environment.
    pub async fn launch_from_peer(
        &self,
        peer: &str,
        request: viz_protocol::LaunchThread,
    ) -> Result<viz_protocol::Launched, TestError> {
        let ctx = CallCtx::peer(Principal::Peer(Arc::from(peer)));
        Ok(self.ws.launch(ctx, request).await?)
    }

    /// Cancels a keyed delivery as a peer environment.
    pub async fn cancel_delivery_from_peer(
        &self,
        peer: &str,
        request: viz_protocol::CancelDelivery,
    ) -> Result<viz_protocol::DeliveryCancelled, TestError> {
        let ctx = CallCtx::peer(Principal::Peer(Arc::from(peer)));
        Ok(self.ws.cancel_delivery(&ctx, request).await?)
    }

    /// Requests a session open again after a setup failure.
    pub async fn retry_setup(&self, thread: ThreadId) -> Result<(), TestError> {
        Ok(self.ws.retry_setup(thread).await?)
    }

    /// Deletes `thread`, optionally removing its worktree.
    pub async fn delete(
        &self,
        thread: ThreadId,
        removal: WorktreeRemoval,
    ) -> Result<ThreadDeleted, TestError> {
        let remove_worktree = matches!(removal, WorktreeRemoval::Remove);
        Ok(self.ws.delete(thread, remove_worktree).await?)
    }

    /// Reads one page of `thread`'s transcript.
    pub async fn entries(
        &self,
        thread: ThreadId,
        anchor: EntryAnchor,
        limit: usize,
    ) -> Result<EntryPage, TestError> {
        Ok(self.ws.entries(thread, anchor, limit).await?)
    }

    /// Reads one server file into the workspace blob store.
    pub async fn put_blob(
        &self,
        name: String,
        mime: String,
        bytes: Vec<u8>,
    ) -> Result<BlobInfo, TestError> {
        Ok(self.ws.put_blob(name, mime, bytes).await?)
    }

    /// Reads a stored blob's bytes.
    pub async fn read_blob_content(
        &self,
        blob: &BlobDigest,
        limit: usize,
    ) -> Result<Vec<u8>, TestError> {
        let (bytes, _, _) = self.ws.read_blob_content(blob, limit).await?;
        Ok(bytes)
    }

    /// Registers `path` as a project named `name`.
    pub async fn create_project(
        &self,
        path: &str,
        name: Option<String>,
    ) -> Result<Project, TestError> {
        Ok(self.ws.create_project(path, name).await?)
    }

    /// Lists the workspace's projects.
    pub async fn list_projects(&self) -> Result<ProjectList, TestError> {
        Ok(self.ws.list_projects().await?)
    }

    /// Reads a thread's draft.
    pub async fn read_draft(&self, draft: DraftId) -> Result<Option<DraftBody>, TestError> {
        Ok(self.ws.read_draft(draft).await?)
    }

    /// Spawns a branch watcher on the workspace's job tracker.
    pub fn spawn_branch_watch(&self) {
        self.ws.jobs.spawn(Arc::clone(&self.ws).watch_branches());
    }

    /// Takes a reservation on `path`, failing if it is held.
    pub async fn try_reserve(&self, path: &Path) -> Result<ReservationGuard, TestError> {
        self.ws
            .reservations
            .try_acquire(path.to_owned())
            .await
            .map(|reservation| ReservationGuard {
                _reservation: reservation,
            })
            .map_err(TestError::from)
    }

    /// Takes a reservation on `path`, waiting behind earlier holders.
    pub async fn reserve(&self, path: &Path) -> Result<ReservationGuard, TestError> {
        self.ws
            .reservations
            .acquire(path.to_owned())
            .await
            .map(|reservation| ReservationGuard {
                _reservation: reservation,
            })
            .map_err(TestError::from)
    }

    /// Gates the next reservation grant of `path`.
    #[must_use]
    pub fn gate(&self, path: &Path) -> Gate {
        self.ws.reservations.gate(path.to_owned())
    }

    /// The canonical path of `digest` in the blob store.
    #[must_use]
    pub fn blob_path(&self, digest: &BlobDigest) -> PathBuf {
        super::blobs::blob_path(self.ws.blobs.root(), digest)
    }

    /// Runs one pass of the production collector on its own task.
    #[must_use]
    pub fn collect(&self) -> tokio::task::JoinHandle<Result<(), TestError>> {
        self.collect_with(None)
    }

    /// Runs one pass of the production collector, pausing it after it finds
    /// stale blob candidates and before it rechecks them.
    #[must_use]
    pub fn collect_with_blob_find_gate(
        &self,
        gate: Arc<BlobFindGate>,
    ) -> tokio::task::JoinHandle<Result<(), TestError>> {
        self.collect_with(Some(gate))
    }

    fn collect_with(
        &self,
        gate: Option<Arc<BlobFindGate>>,
    ) -> tokio::task::JoinHandle<Result<(), TestError>> {
        let workspace = Arc::clone(&self.ws);
        tokio::spawn(async move {
            reconcile::Collection {
                dir: &workspace.dir,
                scratch: &workspace.scratch,
                blobs: &workspace.blobs,
                db: &workspace.db,
                reservations: &workspace.reservations,
                blob_find_gate: gate,
            }
            .run()
            .await
            .map_err(TestError::from)
        })
    }

    /// Runs one periodic reconciliation pass, with its database-identity
    /// guard.
    pub async fn reconcile(&self) {
        self.ws.reconcile_periodic().await;
    }

    /// Threads with queued or running work, in queue order.
    pub async fn threads_with_work(&self) -> Result<Vec<ThreadId>, TestError> {
        self.ws
            .db
            .read(async |db| threads::with_work(db).await)
            .await
            .map_err(TestError::from)
    }

    /// The queued configuration runs of `thread`.
    pub async fn pending_configurations(
        &self,
        thread: ThreadId,
    ) -> Result<Vec<PendingConfiguration>, TestError> {
        self.ws
            .db
            .read(async move |db| runs::Configuration::pending(db, thread).await)
            .await
            .map_err(TestError::from)
    }

    /// Claims the next queued prompt on `thread` without a harness.
    pub async fn claim_queued_prompt(
        &self,
        thread: ThreadId,
    ) -> Result<(RunId, Prompt), TestError> {
        let Some(Head::Prompt(head)) = self
            .ws
            .db
            .read(async move |db| runs::next_queued(db, thread).await)
            .await?
        else {
            return Err(TestError::invalid("no prompt run at the head of the queue"));
        };
        let head = head.stage(&self.ws.blobs).await?;
        let prompt = head.prompt().clone();
        let run = self
            .ws
            .db
            .write(move |mut tx| async move {
                let segment = OpenSegment::current(&mut tx, thread).await?;
                let claimed = head
                    .claim(
                        &mut tx,
                        thread,
                        segment,
                        ClaimInput {
                            briefing: None,
                            draft: ClaimDraft {
                                instructions: None,
                                message: viz_acp::FrozenPrompt::default(),
                                preamble: Preamble::Full,
                            },
                        },
                    )
                    .await?;
                let Some(started) = claimed else {
                    return Err(Error::invalid("the queued prompt left the queue head"));
                };
                tx.commit(started.attempt.run)
            })
            .await?;
        Ok((run, prompt))
    }

    /// Records a question admission decision as the harness would.
    pub async fn admit_request(
        &self,
        thread: ThreadId,
        run: RunId,
        body: RequestBody,
    ) -> Result<Option<HarnessRequestId>, TestError> {
        Ok(self.ws.admit_request(thread, run, body).await?)
    }

    /// Runs the production fallback settlement for a running attempt.
    pub async fn abandon(
        &self,
        thread: ThreadId,
        run: RunId,
        message: &str,
    ) -> Result<(), TestError> {
        let attempt = self
            .ws
            .db
            .read(async move |db| BoundAttempt::running(db, run).await)
            .await?
            .ok_or_else(|| TestError::not_found(format!("no running attempt for run {run}")))?;
        self.ws
            .abandon(
                thread,
                attempt,
                &Error::Unavailable(message.to_owned()),
                None,
            )
            .await;
        Ok(())
    }

    /// Places a checkout for `thread` without binding it.
    #[expect(
        clippy::too_many_arguments,
        reason = "the facade mirrors the server placement seam"
    )]
    pub async fn place_unbound(
        &self,
        thread: ThreadId,
        title: &str,
        project: &str,
        repo: &Path,
        target: &viz_protocol::WorktreeTarget,
    ) -> Result<PlacedCheckout, TestError> {
        let placement = self
            .ws
            .place(git::PlacementOwner { thread, title }, project, repo, target)
            .await?;
        Ok(PlacedCheckout { placement })
    }

    /// Lists a repository's worktrees.
    pub async fn worktrees_in(repo: &Path) -> Result<Vec<ListedWorktree>, TestError> {
        let listed = git::list(repo).await?;
        Ok(listed
            .into_iter()
            .map(|entry| ListedWorktree {
                path: entry.path,
                branch: entry.branch,
                main: entry.main,
            })
            .collect())
    }

    /// Opens a fresh ACP session for harness `harness` in the workspace cwd.
    pub async fn open_session(&self, harness: &str) -> Result<viz_acp::Session, TestError> {
        let (_, config) = self.ws.harness(Some(harness))?;
        let session = viz_acp::Session::open(viz_acp::SessionLaunch {
            harnesses: &self.ws.harness_processes,
            config,
            setup: viz_acp::SessionSetup::new(&self.config.cwd),
            operation: viz_acp::OpenSession::New,
            fallback_instructions: viz_acp::FallbackInstructions::Owed,
            events: viz_acp::ClientEvents {
                requests: None,
                notices: None,
                terminals: viz_acp::TerminalAccess::Local,
                tools: None,
            },
        })
        .await?;
        Ok(session)
    }

    /// Binds a turn to `run`'s running attempt.
    pub async fn bind_running_turn(&self, run: RunId) -> Result<TestTurn, TestError> {
        let attempt = self
            .ws
            .db
            .read(async move |db| BoundAttempt::running(db, run).await)
            .await?
            .ok_or_else(|| TestError::not_found(format!("no running attempt for run {run}")))?;
        let lifetime = CancellationToken::new();
        let mut turn = Turn::new(run, &lifetime);
        turn.bind(attempt);
        Ok(TestTurn {
            _lifetime: lifetime,
            inner: turn,
        })
    }

    /// Commits one output batch through the real publish path.
    #[expect(
        clippy::too_many_arguments,
        reason = "the facade mirrors the server publish seam"
    )]
    pub async fn publish_batch(
        &self,
        thread: ThreadId,
        attempt: RunAttempt,
        session: &str,
        control: &viz_acp::SessionControl,
        batch: viz_acp::OutputBatch,
        live: Option<LiveTurn>,
    ) -> Result<(), TestError> {
        assert_eq!(
            attempt.0.thread, thread,
            "a publish binds the attempt's own thread"
        );
        let binding = super::runtime::RunBinding {
            attempt: attempt.0,
            session,
        };
        let presence = super::sessions::PresenceUpdate::of_control(control);
        self.ws
            .publish(binding, vec![batch], live, presence)
            .await?;
        Ok(())
    }

    /// Settles `turn` with its harness output through the real finish path.
    pub async fn finish_turn(
        &self,
        thread: ThreadId,
        turn: &TestTurn,
        control: Option<&viz_acp::SessionControl>,
        finished: viz_acp::Finished,
    ) -> Result<(), TestError> {
        let presence = control.map_or(
            super::sessions::PresenceUpdate::Disconnected,
            super::sessions::PresenceUpdate::of_control,
        );
        self.ws
            .finish(thread, &turn.inner, Ok(finished), presence)
            .await
            .map_err(|failure| TestError::from(failure.error))?;
        Ok(())
    }
}

/// The prompt a silent-interruption recovery continuation sends.
pub const RESUME_PROMPT: &str = runs::RESUME_PROMPT;

/// The Hermes grace verdict for one schedule query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleDue {
    /// The latest missed occurrence fires.
    Fire(jiff::Timestamp),
    /// The latest missed occurrence is stale; the schedule anchors instead.
    Stale,
    /// Nothing came due since the last firing or anchor.
    Nothing,
}

impl ScheduleDue {
    /// Evaluates `cron` in `tz`, counting from `since`, at `now`.
    pub fn evaluate(
        cron: &str,
        tz: Option<&str>,
        since: jiff::Timestamp,
        now: jiff::Timestamp,
    ) -> Result<Self, TestError> {
        super::bots::schedules::schedule_due(cron, tz, since, now).map_err(TestError::from)
    }
}

/// A write transaction for harness-seeded mutations.
pub struct TestTx {
    inner: Tx,
}

impl fmt::Debug for TestTx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestTx")
    }
}

/// A finished write transaction awaiting commit through the real writer.
pub struct TestCommit<T> {
    inner: TxCommit<T>,
}

impl<T> fmt::Debug for TestCommit<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestCommit")
    }
}

impl TestTx {
    /// Commits this write with `value`.
    pub fn commit<T>(self, value: T) -> Result<TestCommit<T>, TestError> {
        Ok(TestCommit {
            inner: self.inner.commit(value)?,
        })
    }

    /// Inserts a project row, marking its projection.
    pub async fn insert_project(&mut self, path: &str, name: &str) -> Result<(), TestError> {
        StoredProject::insert(&mut self.inner, path, name).await?;
        Ok(())
    }

    /// Deletes a project row, marking its projection and threads.
    pub async fn delete_project(&mut self, path: &str) -> Result<(), TestError> {
        StoredProject::delete(&mut self.inner, path).await?;
        Ok(())
    }

    /// Creates a thread row in `project`, marking its projection.
    pub async fn create_thread(
        &mut self,
        thread: ThreadId,
        harness: &str,
        cwd: &str,
        project: Option<&str>,
    ) -> Result<(), TestError> {
        let checkout = threads::Checkout {
            cwd: cwd.to_owned(),
            worktree: None,
        };
        threads::create_thread_record(
            &mut self.inner,
            &threads::NewThread {
                id: thread,
                harness: Some(harness),
                checkout: &checkout,
                project,
                parent: None,
                parent_environment: None,
                title: Some("sim"),
                additional_directories: &[],
                session: threads::SavedSession::default(),
                bot: None,
            },
        )
        .await?;
        Ok(())
    }

    /// Points `thread` at `worktree` (or at none).
    pub async fn set_worktree(
        &mut self,
        thread: ThreadId,
        worktree: Option<&str>,
    ) -> Result<(), TestError> {
        threads::set_worktree(&mut self.inner, thread, worktree).await?;
        Ok(())
    }

    /// Adds a select option with one choice to `thread`'s observed session.
    pub async fn add_option(&mut self, thread: ThreadId) -> Result<(), TestError> {
        let mut observed = ObservedSession::load(&mut self.inner, thread).await?;
        let id = format!("o{}", observed.options.len());
        observed.options.push(ConfigOption {
            id,
            name: "Option".to_owned(),
            description: None,
            category: None,
            control: OptionControl::Select {
                value: "a".to_owned(),
                choices: vec![OptionChoice {
                    value: "a".to_owned(),
                    name: "A".to_owned(),
                    description: None,
                    group: None,
                    thinking: None,
                }],
            },
        });
        observed.save(&mut self.inner, thread).await?;
        Ok(())
    }

    /// Clears `thread`'s observed options.
    pub async fn clear_options(&mut self, thread: ThreadId) -> Result<(), TestError> {
        let mut observed = ObservedSession::load(&mut self.inner, thread).await?;
        observed.options.clear();
        observed.save(&mut self.inner, thread).await?;
        Ok(())
    }

    /// Adds a slash command to `thread`'s observed session.
    pub async fn add_command(&mut self, thread: ThreadId) -> Result<(), TestError> {
        let mut observed = ObservedSession::load(&mut self.inner, thread).await?;
        let name = format!("c{}", observed.commands.len());
        observed.commands.push(SlashCommand {
            name,
            description: "Command".to_owned(),
            hint: None,
        });
        observed.save(&mut self.inner, thread).await?;
        Ok(())
    }

    /// Queues a prompt run through the real queue.
    pub async fn enqueue_prompt(
        &mut self,
        thread: ThreadId,
        prompt: Prompt,
    ) -> Result<RunId, TestError> {
        Ok(runs::enqueue(&mut self.inner, thread, runs::NewRun::new(&prompt)).await?)
    }

    /// Queues a configuration run through the real queue.
    pub async fn enqueue_configuration(
        &mut self,
        thread: ThreadId,
        harness: Option<String>,
        changes: Vec<OptionChange>,
    ) -> Result<(), TestError> {
        runs::Configuration { harness, changes }
            .enqueue(&mut self.inner, thread, RunId::new())
            .await?;
        Ok(())
    }

    /// Queues an unprompted run.
    pub async fn queue_unprompted(
        &mut self,
        thread: ThreadId,
        prompt: &Prompt,
    ) -> Result<(), TestError> {
        runs::enqueue_unprompted(&mut self.inner, thread, prompt).await?;
        Ok(())
    }

    /// Cancels `thread`'s queued runs.
    pub async fn cancel_queued(&mut self, thread: ThreadId) -> Result<(), TestError> {
        drop(runs::cancel_queued(&mut self.inner, thread, None).await?);
        Ok(())
    }

    /// Opens a question on `thread`'s latest run.
    pub async fn ask(&mut self, thread: ThreadId, body: RequestBody) -> Result<(), TestError> {
        let Some(run) = runs::latest_run(&mut self.inner, thread).await? else {
            return Ok(());
        };
        drop(requests::insert_request(&mut self.inner, thread, run.id, body).await?);
        Ok(())
    }

    /// Answers `thread`'s pending questions.
    pub async fn answer(
        &mut self,
        thread: ThreadId,
        by: AnsweredBy,
        answer: RequestAnswer,
    ) -> Result<(), TestError> {
        requests::answer_pending(&mut self.inner, thread, by, answer).await?;
        Ok(())
    }

    /// Writes `draft`.
    pub async fn set_draft(&mut self, draft: Draft) -> Result<(), TestError> {
        let _ = drafts::write(&mut self.inner, &draft).await?;
        Ok(())
    }

    /// Deletes `thread`'s draft.
    pub async fn delete_draft(&mut self, thread: ThreadId) -> Result<(), TestError> {
        drafts::delete(&mut self.inner, DraftId::for_thread(thread)).await?;
        Ok(())
    }

    /// Records a running delegation from `parent` to `child`.
    pub async fn delegate(&mut self, parent: ThreadId, child: ThreadId) -> Result<(), TestError> {
        let _ = delegations::record_running(&mut self.inner, parent, child).await?;
        Ok(())
    }

    /// Finishes `parent`'s running delegations.
    pub async fn finish_delegations(&mut self, parent: ThreadId) -> Result<(), TestError> {
        delegations::finish_running(&mut self.inner, parent).await?;
        Ok(())
    }

    /// Appends a plain answer text entry to `thread`.
    pub async fn append_text_entry(
        &mut self,
        thread: ThreadId,
        text: &str,
    ) -> Result<(), TestError> {
        transcript::append_answer_text(&mut self.inner, thread, text).await?;
        Ok(())
    }

    /// Deletes `thread` with its cascades, marking every projection.
    pub async fn delete_thread(&mut self, thread: ThreadId) -> Result<(), TestError> {
        self.inner.delete_thread(thread).await?;
        Ok(())
    }
}
