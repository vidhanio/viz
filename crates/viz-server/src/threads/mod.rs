//! Per-thread execution actors.
//!
//! Every mutation enters the thread actor, which owns its session, active
//! turn, pending steer, questions, waiters, and broadcast.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::{Attachment, HarnessConfig, ProcessTracker, PromptInput};
use viz_protocol::{
    AttachmentInput, ChildSummary, EntryPage, Event, HarnessOption, Patch, Prompt, QuestionAnswer,
    RequestId, SendOutcome, SlashCommand, StreamOverlay, ThreadDetail, ThreadId, ThreadRef,
    ThreadSettings, ThreadStatus, Timer, TurnId, TurnOrigin, TurnOutcome, TurnSummary, WaitOutcome,
};

mod actor;
mod events;
mod execution;
mod idle;
mod launch;
mod registry;
mod resolve;
mod settle;
mod steer;
mod stream;
mod waiters;

pub use self::{
    events::{Revisioned, ThreadBus, ThreadLifecycleEvent},
    launch::{Launch, LaunchTarget, Launched},
};
use self::{
    execution::Execution,
    registry::{Command, Registry, RegistryMessage, registry_command},
    waiters::Waiters,
};
use crate::{
    bots::BotHomes,
    catalog::{HarnessCatalog, SettingsError},
    store::{NewTurn, Store, StoreError, StoredThread, ThreadPatch},
    worktrees::ManagedWorktrees,
};

const COMMAND_CAPACITY: usize = 64;
pub const EVENT_CAPACITY: usize = 512;
pub const WORKSPACE_CAPACITY: usize = 256;
const STREAM_INTERVAL: Duration = Duration::from_millis(50);
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);
/// Maximum nonzero page size accepted by thread observer baselines.
pub const MAX_PAGE_SIZE: u32 = 200;
/// What every new harness session is told about viz; `{thread}` is replaced
/// by the session's thread ID.
const SYSTEM_PROMPT: &str = "You are running inside viz, which runs coding agents as threads. \
Your thread ID is {thread} (also in $VIZ_THREAD). Use the `viz` CLI from your shell to work \
with viz: `viz --help` lists commands, `viz agent --help` spawns and manages subagents \
(child threads you can wait on and answer), `viz remind --help` schedules bot reminders, \
and `viz search <query>` searches every thread's transcript.";

/// Configured harnesses and the default harness selection.
#[derive(Debug, Clone, Default)]
pub struct Harnesses {
    pub configs: BTreeMap<String, HarnessConfig>,
    pub default: Option<String>,
}

impl Harnesses {
    #[must_use]
    pub fn config(&self, id: &str) -> Option<&HarnessConfig> {
        self.configs.get(id)
    }
}

#[derive(Debug, Clone)]
pub struct ThreadsConfig {
    pub harnesses: Harnesses,
    pub idle_timeout: Duration,
    pub cancel_grace: Duration,
    pub worktrees: ManagedWorktrees,
    /// The daemon's config file when one was chosen explicitly, passed to
    /// harnesses as `$VIZ_CONFIG` so their `viz` commands reach this daemon.
    pub config_path: Option<PathBuf>,
    /// Bot home briefings injected into fresh bot-home sessions.
    pub bot_homes: Option<BotHomes>,
    /// Validated harness catalog used for admission and live observations.
    pub catalog: HarnessCatalog,
}

/// Terminal turn outcome of a child subagent, recorded in its parent's
/// transcript as a `TaskResult` entry and used to wake a bot home thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildFinished {
    pub child: ThreadRef,
    pub title: String,
    pub outcome: TurnOutcome,
    pub answer: Option<String>,
    pub error: Option<String>,
}

impl ChildFinished {
    pub(super) fn summary(&self) -> String {
        let non_empty = |text: &Option<String>| text.clone().filter(|text| !text.trim().is_empty());
        match self.outcome {
            TurnOutcome::Completed => {
                non_empty(&self.answer).unwrap_or_else(|| "completed".to_owned())
            }
            TurnOutcome::Failed => non_empty(&self.error).unwrap_or_else(|| "failed".to_owned()),
            TurnOutcome::Cancelled => "cancelled".to_owned(),
            TurnOutcome::Interrupted => "interrupted".to_owned(),
        }
    }

    pub(super) fn wakeup_prompt(&self) -> String {
        let status = match self.outcome {
            TurnOutcome::Completed => "completed",
            TurnOutcome::Failed => "failed",
            TurnOutcome::Cancelled => "cancelled",
            TurnOutcome::Interrupted => "interrupted",
        };
        format!(
            "Subagent {:?} finished ({status}):\n{}",
            self.title,
            self.summary()
        )
    }
}

/// Result of keyed-spawn admission.
#[derive(Debug)]
pub enum SpawnAdmission {
    Existing(crate::store::ChildLink),
    Reserved(SpawnReservation),
}

#[expect(
    clippy::disallowed_types,
    reason = "synchronous in-memory spawn key reservation; never held across await"
)]
type PendingSpawnSet = std::sync::Mutex<HashSet<(ThreadId, String)>>;

/// Process-wide reservation of in-flight keyed child spawns.
#[derive(Debug, Clone, Default)]
pub struct PendingSpawns {
    keys: Arc<PendingSpawnSet>,
}

impl PendingSpawns {
    pub fn reserve(&self, parent_id: ThreadId, key: String) -> ThreadResult<SpawnReservation> {
        let entry = (parent_id, key);
        let inserted = {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            keys.insert(entry.clone())
        };
        if !inserted {
            return Err(ThreadsError::Conflict(format!(
                "spawn key {:?} is already in progress",
                entry.1
            )));
        }
        Ok(SpawnReservation {
            keys: self.clone(),
            entry,
        })
    }
}

/// RAII reservation released when the keyed spawn finishes or its caller drops.
#[derive(Debug)]
pub struct SpawnReservation {
    keys: PendingSpawns,
    entry: (ThreadId, String),
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        let mut keys = self
            .keys
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _removed = keys.remove(&self.entry);
    }
}

/// A subscription baseline taken in one actor step, and the receiver for
/// every event after `revision`.
#[derive(Debug)]
pub struct Subscription {
    pub detail: ThreadDetail,
    pub page: EntryPage,
    pub overlay: Option<StreamOverlay>,
    pub revision: u64,
    pub events: broadcast::Receiver<Revisioned>,
}

#[derive(Debug, thiserror::Error)]
pub enum ThreadsError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Acp(#[from] viz_acp::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("no pending question {0}")]
    NoQuestion(RequestId),
    #[error("invalid answer: {0}")]
    InvalidAnswer(String),
    #[error("{0}")]
    Conflict(String),
    #[error("thread execution failed: {0}")]
    Execution(String),
    #[error("thread executor stopped")]
    Closed,
}

pub type ThreadResult<T> = Result<T, ThreadsError>;

pub type StoreResult<T> = Result<T, StoreError>;
pub type Reply<T> = oneshot::Sender<ThreadResult<T>>;

#[expect(
    clippy::disallowed_types,
    reason = "synchronous in-memory TurnId reservation; never held across await"
)]
type PendingTurnSet = std::sync::Mutex<BTreeSet<TurnId>>;

/// Process-wide reservation of in-flight turn identifiers across threads.
#[derive(Debug, Clone, Default)]
pub struct PendingTurnIds {
    ids: Arc<PendingTurnSet>,
}

impl PendingTurnIds {
    pub fn reserve(&self, turn_id: &TurnId) -> ThreadResult<TurnIdReservation> {
        let inserted = {
            let mut ids = self
                .ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ids.insert(turn_id.clone())
        };
        if !inserted {
            return Err(ThreadsError::Conflict(format!(
                "turn {turn_id} is already in flight"
            )));
        }
        Ok(TurnIdReservation {
            ids: self.clone(),
            turn_id: turn_id.clone(),
        })
    }
}

/// RAII reservation released after SQLite commit or discard.
#[derive(Debug)]
pub struct TurnIdReservation {
    ids: PendingTurnIds,
    turn_id: TurnId,
}

impl Drop for TurnIdReservation {
    fn drop(&mut self) {
        let mut ids = self
            .ids
            .ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _removed = ids.remove(&self.turn_id);
    }
}

/// Recent discarded pending-steer turn ids remembered for `wait_turn`.
const DISCARDED_TURN_CAP: usize = 64;

/// Per-thread actor state owned by the actor task.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent child, archived, and summary-dirty flags"
)]
struct Actor {
    thread_id: ThreadId,
    store: Store,
    settings: Arc<ThreadsConfig>,
    child: bool,
    archived: bool,
    workspace: broadcast::Sender<Event>,
    commands: mpsc::Receiver<Command>,
    processes: ProcessTracker,
    events: broadcast::Sender<Revisioned>,
    revision: u64,
    summary_changed: bool,
    execution: Execution,
    waiters: Waiters,
    pending_turn_ids: PendingTurnIds,
    pending_child: Option<Vec<String>>,
    discarded_turns: VecDeque<TurnId>,
    idle_deadline: Option<Instant>,
    last_turn: Option<TurnOutcome>,
    status: ThreadStatus,
    status_tx: watch::Sender<ThreadStatus>,
    session_id: Option<String>,
    options: Vec<HarnessOption>,
    slash_commands: Vec<SlashCommand>,
    cancel: CancellationToken,
    bus: ThreadBus,
    exit_reason: Option<String>,
}

struct UpdateAdmission {
    harness: Option<String>,
    settings: ThreadSettings,
}

#[derive(Debug, Clone)]
pub struct Threads {
    store: Store,
    registry: mpsc::Sender<RegistryMessage>,
    workspace: broadcast::Sender<Event>,
    settings: Arc<ThreadsConfig>,
    processes: ProcessTracker,
    pub(super) pending_turn_ids: PendingTurnIds,
    pending_spawns: PendingSpawns,
}

impl Threads {
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the constructor wires storage, configuration, bus, cancellation, tasks, workspace, and processes"
    )]
    pub fn new(
        store: Store,
        config: ThreadsConfig,
        bus: ThreadBus,
        cancel: CancellationToken,
        tasks: TaskTracker,
        workspace: broadcast::Sender<Event>,
        processes: ProcessTracker,
    ) -> Self {
        let (registry, requests) = mpsc::channel(COMMAND_CAPACITY);
        let settings = Arc::new(config);
        let pending_turn_ids = PendingTurnIds::default();
        let threads = Self {
            store,
            registry,
            workspace,
            settings,
            processes: processes.clone(),
            pending_turn_ids: pending_turn_ids.clone(),
            pending_spawns: PendingSpawns::default(),
        };
        let manager = Registry {
            store: threads.store.clone(),
            settings: Arc::clone(&threads.settings),
            bus,
            pending_turn_ids,
            workspace: threads.workspace.clone(),
            actors: std::collections::HashMap::new(),
            processes,
            cancel,
            tasks,
        };
        manager.spawn(requests);
        threads
    }

    /// Awaits tracked ACP process-group teardown tasks, bounded by a safety
    /// timeout, after the actor tasks have stopped.
    pub async fn shutdown(&self) {
        self.processes.shutdown(TEARDOWN_TIMEOUT).await;
    }

    /// Validates attachments and sends one prompt to a local thread; they are
    /// stored together with the turn only if it starts (or when its pending
    /// steer starts).
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the thread is missing or the send fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "a prompt carries its thread, text, attachments, origin, and identity"
    )]
    pub async fn send_prompt(
        &self,
        thread_id: ThreadId,
        text: String,
        attachments: Vec<AttachmentInput>,
        origin: TurnOrigin,
        turn_id: Option<TurnId>,
    ) -> ThreadResult<SendOutcome> {
        self.store
            .get_thread(thread_id.clone())
            .await?
            .ok_or_else(|| StoreError::NoThread(thread_id.clone()))?;
        let turn = NewTurn {
            text,
            attachments: Store::validate_attachments(&attachments)?,
            origin,
            reply_to: None,
            turn_id,
        };
        self.send(thread_id, turn).await
    }

    /// Builds a child summary from local actor state and the durable
    /// transcript.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the thread is missing or not a subagent.
    pub async fn child_summary(
        &self,
        thread_id: ThreadId,
        environment: &str,
    ) -> ThreadResult<ChildSummary> {
        let detail = self.detail(thread_id.clone()).await?;
        let parent = detail
            .summary
            .parent
            .ok_or_else(|| StoreError::Invalid(format!("thread {thread_id} is not a subagent")))?;
        let (last_answer, error) = match self.store.last_outcome(thread_id.clone()).await? {
            WaitOutcome::Completed { answer, error, .. } => (answer, error),
            WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout | WaitOutcome::Discarded => {
                (None, None)
            }
        };
        let title = if detail.summary.title.trim().is_empty() {
            "Subagent".to_owned()
        } else {
            detail.summary.title
        };
        Ok(ChildSummary {
            parent,
            child: ThreadRef {
                env: environment.to_owned(),
                thread_id,
            },
            title,
            status: detail.summary.status,
            pending_question: detail.pending_question,
            last_answer,
            error,
        })
    }

    pub async fn send(&self, thread_id: ThreadId, turn: NewTurn) -> ThreadResult<SendOutcome> {
        self.command(thread_id, |reply| Command::Send { turn, reply })
            .await
    }

    /// Reserves a keyed-spawn slot in the parent actor after checking the
    /// durable link. The returned token owns the reservation lifetime.
    ///
    /// # Errors
    /// Returns [`ThreadsError::Conflict`] while the same key is in flight.
    pub async fn reserve_spawn(
        &self,
        parent_id: ThreadId,
        key: String,
    ) -> ThreadResult<SpawnAdmission> {
        if let Some(link) = self
            .store
            .find_child_by_key(parent_id.clone(), &key)
            .await?
        {
            return Ok(SpawnAdmission::Existing(link));
        }
        let reservation = self.pending_spawns.reserve(parent_id, key)?;
        Ok(SpawnAdmission::Reserved(reservation))
    }

    /// Records a finished child subagent in a parent thread and wakes it.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the parent actor rejects the update.
    pub async fn record_task_result(
        &self,
        parent_id: ThreadId,
        result: ChildFinished,
    ) -> ThreadResult<bool> {
        registry_command(&self.registry, parent_id, |reply| Command::ChildFinished {
            result,
            reply,
        })
        .await
    }

    pub async fn stop(&self, thread_id: ThreadId) -> ThreadResult<()> {
        self.command(thread_id, Command::Stop).await
    }

    pub async fn answer_question(
        &self,
        thread_id: ThreadId,
        request_id: RequestId,
        answer: QuestionAnswer,
    ) -> ThreadResult<()> {
        self.command(thread_id, |reply| Command::Answer {
            request_id,
            answer,
            reply,
        })
        .await
    }

    pub async fn fire_timer(
        &self,
        thread_id: ThreadId,
        timer: Timer,
        next_due_at: Option<i64>,
    ) -> ThreadResult<Option<TurnSummary>> {
        self.command(thread_id, |reply| Command::FireTimer {
            timer,
            next_due_at,
            reply,
        })
        .await
    }

    pub async fn wait(&self, id: ThreadId, timeout: Option<Duration>) -> ThreadResult<WaitOutcome> {
        waiters::wait_timeout(self.command(id, Command::Wait), timeout).await
    }

    /// Waits for one turn to reach a terminal state; questions do not end the
    /// wait.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the thread or turn is missing or the
    /// actor is unavailable.
    pub async fn wait_turn(
        &self,
        id: ThreadId,
        turn_id: TurnId,
        timeout: Option<Duration>,
    ) -> ThreadResult<WaitOutcome> {
        waiters::wait_timeout(
            self.command(id, |reply| Command::WaitTurn { turn_id, reply }),
            timeout,
        )
        .await
    }

    pub async fn subscribe(&self, thread_id: ThreadId) -> ThreadResult<Subscription> {
        self.command(thread_id, Command::Observe).await
    }

    pub async fn detail(&self, thread_id: ThreadId) -> ThreadResult<ThreadDetail> {
        self.command(thread_id, Command::Detail).await
    }

    pub async fn statuses(&self) -> ThreadResult<BTreeMap<ThreadId, ThreadStatus>> {
        let (reply, response) = oneshot::channel();
        self.registry
            .send(RegistryMessage::Statuses { reply })
            .await
            .map_err(|_closed| ThreadsError::Closed)?;
        response.await.map_err(|_closed| ThreadsError::Closed)
    }

    pub async fn update(&self, id: ThreadId, patch: ThreadPatch) -> ThreadResult<StoredThread> {
        let detail = self.detail(id.clone()).await?;
        let admission = if !matches!(patch.harness, Patch::Unchanged) || patch.settings.is_some() {
            let harness = patch.harness.clone().apply(detail.summary.harness);
            let settings = patch.settings.clone().unwrap_or(detail.summary.settings);
            self.settings
                .catalog
                .resolve(harness.as_deref(), &settings)
                .await?;
            Some(UpdateAdmission { harness, settings })
        } else {
            None
        };
        self.command(id, |reply| Command::Update {
            patch,
            admission,
            reply,
        })
        .await
    }

    pub async fn move_thread(
        &self,
        thread_id: ThreadId,
        cwd: String,
        repo: String,
    ) -> ThreadResult<StoredThread> {
        self.command(thread_id, |reply| Command::Move { cwd, repo, reply })
            .await
    }

    pub async fn delete_thread(&self, thread_id: ThreadId) -> ThreadResult<bool> {
        let removed = self.command(thread_id.clone(), Command::Delete).await;
        if removed.is_ok() {
            self.registry
                .send(RegistryMessage::Remove(thread_id))
                .await
                .map_err(|_closed| ThreadsError::Closed)?;
        }
        removed
    }

    pub async fn drain(&self, thread_id: ThreadId) -> ThreadResult<()> {
        self.command(thread_id, |reply| Command::Drain { reply })
            .await
    }

    #[must_use]
    pub fn workspace_events(&self) -> broadcast::Receiver<Event> {
        self.workspace.subscribe()
    }

    /// Pushes one workspace event to every connection.
    pub fn publish(&self, event: Event) {
        if self.workspace.send(event).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }

    pub fn workspace_sender(&self) -> broadcast::Sender<Event> {
        self.workspace.clone()
    }

    async fn command<R>(
        &self,
        thread_id: ThreadId,
        make: impl FnOnce(Reply<R>) -> Command,
    ) -> ThreadResult<R> {
        registry_command(&self.registry, thread_id, make).await
    }
}

pub async fn prepare_input(
    store: Store,
    thread_id: ThreadId,
    prompt: Prompt,
    settings: ThreadSettings,
) -> Result<PromptInput, String> {
    let contents = store
        .attachments(thread_id, &prompt.attachments)
        .await
        .map_err(|error| error.to_string())?;
    let attachments = contents
        .into_iter()
        .map(|contents| Attachment {
            name: contents.name,
            mime: contents.mime,
            data: contents.data,
        })
        .collect();
    Ok(PromptInput {
        text: prompt.text,
        attachments,
        settings,
    })
}

pub async fn seed(
    store: &Store,
    bot_homes: Option<&BotHomes>,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> Result<Option<String>, String> {
    let mut parts = Vec::new();
    if let Some(homes) = bot_homes
        && let Some(briefing) = homes.seed(thread_id).await?
    {
        parts.push(briefing);
    }
    if let Some(history) = store
        .transcript_seed(thread_id.clone(), Some(turn_id))
        .await
        .map_err(|error| error.to_string())?
    {
        parts.push(history);
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}
