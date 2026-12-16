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
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::Instant,
};
use viz_acp::{
    Attachment, Error as AcpError, Events, HarnessConfig, HarnessEvent, InvalidAnswer,
    PendingQuestion, PromptInput, Session, SessionSetup, TurnEnd,
};
use viz_protocol::{
    DeltaKind, Entry, EntryCursor, EntryData, EntryId, Event, HarnessOption, NoticeLevel, Patch,
    PermissionKind, PermissionPolicy, Prompt, Question, QuestionAnswer, RequestId, SlashCommand,
    ThreadDetail, ThreadId, ThreadLiveState, TurnId, TurnOrigin, TurnOutcome, TurnStatus,
    TurnSummary, Usage, WaitOutcome,
};

use crate::store::{
    EntryPage, MAX_PAGE_SIZE, NewThread, StartedTurn, Store, StoreError, StoredThread, ThreadPatch,
    TurnCompletion,
};

const COMMAND_CAPACITY: usize = 64;
const EVENT_CAPACITY: usize = 512;
const WORKSPACE_CAPACITY: usize = 256;
const STREAM_INTERVAL: Duration = Duration::from_millis(50);
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(5);
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Something that lives for as long as a running turn, such as a Discord
/// typing indicator.
pub trait TypingGuard: Send + Sync {}

/// Creates the per-turn side effect for a turn with a Discord reply target.
pub trait TurnTyping: Send + Sync {
    fn guard(&self, thread: &ThreadId, reply_to: &str) -> Option<Box<dyn TypingGuard>>;
}

/// Supplies the bot briefing for a fresh session of a bot home thread.
pub trait BotSeed: Send + Sync {
    #[expect(
        clippy::type_complexity,
        reason = "one boxed future keeps the hook object-safe"
    )]
    fn briefing(
        &self,
        thread: ThreadId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + '_>>;
}

#[derive(Debug, Clone)]
pub struct ThreadsConfig {
    pub harnesses: BTreeMap<String, HarnessConfig>,
    pub default_harness: Option<String>,
    pub bot_permissions: BTreeMap<String, PermissionPolicy>,
    pub finished: Option<mpsc::UnboundedSender<TurnFinished>>,
    pub idle_timeout: Duration,
    pub cancel_grace: Duration,
}

/// Hooks installed after construction so bots can own them without Threads
/// owning bots. Both are set once at startup.
#[derive(Default)]
pub struct Hooks {
    typing: std::sync::RwLock<Option<Arc<dyn TurnTyping>>>,
    bot_seed: std::sync::RwLock<Option<Arc<dyn BotSeed>>>,
}

impl Hooks {
    fn typing(&self) -> Option<Arc<dyn TurnTyping>> {
        self.typing.read().ok().and_then(|typing| typing.clone())
    }

    fn bot_seed(&self) -> Option<Arc<dyn BotSeed>> {
        self.bot_seed.read().ok().and_then(|seed| seed.clone())
    }
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("typing", &self.typing().is_some())
            .field("bot_seed", &self.bot_seed().is_some())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct TurnInput {
    pub prompt: Prompt,
    pub origin: TurnOrigin,
    pub reply_to: Option<String>,
}

struct AnswerRequest {
    request_id: RequestId,
    answer: QuestionAnswer,
}
#[derive(Debug, Clone)]
pub struct TurnFinished {
    pub thread_id: ThreadId,
    pub turn: TurnSummary,
    pub reply_to: Option<String>,
    pub answer: Option<String>,
    pub outcome: TurnOutcome,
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
    hooks: Arc<Hooks>,
}

impl Threads {
    #[must_use]
    pub fn new(store: Store, config: ThreadsConfig) -> Self {
        let (workspace, _) = broadcast::channel(WORKSPACE_CAPACITY);
        let (registry, requests) = mpsc::channel(COMMAND_CAPACITY);
        let settings = Arc::new(config);
        let hooks = Arc::new(Hooks::default());
        let manager = Registry {
            store: store.clone(),
            settings: Arc::clone(&settings),
            hooks: Arc::clone(&hooks),
            workspace: workspace.clone(),
            actors: HashMap::new(),
        };
        tokio::spawn(manager.run(requests));
        Self {
            store,
            registry,
            workspace,
            settings,
            hooks,
        }
    }

    /// Installs the bot-owned typing and briefing hooks.
    pub fn set_hooks(
        &self,
        typing: Option<Arc<dyn TurnTyping>>,
        bot_seed: Option<Arc<dyn BotSeed>>,
    ) {
        if let Ok(mut slot) = self.hooks.typing.write() {
            *slot = typing;
        }
        if let Ok(mut slot) = self.hooks.bot_seed.write() {
            *slot = bot_seed;
        }
    }

    pub async fn launch(
        &self,
        mut thread: NewThread,
        prompt: Option<TurnInput>,
    ) -> ThreadResult<StoredThread> {
        if thread.permissions.is_none() {
            let bot = thread
                .bot
                .as_ref()
                .and_then(|bot| self.settings.bot_permissions.get(bot));
            let harness = thread
                .harness
                .as_deref()
                .or(self.settings.default_harness.as_deref());
            let fleet = harness.and_then(|id| self.settings.harnesses.get(id));
            let fallback = fleet.map(|config| config.permissions);
            thread.permissions = Some(bot.copied().or(fallback).unwrap_or_default());
        }
        let stored = self.store.create_thread(thread).await?;
        self.emit_workspace(Event::ThreadsChanged);
        if let Some(input) = prompt {
            self.send(stored.summary.id.clone(), input).await?;
        }
        Ok(stored)
    }

    pub async fn send(&self, thread_id: ThreadId, input: TurnInput) -> ThreadResult<TurnSummary> {
        self.command(thread_id, |reply| Command::Send { input, reply })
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
            request: AnswerRequest { request_id, answer },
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

    pub async fn subscribe(&self, thread_id: ThreadId) -> ThreadResult<Subscription> {
        self.command(thread_id, Command::Observe).await
    }

    pub async fn detail(&self, thread_id: ThreadId) -> ThreadResult<ThreadDetail> {
        Ok(self.subscribe(thread_id).await?.detail)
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

    pub async fn drain_all(&self) -> ThreadResult<()> {
        for thread_id in self.store.queued_threads().await? {
            self.send_command(thread_id, Command::Drain).await?;
        }
        Ok(())
    }

    #[must_use]
    pub fn workspace_events(&self) -> broadcast::Receiver<Event> {
        self.workspace.subscribe()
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

    async fn send_command(&self, thread_id: ThreadId, command: Command) -> ThreadResult<()> {
        self.handle(thread_id)
            .await?
            .send(command)
            .await
            .map_err(|_closed| ThreadsError::Closed)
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

    fn emit_workspace(&self, event: Event) {
        if self.workspace.send(event).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }
}

enum RegistryMessage {
    Handle {
        thread_id: ThreadId,
        reply: oneshot::Sender<StoreResult<mpsc::Sender<Command>>>,
    },
    Remove(ThreadId),
}

struct Registry {
    store: Store,
    settings: Arc<ThreadsConfig>,
    hooks: Arc<Hooks>,
    workspace: broadcast::Sender<Event>,
    actors: HashMap<ThreadId, mpsc::Sender<Command>>,
}
impl Registry {
    async fn run(mut self, mut requests: mpsc::Receiver<RegistryMessage>) {
        while let Some(message) = requests.recv().await {
            match message {
                RegistryMessage::Handle { thread_id, reply } => {
                    deliver(reply, self.handle(thread_id).await);
                }
                RegistryMessage::Remove(thread_id) => {
                    self.actors.remove(&thread_id);
                }
            }
        }
    }

    async fn handle(&mut self, thread_id: ThreadId) -> StoreResult<mpsc::Sender<Command>> {
        self.actors.retain(|_, commands| !commands.is_closed());
        if let Some(commands) = self.actors.get(&thread_id) {
            return Ok(commands.clone());
        }
        let Some(stored) = self.store.get_thread(thread_id.clone()).await? else {
            return Err(StoreError::NoThread(thread_id));
        };
        let (commands, command_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let actor = Actor {
            thread_id: thread_id.clone(),
            store: self.store.clone(),
            settings: Arc::clone(&self.settings),
            hooks: Arc::clone(&self.hooks),
            workspace: self.workspace.clone(),
            commands: command_rx,
            events,
            harness: Harness::Closed,
            running: None,
            questions: BTreeMap::new(),
            waiters: Vec::new(),
            block: None,
            stream_due: None,
            cancel_deadline: None,
            idle_deadline: None,
            last_turn: None,
            permissions: stored.permissions,
            options: Vec::new(),
            slash_commands: Vec::new(),
            halted: None,
            shutdown: false,
        };
        tokio::spawn(actor.run());
        self.actors.insert(thread_id, commands.clone());
        Ok(commands)
    }
}
enum Command {
    Send {
        input: TurnInput,
        reply: Reply<TurnSummary>,
    },
    Stop(Reply<()>),
    CancelQueued {
        turn_id: TurnId,
        reply: Reply<TurnSummary>,
    },
    Answer {
        request: AnswerRequest,
        reply: Reply<()>,
    },
    Wait(Reply<WaitOutcome>),
    Observe(Reply<Subscription>),
    Drain,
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
type OpenFuture = Pin<Box<dyn Future<Output = Result<(Session, Events), String>> + Send + Sync>>;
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
    typing: Option<Box<dyn TypingGuard>>,
    input: Option<PromptInput>,
    retried: bool,
}
struct Block {
    entry: EntryId,
    kind: DeltaKind,
    text: String,
    sent: usize,
}
enum Wake {
    Command(Option<Command>),
    Opened(Result<(Session, Events), String>),
    Event(Option<HarnessEvent>),
    Timer,
}
enum PromptResult {
    Accepted,
    Reopen,
    Failed,
}
struct Actor {
    thread_id: ThreadId,
    store: Store,
    settings: Arc<ThreadsConfig>,
    hooks: Arc<Hooks>,
    workspace: broadcast::Sender<Event>,
    commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    harness: Harness,
    running: Option<Running>,
    questions: BTreeMap<RequestId, PendingQuestion>,
    waiters: Vec<Reply<WaitOutcome>>,
    block: Option<Block>,
    stream_due: Option<Instant>,
    cancel_deadline: Option<Instant>,
    idle_deadline: Option<Instant>,
    last_turn: Option<TurnOutcome>,
    permissions: PermissionPolicy,
    options: Vec<HarnessOption>,
    slash_commands: Vec<SlashCommand>,
    halted: Option<String>,
    shutdown: bool,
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
                    harness, commands, ..
                } = &mut self;
                let timer = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now));
                match harness {
                    Harness::Opening(future) => tokio::select! {
                        command = commands.recv() => Wake::Command(command),
                        opened = future.as_mut() => Wake::Opened(opened),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                    Harness::Ready { events, .. } => tokio::select! {
                        command = commands.recv() => Wake::Command(command),
                        event = events.recv() => Wake::Event(event),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                    Harness::Closed => tokio::select! {
                        command = commands.recv() => Wake::Command(command),
                        () = timer, if deadline.is_some() => Wake::Timer,
                    },
                }
            };
            match wake {
                Wake::Command(None) => break,
                Wake::Command(Some(command)) => {
                    self.handle_command(command).await;
                    if self.shutdown {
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

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::Send { input, reply } => deliver(reply, self.on_send(input).await),
            Command::Stop(reply) => deliver(reply, self.on_stop().await),
            Command::CancelQueued { turn_id, reply } => deliver(reply, self.unqueue(turn_id).await),
            Command::Answer { request, reply } => deliver(reply, self.on_answer(request)),
            Command::Wait(reply) => self.on_wait(reply).await,
            Command::Observe(reply) => deliver(reply, self.on_observe().await),
            Command::Drain => self.advance().await,
            Command::Update { patch, reply } => deliver(reply, self.update(patch).await),
            Command::Move { cwd, repo, reply } => {
                deliver(reply, self.relocate(cwd, repo).await);
            }
            Command::Delete(reply) => {
                let result = self.on_delete().await;
                self.shutdown = result.is_ok();
                deliver(reply, result);
            }
        }
    }

    async fn on_send(&mut self, input: TurnInput) -> ThreadResult<TurnSummary> {
        if let Some(reason) = &self.halted {
            return Err(ThreadsError::Execution(reason.clone()));
        }
        let id = self.thread_id.clone();
        let queued = self
            .store
            .enqueue_turn(id, input.prompt, input.origin, input.reply_to.as_deref())
            .await?;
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
        if self.running.is_none() {
            self.advance().await;
        }
        Ok(cancelled)
    }

    fn on_answer(&mut self, request: AnswerRequest) -> ThreadResult<()> {
        let AnswerRequest { request_id, answer } = request;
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
        let id = self.thread_id.clone();
        match self.store.has_queued_turns(id.clone()).await {
            Ok(true) => {
                self.waiters.push(reply);
                self.advance().await;
            }
            Ok(false) => {
                let outcome = self.store.last_outcome(id).await;
                deliver(reply, outcome.map_err(ThreadsError::from));
            }
            Err(error) => deliver(reply, Err(error.into())),
        }
    }

    async fn on_observe(&self) -> ThreadResult<Subscription> {
        let events = self.events.subscribe();
        let id = self.thread_id.clone();
        let Some(stored) = self.store.get_thread(id.clone()).await? else {
            return Err(StoreError::NoThread(id).into());
        };
        let mut running_turn = None;
        let mut queued_turns = Vec::new();
        for turn in self.store.active_turns(id.clone()).await? {
            if turn.status == TurnStatus::Running {
                running_turn = Some(turn);
            } else {
                queued_turns.push(turn);
            }
        }
        let page = self
            .store
            .read_entries(id, EntryCursor::Latest, MAX_PAGE_SIZE)
            .await?;
        let pending_question = self
            .questions
            .values()
            .next()
            .map(|pending| pending.question().clone());
        let detail = ThreadDetail {
            summary: stored.summary,
            options: stored.options,
            permissions: stored.permissions,
            available_options: self.options.clone(),
            commands: self.slash_commands.clone(),
            pending_question,
            running_turn,
            queued_turns,
        };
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
        let current = self.thread().await?;
        let changed = patch_affects_session(&current, &patch);
        if changed && self.busy().await? {
            return Err(busy_conflict());
        }
        let id = self.thread_id.clone();
        let updated = self.store.update_thread(id, patch).await?;
        if changed {
            self.drop_session();
        }
        self.permissions = updated.permissions;
        if self.permissions == PermissionPolicy::Allow && !self.questions.is_empty() {
            self.auto_answer_questions();
        }
        self.workspace_changed();
        Ok(updated)
    }

    async fn relocate(&mut self, cwd: String, repo: String) -> ThreadResult<StoredThread> {
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let current = self.thread().await?;
        let id = self.thread_id.clone();
        let updated = self.store.move_thread(id, &cwd, &repo).await?;
        if updated.summary.cwd != current.summary.cwd || updated.session_id != current.session_id {
            self.drop_session();
        }
        self.workspace_changed();
        Ok(updated)
    }

    async fn on_delete(&self) -> ThreadResult<bool> {
        if self.busy().await? {
            return Err(busy_conflict());
        }
        let deleted = self.store.delete_thread(self.thread_id.clone()).await?;
        if deleted {
            self.emit_workspace(Event::ThreadDeleted {
                id: self.thread_id.clone(),
            });
        }
        Ok(deleted)
    }

    async fn busy(&self) -> StoreResult<bool> {
        if self.running.is_some() {
            return Ok(true);
        }
        self.store.has_pending_turns(self.thread_id.clone()).await
    }

    async fn thread(&self) -> StoreResult<StoredThread> {
        let id = self.thread_id.clone();
        let stored = self.store.get_thread(id.clone()).await?;
        stored.ok_or_else(|| StoreError::NoThread(id))
    }

    async fn advance(&mut self) {
        if self.halted.is_some() || self.running.is_some() {
            return;
        }
        loop {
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
        let typing = started.reply_to.as_deref().and_then(|reply_to| {
            self.hooks
                .typing()
                .and_then(|typing| typing.guard(&self.thread_id, reply_to))
        });
        self.running = Some(Running {
            started: started.clone(),
            answer: None,
            typing,
            input: None,
            retried: false,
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
        if let Err(message) = self.prepare_input().await {
            self.fail_running(message).await;
            return false;
        }
        if matches!(&self.harness, Harness::Ready { .. }) {
            match self.submit_prompt().await {
                PromptResult::Accepted => return true,
                PromptResult::Failed => return false,
                PromptResult::Reopen => {}
            }
        } else if !matches!(&self.harness, Harness::Closed) {
            return true;
        }
        if let Err(message) = self.start_opening().await {
            self.fail_running(message).await;
            return false;
        }
        true
    }

    async fn prepare_input(&mut self) -> Result<(), String> {
        let Some(running) = &self.running else {
            return Err("no running turn".to_owned());
        };
        if running.input.is_some() {
            return Ok(());
        }
        let prompt = running.started.summary.prompt.clone();
        let id = self.thread_id.clone();
        let contents = self
            .store
            .attachments(id, &prompt.attachments)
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
        if let Some(running) = &mut self.running {
            running.input = Some(PromptInput {
                text: prompt.text,
                attachments,
            });
        }
        Ok(())
    }

    async fn start_opening(&mut self) -> Result<(), String> {
        let turn_id = self
            .running
            .as_ref()
            .map(|running| running.started.summary.id.clone())
            .ok_or_else(|| "no running turn".to_owned())?;
        let stored = self.thread().await.map_err(|error| error.to_string())?;
        let harness_id = stored
            .summary
            .harness
            .clone()
            .or_else(|| self.settings.default_harness.clone());
        let harness_id = harness_id.ok_or_else(|| "thread has no harness configured".to_owned())?;
        let config = self.settings.harnesses.get(&harness_id).cloned();
        let config = config.ok_or_else(|| format!("unknown harness {harness_id:?}"))?;
        let seed = self.seed(&turn_id).await?;
        let setup = SessionSetup {
            cwd: PathBuf::from(&stored.summary.cwd),
            resume: stored.session_id.clone(),
            seed,
            model: stored.summary.model.clone(),
            options: stored.options.clone(),
            tools: None,
        };
        let future = Box::pin(async move {
            match tokio::time::timeout(OPEN_TIMEOUT, Session::open(&config, setup)).await {
                Ok(Ok(opened)) => Ok(opened),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_elapsed) => Err(format!("opening harness {harness_id:?} timed out")),
            }
        });
        self.harness = Harness::Opening(future);
        Ok(())
    }

    /// Seed for a fresh session: the bot briefing followed by conversation
    /// history, both omitted when empty.
    async fn seed(&self, turn_id: &TurnId) -> Result<Option<String>, String> {
        let mut parts = Vec::new();
        if let Some(source) = self.hooks.bot_seed()
            && let Some(seed) = source.briefing(self.thread_id.clone()).await?
        {
            parts.push(seed);
        }
        let history = self
            .store
            .transcript_seed(self.thread_id.clone(), Some(turn_id))
            .await
            .map_err(|error| error.to_string())?;
        if let Some(history) = history {
            parts.push(history);
        }
        Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
    }

    async fn submit_prompt(&mut self) -> PromptResult {
        let Some(input) = self
            .running
            .as_ref()
            .and_then(|running| running.input.clone())
        else {
            self.fail_running("prompt input was not prepared".to_owned())
                .await;
            return PromptResult::Failed;
        };
        let retried = self.running.as_ref().is_some_and(|running| running.retried);
        let (result, session_id) = match &mut self.harness {
            Harness::Ready { session, .. } => {
                (session.prompt(input), Some(session.id().to_owned()))
            }
            Harness::Opening(_) | Harness::Closed => (Err(AcpError::Exited), None),
        };
        match result {
            Ok(()) => {
                if let Some(session_id) = session_id {
                    let id = self.thread_id.clone();
                    let _persisted = self.store.set_session_id(id, session_id).await;
                    self.workspace_changed();
                }
                PromptResult::Accepted
            }
            Err(AcpError::Exited) if !retried => {
                self.drop_session();
                if let Some(running) = &mut self.running {
                    running.retried = true;
                }
                PromptResult::Reopen
            }
            Err(error) => {
                self.fail_running(error.to_string()).await;
                PromptResult::Failed
            }
        }
    }

    async fn handle_opened(&mut self, result: Result<(Session, Events), String>) {
        let (session, events) = match result {
            Ok(opened) => opened,
            Err(message) => {
                self.harness = Harness::Closed;
                self.fail_running(message).await;
                return self.advance().await;
            }
        };
        self.harness = Harness::Ready { session, events };
        match self.submit_prompt().await {
            PromptResult::Accepted => {}
            PromptResult::Reopen => {
                if let Err(message) = self.start_opening().await {
                    self.fail_running(message).await;
                    self.advance().await;
                }
            }
            PromptResult::Failed => self.advance().await,
        }
    }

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
            ..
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
                if let Some(hook) = &self.settings.finished {
                    let outcome = summary.status.outcome().unwrap_or(TurnOutcome::Completed);
                    let notification = TurnFinished {
                        thread_id: self.thread_id.clone(),
                        turn: summary,
                        reply_to: started.reply_to,
                        answer,
                        outcome,
                    };
                    let _sent = hook.send(notification);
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

    async fn persist_entry(&self, entry_id: EntryId, data: EntryData) -> StoreResult<Entry> {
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

    async fn on_title(&self, title: &str) {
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
        &self,
        available_options: Option<Vec<HarnessOption>>,
        commands: Option<Vec<SlashCommand>>,
    ) {
        let event = Event::ThreadLive {
            thread_id: self.thread_id.clone(),
            state: self.live_state(),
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
        self.emit_workspace(Event::ThreadsChanged);
    }

    fn emit_workspace(&self, event: Event) {
        if self.workspace.send(event).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }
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
fn patch_affects_session(current: &StoredThread, patch: &ThreadPatch) -> bool {
    apply_patch(current.summary.harness.clone(), patch.harness.clone()) != current.summary.harness
        || apply_patch(current.summary.model.clone(), patch.model.clone()) != current.summary.model
        || patch
            .options
            .as_ref()
            .is_some_and(|options| options != &current.options)
        || apply_patch(current.session_id.clone(), patch.session_id.clone()) != current.session_id
}
fn apply_patch<T>(current: Option<T>, patch: Patch<T>) -> Option<T> {
    match patch {
        Patch::Unchanged => current,
        Patch::Clear => None,
        Patch::Set(value) => Some(value),
    }
}
fn deliver<T>(sender: oneshot::Sender<T>, value: T) {
    if sender.send(value).is_err() {
        tracing::trace!("requester went away before receiving its reply");
    }
}
