//! Per-thread execution actors.
//!
//! Every mutation enters the thread actor, which owns its session, turn,
//! questions, waiters, and broadcast. Steering is rejected: ACP v1 cannot
//! inject input into a running turn.

#![expect(
    clippy::missing_errors_doc,
    reason = "ThreadsError documents every failure mode"
)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    ops::ControlFlow,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::{
    Attachment, Error as AcpError, Events, HarnessConfig, HarnessEvent, InvalidAnswer,
    PendingQuestion, PromptInput, Session, SessionSetup, TurnEnd,
};
use viz_git::Repository;
use viz_protocol::{
    ChildSummary, DeltaKind, Entry, EntryCursor, EntryData, EntryId, Event, HarnessOption,
    NoticeLevel, OptionValue, PermissionKind, PermissionPolicy, Prompt, Question, QuestionAnswer,
    RequestId, RpcError, SlashCommand, ThreadDetail, ThreadId, ThreadLiveState, ThreadRef,
    ThreadStatus, Timer, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage,
    WaitOutcome,
};

use crate::{
    bots::{Bots, TypingGuard},
    store::{
        ChildCreate, ChildLink, EntryPage, MAX_PAGE_SIZE, NewThread, StartedTurn, Store,
        StoreError, StoredThread, ThreadPatch, TurnCompletion, TurnWait,
    },
    worktrees::ManagedWorktrees,
};

const COMMAND_CAPACITY: usize = 64;
const EVENT_CAPACITY: usize = 512;
const WORKSPACE_CAPACITY: usize = 256;
const STREAM_INTERVAL: Duration = Duration::from_millis(50);
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(5);
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Configured harnesses and their default permission policies.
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

    /// The configured policy for `harness`, falling back to the default
    /// harness.
    #[must_use]
    pub fn permission(&self, harness: Option<&str>) -> Option<PermissionPolicy> {
        let id = harness.or(self.default.as_deref())?;
        self.configs.get(id).map(|config| config.permissions)
    }
}

#[derive(Debug, Clone)]
pub struct ThreadsConfig {
    pub harnesses: Harnesses,
    pub idle_timeout: Duration,
    pub cancel_grace: Duration,
    pub tools: Option<crate::tools::ThreadTools>,
    pub worktrees: Option<ManagedWorktrees>,
}

/// What a shared launch commits after resolving the thread's checkout.
#[derive(Debug, Clone)]
pub(crate) enum LaunchKind {
    Thread,
    Child,
    Fork {
        source: ThreadId,
        up_to_seq: Option<i64>,
    },
}

/// Input for the worktree-aware thread launch shared by RPC, fork, and
/// children.
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    pub thread_id: Option<ThreadId>,
    pub turn_id: Option<TurnId>,
    pub cwd: String,
    pub parent: Option<ThreadRef>,
    pub title: String,
    pub worktree_branch: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub options: BTreeMap<String, OptionValue>,
    pub permissions: Option<PermissionPolicy>,
    pub prompt: Option<String>,
    pub attachments: Vec<viz_protocol::AttachmentInput>,
    pub kind: LaunchKind,
    pub dedup_key: Option<String>,
}

/// Outcome of the shared launch path.
pub(crate) enum Launched {
    Thread(Box<ThreadDetail>),
    Child(ChildLink),
}

#[derive(Debug, Clone)]
pub struct TurnInput {
    pub prompt: Prompt,
    pub origin: TurnOrigin,
    pub reply_to: Option<String>,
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
    fn summary(&self) -> String {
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

    fn wakeup_prompt(&self) -> String {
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

/// One terminal turn observed by a child thread, handed to the completion
/// worker outside the actor's progress path.
#[derive(Debug, Clone)]
struct ChildCompletion {
    child_id: ThreadId,
    outcome: TurnOutcome,
    answer: Option<String>,
    error: Option<String>,
}

/// Result of reserving a parent's keyed-spawn admission.
#[derive(Debug)]
pub enum SpawnAdmission {
    /// A durable link already exists for this key.
    Existing(ChildLink),
    /// The caller now owns the in-flight reservation and must release it.
    Reserved,
}

#[derive(Debug)]
pub struct Subscription {
    pub detail: ThreadDetail,
    pub page: EntryPage,
    pub prefix: Option<Event>,
    pub events: broadcast::Receiver<Event>,
}

#[derive(Debug, thiserror::Error)]
pub enum ThreadsError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Acp(#[from] viz_acp::Error),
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

type StoreResult<T> = Result<T, StoreError>;

type Reply<T> = oneshot::Sender<ThreadResult<T>>;

#[derive(Debug, Clone)]
pub struct Threads {
    store: Store,
    registry: mpsc::Sender<RegistryMessage>,
    workspace: broadcast::Sender<Event>,
    settings: Arc<ThreadsConfig>,
    bots: Bots,
}

impl Threads {
    #[must_use]
    pub fn new(
        store: Store,
        config: ThreadsConfig,
        bots: Bots,
        cancel: CancellationToken,
        tasks: TaskTracker,
    ) -> Self {
        let (workspace, _) = broadcast::channel(WORKSPACE_CAPACITY);
        let (registry, requests) = mpsc::channel(COMMAND_CAPACITY);
        let (completions, completion_rx) = mpsc::unbounded_channel();
        let settings = Arc::new(config);
        let threads = Self {
            store,
            registry,
            workspace,
            settings,
            bots,
        };
        let manager = Registry {
            store: threads.store.clone(),
            settings: Arc::clone(&threads.settings),
            bots: threads.bots.clone(),
            workspace: threads.workspace.clone(),
            actors: HashMap::new(),
            cancel: cancel.clone(),
            tasks,
            completions,
        };
        let worker = threads.clone();
        let _completion_task = manager.tasks.spawn(async move {
            worker.run_completions(completion_rx, cancel).await;
        });
        manager.spawn(requests);
        threads
    }

    fn apply_default_permissions(&self, thread: &mut NewThread) {
        if thread.permissions.is_none() {
            let bot = thread
                .bot
                .as_deref()
                .and_then(|bot| self.bots.permission(bot));
            let harness = self
                .settings
                .harnesses
                .permission(thread.harness.as_deref());
            thread.permissions = Some(bot.or(harness).unwrap_or_default());
        }
    }

    pub async fn launch(&self, mut thread: NewThread) -> ThreadResult<StoredThread> {
        self.apply_default_permissions(&mut thread);
        let stored = self.store.create_thread(thread).await?;
        self.publish_thread_created();
        Ok(stored)
    }

    /// Broadcasts a committed newly created thread to workspace clients.
    pub(crate) fn publish_thread_created(&self) {
        if self.workspace.send(Event::ThreadsChanged).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }

    /// Creates an ordinary thread or atomic local child through the one
    /// worktree-aware launch path.
    ///
    /// # Errors
    /// Returns an RPC error when validation, creation, or the initial send
    /// fails.
    #[expect(
        clippy::too_many_lines,
        reason = "one launch path validates, creates the worktree, and starts the thread"
    )]
    pub(crate) async fn launch_shared(&self, launch: Launch) -> Result<Launched, RpcError> {
        if matches!(&launch.kind, LaunchKind::Thread)
            && let Some(id) = launch.thread_id.clone()
            && self.store.get_thread(id.clone()).await?.is_some()
        {
            return Ok(Launched::Thread(Box::new(self.detail(id).await?)));
        }
        let Launch {
            thread_id,
            turn_id,
            cwd,
            parent,
            title,
            worktree_branch,
            harness,
            model,
            options,
            permissions,
            prompt,
            attachments,
            kind,
            dedup_key,
        } = launch;
        if prompt.is_none() && !attachments.is_empty() {
            return Err(RpcError::invalid_input(
                "attachments require an initial prompt",
            ));
        }
        let attachments = Store::validate_attachments(&attachments)?;
        let path = Path::new(&cwd);
        if !path.is_absolute() {
            return Err(RpcError::invalid_input(
                "working directory must be an absolute path",
            ));
        }
        require_directory(path).await?;
        if worktree_branch.is_none()
            && let Some(worktrees) = self.settings.worktrees.as_ref()
            && worktrees.contains(path)
        {
            return Err(RpcError::invalid_input(
                "managed worktrees must be created with worktree_branch",
            ));
        }
        let (cwd, worktree, repo, created) = if let Some(branch) = worktree_branch {
            let worktrees = self
                .settings
                .worktrees
                .as_ref()
                .ok_or_else(|| RpcError::unavailable("worktree manager unavailable"))?;
            let created = worktrees.create(&cwd, &branch).await?;
            let path = created.path.to_string_lossy().into_owned();
            let repository = created.repository.to_string_lossy().into_owned();
            (path.clone(), Some(path), repository, Some(created))
        } else {
            let repo = Repository::main_root(path)
                .await
                .map_err(crate::rpc::git_error)?
                .map_or_else(|| cwd.clone(), |root| root.to_string_lossy().into_owned());
            (cwd, None, repo, None)
        };
        let mut thread = NewThread::new(cwd, repo);
        if let Some(id) = thread_id {
            thread.id = id;
        }
        thread.title = title;
        thread.worktree = worktree;
        thread.harness = harness;
        thread.model = model;
        thread.options = options;
        thread.permissions = permissions;
        thread.parent = parent;
        let origin = if thread.parent.is_some() {
            TurnOrigin::Agent
        } else {
            TurnOrigin::User
        };
        match kind {
            LaunchKind::Thread => {
                let stored = match self.launch(thread).await {
                    Ok(stored) => stored,
                    Err(error) => {
                        if let Some(created) = &created {
                            created.discard().await;
                        }
                        return Err(error.into());
                    }
                };
                if let Some(text) = prompt {
                    let references = self
                        .store
                        .put_attachments(stored.summary.id.clone(), &attachments)
                        .await?;
                    let input = TurnInput {
                        prompt: Prompt {
                            text,
                            attachments: references,
                        },
                        origin,
                        reply_to: None,
                    };
                    self.send_with_id(stored.summary.id.clone(), input, turn_id)
                        .await?;
                }
                Ok(Launched::Thread(Box::new(
                    self.detail(stored.summary.id).await?,
                )))
            }
            LaunchKind::Child => {
                let prompt = Prompt {
                    text: prompt.unwrap_or_default(),
                    attachments: Vec::new(),
                };
                let result = self
                    .launch_child(thread, dedup_key.as_deref(), prompt, turn_id)
                    .await;
                match result {
                    Ok(ChildCreate::Created(link)) => Ok(Launched::Child(link)),
                    Ok(ChildCreate::Existing(link)) => {
                        if let Some(created) = &created {
                            created.discard().await;
                        }
                        Ok(Launched::Child(link))
                    }
                    Err(error) => {
                        if let Some(created) = &created {
                            created.discard().await;
                        }
                        Err(error.into())
                    }
                }
            }
            LaunchKind::Fork { source, up_to_seq } => {
                let stored = match self.store.fork_thread(source, thread, up_to_seq).await {
                    Ok(stored) => stored,
                    Err(error) => {
                        if let Some(created) = &created {
                            created.discard().await;
                        }
                        return Err(error.into());
                    }
                };
                drop(created);
                self.publish_thread_created();
                Ok(Launched::Thread(Box::new(
                    self.detail(stored.summary.id).await?,
                )))
            }
        }
    }

    /// Stores attachments and sends one prompt to a local thread.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the thread is missing or the send fails.
    pub(crate) async fn send_prompt(
        &self,
        thread_id: ThreadId,
        text: String,
        attachments: Vec<viz_protocol::AttachmentInput>,
        origin: TurnOrigin,
    ) -> ThreadResult<TurnSummary> {
        self.store
            .get_thread(thread_id.clone())
            .await?
            .ok_or_else(|| StoreError::NoThread(thread_id.clone()))?;
        let prepared = Store::validate_attachments(&attachments)?;
        let references = self
            .store
            .put_attachments(thread_id.clone(), &prepared)
            .await?;
        let input = TurnInput {
            prompt: Prompt {
                text,
                attachments: references,
            },
            origin,
            reply_to: None,
        };
        self.send(thread_id, input).await
    }

    /// Builds a child summary from local actor state and the durable
    /// transcript.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the thread is missing or not a subagent.
    pub(crate) async fn child_summary(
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
            WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout => (None, None),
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

    /// Atomically creates a local child thread, its parent link, and its
    /// initial queued turn, then starts the child actor draining it.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] on database or actor failure.
    pub async fn launch_child(
        &self,
        mut thread: NewThread,
        dedup_key: Option<&str>,
        prompt: Prompt,
        turn_id: Option<TurnId>,
    ) -> ThreadResult<ChildCreate> {
        let Some(parent) = thread.parent.clone() else {
            return Err(StoreError::Invalid("child thread requires a parent".to_owned()).into());
        };
        self.apply_default_permissions(&mut thread);
        let title = thread.title.clone();
        let created = self
            .store
            .create_child_thread(
                thread,
                parent.thread_id,
                &parent.env,
                &title,
                dedup_key,
                prompt,
                turn_id,
            )
            .await?;
        if let ChildCreate::Created(link) = &created {
            self.publish_thread_created();
            if let Err(error) = self.drain(link.child.thread_id.clone()).await {
                tracing::warn!(%error, thread = %link.child.thread_id, "starting child turn");
            }
        }
        Ok(created)
    }

    pub async fn send(&self, thread_id: ThreadId, input: TurnInput) -> ThreadResult<TurnSummary> {
        self.send_with_id(thread_id, input, None).await
    }

    pub(crate) async fn send_with_id(
        &self,
        thread_id: ThreadId,
        input: TurnInput,
        turn_id: Option<TurnId>,
    ) -> ThreadResult<TurnSummary> {
        self.command(thread_id, |reply| Command::Send {
            input,
            turn_id,
            reply,
        })
        .await
    }

    /// Reserves a keyed-spawn slot in the parent actor after checking the
    /// durable link.
    ///
    /// # Errors
    /// Returns [`ThreadsError::Conflict`] while the same key is in flight.
    pub async fn reserve_spawn(
        &self,
        parent_id: ThreadId,
        key: String,
    ) -> ThreadResult<SpawnAdmission> {
        self.command(parent_id, |reply| Command::ReserveSpawn { key, reply })
            .await
    }

    /// Releases an in-flight keyed-spawn reservation.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the parent actor is gone.
    pub async fn release_spawn(&self, parent_id: ThreadId, key: String) -> ThreadResult<()> {
        self.command(parent_id, |reply| Command::ReleaseSpawn { key, reply })
            .await
    }

    async fn run_completions(
        self,
        mut completions: mpsc::UnboundedReceiver<ChildCompletion>,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                Some(completion) = completions.recv() => self.deliver_completion(completion).await,
                else => break,
            }
        }
    }

    async fn deliver_completion(&self, completion: ChildCompletion) {
        let Ok(Some(link)) = self.store.child_link(completion.child_id).await else {
            return;
        };
        if !self.bots.is_home(&link.parent_id) {
            return;
        }
        let result = ChildFinished {
            child: link.child,
            title: link.title,
            outcome: completion.outcome,
            answer: completion.answer,
            error: completion.error,
        };
        if let Err(error) = self.record_task_result(link.parent_id, result).await {
            tracing::warn!(%error, "recording subagent task result");
        }
    }

    /// Records a finished child subagent in a bot home thread and queues a
    /// wakeup turn through the parent actor.
    ///
    /// # Errors
    /// Returns [`ThreadsError`] when the parent actor rejects the update.
    pub async fn record_task_result(
        &self,
        parent_id: ThreadId,
        result: ChildFinished,
    ) -> ThreadResult<bool> {
        if !self.bots.is_home(&parent_id) {
            return Ok(false);
        }
        self.command(parent_id, |reply| Command::ChildFinished { result, reply })
            .await
    }

    pub async fn stop(&self, thread_id: ThreadId) -> ThreadResult<()> {
        self.command(thread_id, Command::Stop).await
    }

    pub async fn cancel_queued(&self, id: ThreadId, turn: TurnId) -> ThreadResult<TurnSummary> {
        self.command(id, |reply| Command::CancelQueued {
            turn_id: turn,
            reply,
        })
        .await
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
        let wait = self.command(id, Command::Wait);
        let Some(timeout) = timeout else {
            return wait.await;
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(result) => result,
            Err(_elapsed) => Ok(WaitOutcome::Timeout),
        }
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
        match self.store.turn_wait(id.clone(), turn_id.clone()).await? {
            TurnWait::Missing => return Err(StoreError::NoTurn(turn_id).into()),
            TurnWait::Finished(outcome) => return Ok(outcome),
            TurnWait::Active => {}
        }
        let wait = self.command(id, |reply| Command::WaitTurn { turn_id, reply });
        let Some(timeout) = timeout else {
            return wait.await;
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(result) => result,
            Err(_elapsed) => Ok(WaitOutcome::Timeout),
        }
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
        self.command(id, |reply| Command::Update { patch, reply })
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

    pub async fn drain_all(&self) -> ThreadResult<()> {
        for thread_id in self.store.queued_threads().await? {
            self.drain(thread_id).await?;
        }
        Ok(())
    }

    #[must_use]
    pub fn workspace_events(&self) -> broadcast::Receiver<Event> {
        self.workspace.subscribe()
    }

    pub(crate) fn workspace_sender(&self) -> broadcast::Sender<Event> {
        self.workspace.clone()
    }

    async fn command<R>(
        &self,
        thread_id: ThreadId,
        make: impl FnOnce(Reply<R>) -> Command,
    ) -> ThreadResult<R> {
        let commands = self.handle(thread_id).await?;
        let (reply, response) = oneshot::channel();
        commands
            .send(make(reply))
            .await
            .map_err(|_closed| ThreadsError::Closed)?;
        response.await.map_err(|_closed| ThreadsError::Closed)?
    }

    async fn handle(&self, thread_id: ThreadId) -> ThreadResult<mpsc::Sender<Command>> {
        let (reply, response) = oneshot::channel();
        self.registry
            .send(RegistryMessage::Handle { thread_id, reply })
            .await
            .map_err(|_closed| ThreadsError::Closed)?;
        response
            .await
            .map_err(|_closed| ThreadsError::Closed)?
            .map_err(ThreadsError::from)
    }
}

enum RegistryMessage {
    Handle {
        thread_id: ThreadId,
        reply: oneshot::Sender<StoreResult<mpsc::Sender<Command>>>,
    },
    Remove(ThreadId),
    Statuses {
        reply: oneshot::Sender<BTreeMap<ThreadId, ThreadStatus>>,
    },
}

struct ActorHandle {
    commands: mpsc::Sender<Command>,
    status: watch::Receiver<ThreadStatus>,
}

struct Registry {
    store: Store,
    settings: Arc<ThreadsConfig>,
    bots: Bots,
    workspace: broadcast::Sender<Event>,
    actors: HashMap<ThreadId, ActorHandle>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    completions: mpsc::UnboundedSender<ChildCompletion>,
}

impl Registry {
    fn spawn(self, requests: mpsc::Receiver<RegistryMessage>) {
        let tasks = self.tasks.clone();
        tasks.spawn(self.run(requests));
    }

    async fn run(mut self, mut requests: mpsc::Receiver<RegistryMessage>) {
        loop {
            tokio::select! {
                () = self.cancel.cancelled() => break,
                message = requests.recv() => {
                    let Some(message) = message else { break };
                    match message {
                        RegistryMessage::Handle { thread_id, reply } => {
                            deliver(reply, self.handle(thread_id).await);
                        }
                        RegistryMessage::Remove(thread_id) => {
                            self.actors.remove(&thread_id);
                        }
                        RegistryMessage::Statuses { reply } => {
                            let statuses = self
                                .actors
                                .iter()
                                .map(|(thread_id, actor)| {
                                    (thread_id.clone(), *actor.status.borrow())
                                })
                                .collect();
                            if reply.send(statuses).is_err() {
                                tracing::trace!("status requester went away");
                            }
                        }
                    }
                }
            }
        }
    }

    async fn handle(&mut self, thread_id: ThreadId) -> StoreResult<mpsc::Sender<Command>> {
        if let Some(actor) = self.actors.get(&thread_id) {
            if !actor.commands.is_closed() {
                return Ok(actor.commands.clone());
            }
            self.actors.remove(&thread_id);
        }
        let Some(stored) = self.store.get_thread(thread_id.clone()).await? else {
            return Err(StoreError::NoThread(thread_id));
        };
        let (commands, command_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (status_tx, status_rx) = watch::channel(stored.summary.status);
        let actor = Actor {
            thread_id: thread_id.clone(),
            store: self.store.clone(),
            settings: Arc::clone(&self.settings),
            bots: self.bots.clone(),
            completions: self.completions.clone(),
            workspace: self.workspace.clone(),
            commands: command_rx,
            events,
            harness: Harness::Closed,
            running: None,
            questions: BTreeMap::new(),
            waiters: Vec::new(),
            turn_waiters: Vec::new(),
            reserved_spawns: BTreeSet::new(),
            block: None,
            stream_due: None,
            cancel_deadline: None,
            idle_deadline: None,
            last_turn: (stored.summary.status == ThreadStatus::Error)
                .then_some(TurnOutcome::Failed),
            status: stored.summary.status,
            status_tx,
            permissions: stored.permissions,
            session_id: stored.session_id,
            options: Vec::new(),
            slash_commands: Vec::new(),
            halted: None,
            cancel: self.cancel.clone(),
        };
        self.tasks.clone().spawn(actor.run());
        self.actors.insert(
            thread_id,
            ActorHandle {
                commands: commands.clone(),
                status: status_rx,
            },
        );
        Ok(commands)
    }
}

enum Command {
    Send {
        input: TurnInput,
        turn_id: Option<TurnId>,
        reply: Reply<TurnSummary>,
    },
    WaitTurn {
        turn_id: TurnId,
        reply: Reply<WaitOutcome>,
    },
    ReserveSpawn {
        key: String,
        reply: Reply<SpawnAdmission>,
    },
    ReleaseSpawn {
        key: String,
        reply: Reply<()>,
    },
    ChildFinished {
        result: ChildFinished,
        reply: Reply<bool>,
    },
    Stop(Reply<()>),
    CancelQueued {
        turn_id: TurnId,
        reply: Reply<TurnSummary>,
    },
    Answer {
        request_id: RequestId,
        answer: QuestionAnswer,
        reply: Reply<()>,
    },
    FireTimer {
        timer: Timer,
        next_due_at: Option<i64>,
        reply: Reply<Option<TurnSummary>>,
    },
    Wait(Reply<WaitOutcome>),
    Observe(Reply<Subscription>),
    Detail(Reply<ThreadDetail>),
    Drain {
        reply: Reply<()>,
    },
    Update {
        patch: ThreadPatch,
        reply: Reply<StoredThread>,
    },
    Move {
        cwd: String,
        repo: String,
        reply: Reply<StoredThread>,
    },
    Delete(Reply<bool>),
}
type OpenFuture =
    Pin<Box<dyn Future<Output = Result<(Session, Events, PromptInput), String>> + Send>>;
#[expect(
    clippy::large_enum_variant,
    reason = "the actor owns its ready session directly"
)]
enum Harness {
    Closed,
    Opening(OpenFuture),
    Ready { session: Session, events: Events },
}
struct Running {
    started: StartedTurn,
    answer: Option<String>,
    typing: Option<TypingGuard>,
}
struct Block {
    entry: EntryId,
    kind: DeltaKind,
    text: String,
    sent: usize,
}
enum Wake {
    Command(Option<Command>),
    Opened(Result<(Session, Events, PromptInput), String>),
    Event(Option<HarnessEvent>),
    Timer,
    Stop,
}
struct Actor {
    thread_id: ThreadId,
    store: Store,
    settings: Arc<ThreadsConfig>,
    bots: Bots,
    completions: mpsc::UnboundedSender<ChildCompletion>,
    workspace: broadcast::Sender<Event>,
    commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    harness: Harness,
    running: Option<Running>,
    questions: BTreeMap<RequestId, PendingQuestion>,
    waiters: Vec<Reply<WaitOutcome>>,
    turn_waiters: Vec<(TurnId, Reply<WaitOutcome>)>,
    reserved_spawns: BTreeSet<String>,
    block: Option<Block>,
    stream_due: Option<Instant>,
    cancel_deadline: Option<Instant>,
    idle_deadline: Option<Instant>,
    last_turn: Option<TurnOutcome>,
    status: ThreadStatus,
    status_tx: watch::Sender<ThreadStatus>,
    permissions: PermissionPolicy,
    session_id: Option<String>,
    options: Vec<HarnessOption>,
    slash_commands: Vec<SlashCommand>,
    halted: Option<String>,
    cancel: CancellationToken,
}
impl Actor {
    async fn run(mut self) {
        loop {
            let deadline = [self.stream_due, self.cancel_deadline, self.idle_deadline]
                .into_iter()
                .flatten()
                .min();
            let wake = {
                let Self {
                    harness,
                    commands,
                    cancel,
                    ..
                } = &mut self;
                let timer = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now));
                match harness {
                    Harness::Opening(future) => tokio::select! {
                        () = cancel.cancelled() => Wake::Stop,
                        command = commands.recv() => Wake::Command(command),
                        opened = future.as_mut() => Wake::Opened(opened),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                    Harness::Ready { events, .. } => tokio::select! {
                        () = cancel.cancelled() => Wake::Stop,
                        command = commands.recv() => Wake::Command(command),
                        event = events.recv() => Wake::Event(event),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                    Harness::Closed => tokio::select! {
                        () = cancel.cancelled() => Wake::Stop,
                        command = commands.recv() => Wake::Command(command),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                }
            };
            match wake {
                Wake::Stop | Wake::Command(None) => break,
                Wake::Command(Some(command)) => {
                    if self.handle_command(command).await.is_break() {
                        break;
                    }
                }
                Wake::Opened(result) => self.handle_opened(result).await,
                Wake::Event(Some(event)) => self.handle_event(event).await,
                Wake::Event(None) => {
                    self.harness_gone("harness event stream closed".to_owned())
                        .await;
                }
                Wake::Timer => self.handle_deadline().await,
            }
        }
    }

    async fn handle_deadline(&mut self) {
        let now = Instant::now();
        if self.stream_due.is_some_and(|due| now >= due) {
            self.flush_stream();
        }
        if self.cancel_deadline.is_some_and(|due| now >= due) {
            self.cancel_deadline = None;
            if self.running.is_some() {
                self.drop_session();
                self.complete_turn(TurnEnd::Cancelled, None).await;
                self.advance().await;
            }
        }
        if self.idle_deadline.is_some_and(|due| now >= due) {
            self.idle_deadline = None;
            if self.running.is_none() {
                self.drop_session();
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> ControlFlow<()> {
        match command {
            Command::Send {
                input,
                turn_id,
                reply,
            } => deliver(reply, self.on_send(input, turn_id).await),
            Command::WaitTurn { turn_id, reply } => self.on_wait_turn(turn_id, reply).await,
            Command::ReserveSpawn { key, reply } => {
                deliver(reply, self.on_reserve_spawn(key).await);
            }
            Command::ReleaseSpawn { key, reply } => {
                self.reserved_spawns.remove(&key);
                deliver(reply, Ok(()));
            }
            Command::ChildFinished { result, reply } => {
                deliver(reply, self.on_child_finished(result).await);
            }
            Command::Stop(reply) => deliver(reply, self.on_stop().await),
            Command::CancelQueued { turn_id, reply } => deliver(reply, self.unqueue(turn_id).await),
            Command::Answer {
                request_id,
                answer,
                reply,
            } => deliver(reply, self.on_answer(request_id, answer)),
            Command::FireTimer {
                timer,
                next_due_at,
                reply,
            } => deliver(reply, self.on_fire_timer(timer, next_due_at).await),
            Command::Wait(reply) => self.on_wait(reply).await,
            Command::Observe(reply) => deliver(reply, self.on_observe().await),
            Command::Detail(reply) => deliver(reply, self.thread_detail().await),
            Command::Drain { reply } => {
                self.advance().await;
                deliver(reply, Ok(()));
            }
            Command::Update { patch, reply } => deliver(reply, self.update(patch).await),
            Command::Move { cwd, repo, reply } => {
                deliver(reply, self.relocate(cwd, repo).await);
            }
            Command::Delete(reply) => {
                let result = self.on_delete().await;
                let deleted = result.is_ok();
                deliver(reply, result);
                if deleted {
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    }

    async fn on_send(
        &mut self,
        input: TurnInput,
        turn_id: Option<TurnId>,
    ) -> ThreadResult<TurnSummary> {
        if let Some(reason) = &self.halted {
            return Err(ThreadsError::Execution(reason.clone()));
        }
        let id = self.thread_id.clone();
        let queued = self
            .store
            .enqueue_turn_with_id(
                id,
                input.prompt,
                input.origin,
                input.reply_to.as_deref(),
                turn_id,
            )
            .await?;
        self.after_enqueue(queued).await
    }

    async fn on_wait_turn(&mut self, turn_id: TurnId, reply: Reply<WaitOutcome>) {
        match self
            .store
            .turn_wait(self.thread_id.clone(), turn_id.clone())
            .await
        {
            Ok(TurnWait::Finished(outcome)) => deliver(reply, Ok(outcome)),
            Ok(TurnWait::Missing) => deliver(reply, Err(StoreError::NoTurn(turn_id).into())),
            Ok(TurnWait::Active) => {
                self.turn_waiters.retain(|(_, waiter)| !waiter.is_closed());
                self.turn_waiters.push((turn_id, reply));
            }
            Err(error) => deliver(reply, Err(error.into())),
        }
    }

    async fn on_reserve_spawn(&mut self, key: String) -> ThreadResult<SpawnAdmission> {
        if let Some(link) = self
            .store
            .find_child_by_key(self.thread_id.clone(), &key)
            .await?
        {
            return Ok(SpawnAdmission::Existing(link));
        }
        if !self.reserved_spawns.insert(key.clone()) {
            return Err(ThreadsError::Conflict(format!(
                "spawn key {key:?} is already in progress"
            )));
        }
        Ok(SpawnAdmission::Reserved)
    }

    async fn on_child_finished(&mut self, result: ChildFinished) -> ThreadResult<bool> {
        if let Some(reason) = &self.halted {
            return Err(ThreadsError::Execution(reason.clone()));
        }
        let summary = result.summary();
        let wakeup = result.wakeup_prompt();
        let (entry, turn) = self
            .store
            .record_child_finished(
                self.thread_id.clone(),
                result.child,
                &result.title,
                result.outcome,
                summary,
                wakeup,
            )
            .await?;
        self.emit(Event::EntryUpserted { entry });
        let _turn = self.after_enqueue(turn).await?;
        Ok(true)
    }

    async fn on_fire_timer(
        &mut self,
        timer: Timer,
        next_due_at: Option<i64>,
    ) -> ThreadResult<Option<TurnSummary>> {
        if let Some(reason) = &self.halted {
            return Err(ThreadsError::Execution(reason.clone()));
        }
        let id = self.thread_id.clone();
        let Some(queued) = self.store.fire_timer(id, &timer, next_due_at).await? else {
            return Ok(None);
        };
        Ok(Some(self.after_enqueue(queued).await?))
    }

    async fn after_enqueue(&mut self, queued: TurnSummary) -> ThreadResult<TurnSummary> {
        self.emit_turn(queued.clone());
        self.workspace_changed();
        if self.running.is_none() {
            self.advance().await;
        }
        Ok(queued)
    }

    async fn on_stop(&mut self) -> ThreadResult<()> {
        if self.running.is_none() {
            return Ok(());
        }
        if let Harness::Ready { session, .. } = &self.harness
            && session.cancel().is_ok()
        {
            self.cancel_deadline
                .get_or_insert_with(|| Instant::now() + self.settings.cancel_grace);
            if !self.questions.is_empty() {
                self.questions.clear();
                self.emit_live(None, None);
            }
            return Ok(());
        }
        self.drop_session();
        self.complete_turn(TurnEnd::Cancelled, None).await;
        self.advance().await;
        Ok(())
    }

    async fn unqueue(&mut self, turn_id: TurnId) -> ThreadResult<TurnSummary> {
        let cancelled = self
            .store
            .cancel_queued(self.thread_id.clone(), turn_id)
            .await?;
        self.emit_turn(cancelled.clone());
        self.workspace_changed();
        self.resolve_turn_waiters(
            &cancelled.id,
            &WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                answer: None,
                error: None,
            },
        );
        if self.running.is_none() {
            self.advance().await;
        }
        Ok(cancelled)
    }

    fn on_answer(&mut self, request_id: RequestId, answer: QuestionAnswer) -> ThreadResult<()> {
        let Some(pending) = self.questions.remove(&request_id) else {
            return Err(ThreadsError::NoQuestion(request_id));
        };
        match pending.answer(answer) {
            Ok(()) => {
                self.emit_live(None, None);
                Ok(())
            }
            Err(InvalidAnswer { pending, reason }) => {
                self.questions.insert(request_id, *pending);
                Err(ThreadsError::InvalidAnswer(reason))
            }
        }
    }

    async fn on_wait(&mut self, reply: Reply<WaitOutcome>) {
        if let Some(pending) = self.questions.values().next() {
            let question = pending.question().clone();
            return deliver(reply, Ok(WaitOutcome::WaitingQuestion { question }));
        }
        if self.running.is_some() {
            self.waiters.retain(|waiter| !waiter.is_closed());
            self.waiters.push(reply);
            return;
        }
        if let Some(reason) = &self.halted {
            return deliver(reply, Err(ThreadsError::Execution(reason.clone())));
        }
        match self.store.has_queued_turns(self.thread_id.clone()).await {
            Ok(true) => {
                self.waiters.retain(|waiter| !waiter.is_closed());
                self.waiters.push(reply);
                self.advance().await;
            }
            Ok(false) => {
                let outcome = self.store.last_outcome(self.thread_id.clone()).await;
                deliver(reply, outcome.map_err(ThreadsError::from));
            }
            Err(error) => deliver(reply, Err(error.into())),
        }
    }

    fn resolve_turn_waiters(&mut self, turn_id: &TurnId, outcome: &WaitOutcome) {
        let waiters = std::mem::take(&mut self.turn_waiters);
        for (waiter_turn, reply) in waiters {
            if waiter_turn == *turn_id {
                deliver(reply, Ok(outcome.clone()));
            } else {
                self.turn_waiters.push((waiter_turn, reply));
            }
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn thread_detail(&mut self) -> ThreadResult<ThreadDetail> {
        let id = self.thread_id.clone();
        let Some(stored) = self.store.get_thread(id.clone()).await? else {
            return Err(StoreError::NoThread(id).into());
        };
        let mut running_turn = None;
        let mut queued_turns = Vec::new();
        for turn in self.store.active_turns(id).await? {
            if turn.status == TurnStatus::Running {
                running_turn = Some(turn);
            } else {
                queued_turns.push(turn);
            }
        }
        let pending_question = self
            .questions
            .values()
            .next()
            .map(|pending| pending.question().clone());
        let mut summary = stored.summary;
        summary.status = self.live_state().status();
        Ok(ThreadDetail {
            summary,
            options: stored.options,
            permissions: stored.permissions,
            available_options: self.options.clone(),
            commands: self.slash_commands.clone(),
            pending_question,
            running_turn,
            queued_turns,
        })
    }

    async fn on_observe(&mut self) -> ThreadResult<Subscription> {
        let events = self.events.subscribe();
        let detail = self.thread_detail().await?;
        let page = self
            .store
            .read_entries(self.thread_id.clone(), EntryCursor::Latest, MAX_PAGE_SIZE)
            .await?;
        let block = self.block.as_ref().filter(|block| block.sent > 0);
        let prefix = block.map(|block| Event::StreamDelta {
            thread_id: self.thread_id.clone(),
            entry_id: block.entry.clone(),
            kind: block.kind,
            chunk: block.text[..block.sent].to_owned(),
        });
        Ok(Subscription {
            detail,
            page,
            prefix,
            events,
        })
    }

    async fn update(&mut self, patch: ThreadPatch) -> ThreadResult<StoredThread> {
        let updated = self
            .store
            .update_thread(self.thread_id.clone(), patch)
            .await
            .map_err(|error| match error {
                StoreError::Invalid(message) => ThreadsError::Conflict(message),
                other @ (StoreError::Open { .. }
                | StoreError::Migrate(_)
                | StoreError::Database(_)
                | StoreError::Json(_)
                | StoreError::Corrupt(_)
                | StoreError::NoThread(_)
                | StoreError::NoTurn(_)) => other.into(),
            })?;
        if updated.execution_changed {
            self.drop_session();
        }
        self.session_id.clone_from(&updated.thread.session_id);
        self.permissions = updated.thread.permissions;
        if self.permissions == PermissionPolicy::Allow && !self.questions.is_empty() {
            self.auto_answer_questions();
        }
        self.workspace_changed();
        Ok(updated.thread)
    }

    async fn relocate(&mut self, cwd: String, repo: String) -> ThreadResult<StoredThread> {
        if self.bots.is_home(&self.thread_id) {
            return Err(ThreadsError::Conflict(
                "configured bot home threads cannot move".to_owned(),
            ));
        }
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let current = self.thread().await?;
        let id = self.thread_id.clone();
        let updated = self.store.move_thread(id, &cwd, &repo).await?;
        if updated.summary.cwd != current.summary.cwd || updated.session_id != current.session_id {
            self.drop_session();
        }
        self.session_id.clone_from(&updated.session_id);
        self.workspace_changed();
        Ok(updated)
    }

    async fn on_delete(&mut self) -> ThreadResult<bool> {
        if self.bots.is_home(&self.thread_id) {
            return Err(ThreadsError::Conflict(
                "configured bot home threads cannot be deleted".to_owned(),
            ));
        }
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let deleted = self.store.delete_thread(self.thread_id.clone()).await?;
        if deleted
            && self
                .workspace
                .send(Event::ThreadDeleted {
                    id: self.thread_id.clone(),
                })
                .is_err()
        {
            tracing::trace!("workspace event dropped: no subscribers");
        }
        Ok(deleted)
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn busy(&mut self) -> StoreResult<bool> {
        if self.running.is_some() {
            return Ok(true);
        }
        self.store.has_pending_turns(self.thread_id.clone()).await
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn thread(&mut self) -> StoreResult<StoredThread> {
        let id = self.thread_id.clone();
        let stored = self.store.get_thread(id.clone()).await?;
        stored.ok_or_else(|| StoreError::NoThread(id))
    }

    async fn advance(&mut self) {
        if self.halted.is_some() || self.running.is_some() || self.cancel.is_cancelled() {
            return;
        }
        loop {
            if self.cancel.is_cancelled() {
                return;
            }
            let started = match self.store.start_next_turn(self.thread_id.clone()).await {
                Ok(Some(started)) => started,
                Ok(None) => return self.settle_idle().await,
                Err(error) => {
                    self.terminal_failure(format!("could not start queued turn: {error}"));
                    return;
                }
            };
            if self.start_claimed(started).await || self.halted.is_some() {
                return;
            }
        }
    }

    async fn start_claimed(&mut self, started: StartedTurn) -> bool {
        let typing = started
            .reply_to
            .as_deref()
            .and_then(|reply_to| self.bots.typing(&self.thread_id, reply_to));
        self.running = Some(Running {
            started: started.clone(),
            answer: None,
            typing,
        });
        self.emit_turn(started.summary.clone());
        self.emit_live(None, None);
        self.workspace_changed();
        let id = self.thread_id.clone();
        let prompt = self
            .store
            .upsert_prompt_entry(
                id,
                started.summary.id.clone(),
                &started.summary.prompt,
                started.summary.origin,
            )
            .await;
        match prompt {
            Ok(entry) => self.emit(Event::EntryUpserted { entry }),
            Err(error) => {
                self.fail_running(format!("could not persist prompt entry: {error}"))
                    .await;
                return false;
            }
        }
        if self.cancel.is_cancelled() {
            return true;
        }
        if matches!(&self.harness, Harness::Ready { .. }) {
            let input = match prepare_input(
                self.store.clone(),
                self.thread_id.clone(),
                started.summary.prompt.clone(),
            )
            .await
            {
                Ok(input) => input,
                Err(message) => {
                    self.fail_running(message).await;
                    return false;
                }
            };
            return self.submit_prompt(input, true).await;
        }
        if matches!(&self.harness, Harness::Opening(_)) {
            return true;
        }
        if let Err(message) = self.start_opening().await {
            self.fail_running(message).await;
            return false;
        }
        true
    }

    async fn start_opening(&mut self) -> Result<(), String> {
        let running = self
            .running
            .as_ref()
            .ok_or_else(|| "no running turn".to_owned())?;
        let prompt = running.started.summary.prompt.clone();
        let turn_id = running.started.summary.id.clone();
        let stored = self.thread().await.map_err(|error| error.to_string())?;
        let harness_id = stored
            .summary
            .harness
            .clone()
            .or_else(|| self.settings.harnesses.default.clone())
            .ok_or_else(|| "thread has no harness configured".to_owned())?;
        let config = self
            .settings
            .harnesses
            .config(&harness_id)
            .cloned()
            .ok_or_else(|| format!("unknown harness {harness_id:?}"))?;
        let store = self.store.clone();
        let bots = self.bots.clone();
        let thread_id = self.thread_id.clone();
        let mut setup = SessionSetup {
            cwd: PathBuf::from(stored.summary.cwd),
            resume: stored.session_id,
            seed: None,
            model: stored.summary.model,
            options: stored.options,
            tools: self
                .settings
                .tools
                .as_ref()
                .map(|tools| tools.mcp_tools(&self.thread_id)),
        };
        let future = Box::pin(async move {
            let input = prepare_input(store.clone(), thread_id.clone(), prompt).await?;
            setup.seed = seed(&store, &bots, &thread_id, &turn_id).await?;
            match tokio::time::timeout(OPEN_TIMEOUT, Session::open(&config, setup)).await {
                Ok(Ok((session, events))) => Ok((session, events, input)),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_elapsed) => Err(format!("opening harness {harness_id:?} timed out")),
            }
        });
        self.harness = Harness::Opening(future);
        Ok(())
    }

    async fn submit_prompt(&mut self, input: PromptInput, allow_reopen: bool) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let (result, session_id) = match &mut self.harness {
            Harness::Ready { session, .. } => {
                (session.prompt(input), Some(session.id().to_owned()))
            }
            Harness::Opening(_) | Harness::Closed => (Err(AcpError::Exited), None),
        };
        match result {
            Ok(()) => {
                if let Some(session_id) = session_id {
                    self.persist_session(session_id).await;
                }
                true
            }
            Err(AcpError::Exited) if allow_reopen => {
                self.drop_session();
                if let Err(message) = self.start_opening().await {
                    self.fail_running(message).await;
                    return false;
                }
                true
            }
            Err(error) => {
                self.fail_running(error.to_string()).await;
                false
            }
        }
    }

    async fn persist_session(&mut self, session_id: String) {
        if self.session_id.as_deref() == Some(session_id.as_str()) {
            return;
        }
        match self
            .store
            .set_session_id(self.thread_id.clone(), Some(&session_id))
            .await
        {
            Ok(()) => {
                self.session_id = Some(session_id);
                self.workspace_changed();
            }
            Err(error) => self.emit(Event::Notice {
                level: NoticeLevel::Error,
                message: format!("could not persist session id: {error}"),
            }),
        }
    }

    async fn handle_opened(&mut self, result: Result<(Session, Events, PromptInput), String>) {
        let (session, events, input) = match result {
            Ok(opened) => opened,
            Err(message) => {
                self.harness = Harness::Closed;
                self.fail_running(message).await;
                return self.advance().await;
            }
        };
        self.harness = Harness::Ready { session, events };
        if !self.submit_prompt(input, false).await {
            self.advance().await;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one completion commits the outcome, resolves waiters, and wakes the parent"
    )]
    async fn complete_turn(&mut self, end: TurnEnd, usage: Option<&Usage>) {
        let end = if let Err(error) = self.flush_block().await {
            self.clear_session();
            TurnEnd::Failed {
                message: format!("could not persist transcript: {error}"),
            }
        } else {
            end
        };
        self.questions.clear();
        self.cancel_deadline = None;
        self.stream_due = None;
        let Some(Running {
            started,
            answer,
            typing,
        }) = self.running.take()
        else {
            return;
        };
        drop(typing);
        let completion = match &end {
            TurnEnd::Completed => TurnCompletion::Completed,
            TurnEnd::Cancelled => TurnCompletion::Cancelled,
            TurnEnd::Failed { message } => TurnCompletion::Failed {
                error: message.clone(),
            },
        };
        let turn_id = started.summary.id.clone();
        let finished = self.store.finish_turn(turn_id, completion, usage).await;
        match finished {
            Ok(summary) => {
                self.last_turn = summary.status.outcome();
                self.emit_turn(summary.clone());
                self.workspace_changed();
                let outcome = summary.status.outcome().unwrap_or(TurnOutcome::Completed);
                let result = WaitOutcome::Completed {
                    status: outcome,
                    answer: answer.clone(),
                    error: summary.error.clone(),
                };
                self.resolve_turn_waiters(&summary.id, &result);
                if self.bots.is_home(&self.thread_id) {
                    let result = self
                        .bots
                        .commit_home(&self.thread_id, &summary, &self.cancel)
                        .await;
                    if let Err(error) = result
                        && !self.cancel.is_cancelled()
                    {
                        tracing::warn!(%error, thread = %self.thread_id, "committing bot home");
                    }
                }
                if !self.cancel.is_cancelled() {
                    self.bots
                        .finished(&summary, started.reply_to.as_deref(), answer.as_deref());
                    let _sent = self.completions.send(ChildCompletion {
                        child_id: self.thread_id.clone(),
                        outcome,
                        answer,
                        error: summary.error.clone(),
                    });
                }
            }
            Err(error) => {
                self.terminal_failure(format!("could not finish turn: {error}"));
            }
        }
    }

    fn clear_session(&mut self) {
        self.harness = Harness::Closed;
        self.options.clear();
        self.slash_commands.clear();
        self.cancel_deadline = None;
        self.idle_deadline = None;
    }

    async fn fail_running(&mut self, message: String) {
        self.drop_session();
        self.complete_turn(TurnEnd::Failed { message }, None).await;
    }

    fn terminal_failure(&mut self, message: String) {
        self.halted = Some(message.clone());
        self.clear_session();
        self.questions.clear();
        self.block = None;
        self.stream_due = None;
        for waiter in self.waiters.drain(..) {
            deliver(waiter, Err(ThreadsError::Execution(message.clone())));
        }
        for (_, waiter) in self.turn_waiters.drain(..) {
            deliver(waiter, Err(ThreadsError::Execution(message.clone())));
        }
        self.emit(Event::Notice {
            level: NoticeLevel::Error,
            message,
        });
    }

    async fn harness_gone(&mut self, message: String) {
        let was_running = self.running.is_some();
        self.drop_session();
        if was_running {
            self.questions.clear();
            self.complete_turn(TurnEnd::Failed { message }, None).await;
            self.advance().await;
        }
    }

    async fn settle_idle(&mut self) {
        if self.halted.is_some() {
            return;
        }
        self.emit_live(None, None);
        if !self.waiters.is_empty() {
            self.waiters.retain(|waiter| !waiter.is_closed());
            let outcome = self.store.last_outcome(self.thread_id.clone()).await;
            for waiter in self.waiters.drain(..) {
                let result = match &outcome {
                    Ok(outcome) => Ok(outcome.clone()),
                    Err(error) => Err(ThreadsError::Execution(error.to_string())),
                };
                deliver(waiter, result);
            }
        }
        self.idle_deadline = (matches!(&self.harness, Harness::Ready { .. })
            && self.running.is_none())
        .then(|| Instant::now() + self.settings.idle_timeout);
    }

    fn drop_session(&mut self) {
        let had = !matches!(self.harness, Harness::Closed)
            || !self.options.is_empty()
            || !self.slash_commands.is_empty();
        self.clear_session();
        if had {
            self.emit_live(Some(Vec::new()), Some(Vec::new()));
        }
    }

    async fn handle_event(&mut self, event: HarnessEvent) {
        match event {
            HarnessEvent::Delta { entry, kind, chunk } => self.on_delta(entry, kind, chunk).await,
            HarnessEvent::Tool { entry, call } => self.durable(entry, EntryData::Tool(call)).await,
            HarnessEvent::Question(pending) => self.on_question(pending),
            HarnessEvent::Withdrawn(id) => {
                if self.questions.remove(&id).is_some() {
                    self.emit_live(None, None);
                }
            }
            HarnessEvent::Usage(_) => {}
            HarnessEvent::Options(options) => {
                self.options = options;
                self.emit_live(Some(self.options.clone()), None);
            }
            HarnessEvent::Commands(commands) => {
                self.slash_commands = commands;
                self.emit_live(None, Some(self.slash_commands.clone()));
            }
            HarnessEvent::Title(title) => self.on_title(&title).await,
            HarnessEvent::Compaction { entry, summary } => {
                self.durable(entry, EntryData::Compaction { summary }).await;
            }
            HarnessEvent::Error { entry, message } => {
                self.durable(entry, EntryData::Error { message }).await;
            }
            HarnessEvent::Notice { level, message } => {
                self.emit(Event::Notice { level, message });
            }
            HarnessEvent::TurnDone { end, usage } => {
                self.complete_turn(end, Some(&usage)).await;
                self.advance().await;
            }
            HarnessEvent::Exited { message } => self.harness_gone(message).await,
        }
    }

    async fn on_delta(&mut self, entry: EntryId, kind: DeltaKind, chunk: String) {
        if kind == DeltaKind::ToolOutput {
            return;
        }
        let same = self
            .block
            .as_ref()
            .is_some_and(|block| block.entry == entry && block.kind == kind);
        if !same {
            if let Err(error) = self.flush_block().await {
                return self.durable_failure(error).await;
            }
            self.block = Some(Block {
                entry,
                kind,
                text: String::new(),
                sent: 0,
            });
        }
        if let Some(block) = &mut self.block {
            block.text.push_str(&chunk);
        }
        self.stream_due
            .get_or_insert_with(|| Instant::now() + STREAM_INTERVAL);
    }

    async fn durable(&mut self, entry_id: EntryId, data: EntryData) {
        if let Err(error) = self.flush_block().await {
            return self.durable_failure(error).await;
        }
        match self.persist_entry(entry_id, data).await {
            Ok(entry) => self.emit(Event::EntryUpserted { entry }),
            Err(error) => self.durable_failure(error).await,
        }
    }

    async fn durable_failure(&mut self, error: StoreError) {
        self.drop_session();
        self.fail_running(format!("could not persist transcript: {error}"))
            .await;
        self.advance().await;
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn persist_entry(&mut self, entry_id: EntryId, data: EntryData) -> StoreResult<Entry> {
        let turn_id = self
            .running
            .as_ref()
            .map(|running| running.started.summary.id.clone());
        self.store
            .upsert_entry(self.thread_id.clone(), entry_id, turn_id, data)
            .await
    }

    async fn flush_block(&mut self) -> StoreResult<()> {
        self.flush_stream();
        self.stream_due = None;
        let Some(block) = self.block.take() else {
            return Ok(());
        };
        if block.text.is_empty() {
            return Ok(());
        }
        let data = match block.kind {
            DeltaKind::Text => {
                if let Some(running) = &mut self.running {
                    running.answer = Some(block.text.clone());
                }
                EntryData::Text { text: block.text }
            }
            DeltaKind::Thought => EntryData::Thought { text: block.text },
            DeltaKind::ToolOutput => return Ok(()),
        };
        let entry = self.persist_entry(block.entry, data).await?;
        self.emit(Event::EntryUpserted { entry });
        Ok(())
    }

    fn flush_stream(&mut self) {
        self.stream_due = None;
        let Some(block) = &mut self.block else {
            return;
        };
        if block.sent >= block.text.len() {
            return;
        }
        let chunk = block.text[block.sent..].to_owned();
        block.sent = block.text.len();
        let (entry_id, kind) = (block.entry.clone(), block.kind);
        let event = Event::StreamDelta {
            thread_id: self.thread_id.clone(),
            entry_id,
            kind,
            chunk,
        };
        self.emit(event);
    }

    fn on_question(&mut self, pending: PendingQuestion) {
        if self.cancel_deadline.is_some() {
            if pending.answer(QuestionAnswer::Cancel).is_err() {
                tracing::debug!("question withdrew while cancellation was pending");
            }
            return;
        }
        let Some(pending) = self.auto_answer(pending) else {
            return;
        };
        let question = pending.question().clone();
        self.questions.insert(question.id().clone(), pending);
        self.emit_live(None, None);
        let outcome = WaitOutcome::WaitingQuestion { question };
        for waiter in self.waiters.drain(..) {
            deliver(waiter, Ok(outcome.clone()));
        }
    }

    fn auto_answer_questions(&mut self) {
        let count = self.questions.len();
        for (_, pending) in std::mem::take(&mut self.questions) {
            if let Some(pending) = self.auto_answer(pending) {
                self.questions
                    .insert(pending.question().id().clone(), pending);
            }
        }
        if self.questions.len() < count {
            self.emit_live(None, None);
        }
    }

    /// Answers a permission question immediately when the thread allows it,
    /// returning the question back when it must stay pending.
    fn auto_answer(&self, pending: PendingQuestion) -> Option<PendingQuestion> {
        if self.permissions != PermissionPolicy::Allow {
            return Some(pending);
        }
        let Some(answer) = allow_once(pending.question()) else {
            return Some(pending);
        };
        match pending.answer(answer) {
            Ok(()) => None,
            Err(InvalidAnswer { pending, .. }) => Some(*pending),
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    async fn on_title(&mut self, title: &str) {
        if !title.is_empty()
            && self
                .store
                .set_title_if_empty(self.thread_id.clone(), title)
                .await
                .unwrap_or(false)
        {
            self.workspace_changed();
        }
    }

    fn live_state(&self) -> ThreadLiveState {
        if let Some((_, pending)) = self.questions.first_key_value() {
            let question = pending.question().clone();
            return ThreadLiveState::WaitingQuestion { question };
        }
        if self.running.is_some() {
            return ThreadLiveState::Working;
        }
        if matches!(self.last_turn, Some(TurnOutcome::Failed)) {
            return ThreadLiveState::Error;
        }
        ThreadLiveState::Idle
    }

    fn emit_live(
        &mut self,
        available_options: Option<Vec<HarnessOption>>,
        commands: Option<Vec<SlashCommand>>,
    ) {
        let state = self.live_state();
        let status = state.status();
        if status != self.status {
            self.status = status;
            let _previous = self.status_tx.send_replace(status);
            if self.workspace.send(Event::ThreadsChanged).is_err() {
                tracing::trace!("workspace event dropped: no subscribers");
            }
        }
        let event = Event::ThreadLive {
            thread_id: self.thread_id.clone(),
            state,
            available_options,
            commands,
        };
        self.emit(event);
    }

    fn emit_turn(&self, turn: TurnSummary) {
        self.emit(Event::TurnUpserted(turn));
    }

    fn emit(&self, event: Event) {
        if self.events.send(event).is_err() {
            tracing::trace!(thread = %self.thread_id, "no thread subscribers");
        }
    }

    fn workspace_changed(&self) {
        if self.workspace.send(Event::ThreadsChanged).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }
}
async fn prepare_input(
    store: Store,
    thread_id: ThreadId,
    prompt: Prompt,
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
    })
}

async fn seed(
    store: &Store,
    bots: &Bots,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> Result<Option<String>, String> {
    let mut parts = Vec::new();
    if let Some(briefing) = bots
        .seed(thread_id)
        .await
        .map_err(|error| error.to_string())?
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

fn allow_once(question: &Question) -> Option<QuestionAnswer> {
    let Question::Permission { options, .. } = question else {
        return None;
    };
    options
        .iter()
        .find(|option| option.kind == PermissionKind::AllowOnce)
        .map(|option| QuestionAnswer::Permission {
            option_id: option.id.clone(),
        })
}
fn busy_conflict() -> ThreadsError {
    ThreadsError::Conflict("thread is active or has queued turns".to_owned())
}
fn deliver<T>(sender: oneshot::Sender<T>, value: T) {
    if sender.send(value).is_err() {
        tracing::trace!("requester went away before receiving its reply");
    }
}

async fn require_directory(path: &Path) -> Result<(), RpcError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| crate::files::path_error("accessing", path, &error))?;
    if !metadata.is_dir() {
        return Err(RpcError::invalid_input(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(())
}
