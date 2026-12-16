//! Subagent delegation: spawn, inspect, message, wait for, answer, and cancel
//! child threads locally or on peer environments.
//!
//! Spawns for the same parent are serialized by one in-memory coordinator
//! task. Remote bot-home children are followed by in-memory `thread.wait`
//! tasks: if the daemon restarts these waits are gone, and the user retries.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_config::{Component, Endpoint, Environment};
use viz_protocol::{
    AttachmentInput, ChildSummary, Prompt, QuestionAnswer, Request, RequestId, Response, RpcError,
    ThreadId, ThreadRef, TurnOrigin, TurnOutcome, TurnSummary, WaitOutcome, WorktreeMode,
};
use viz_rpc::Client;

use crate::{
    bots::Bots,
    store::{ChildLink, NewThread, Store, StoreError, StoredThread},
    threads::{ChildFinished, Threads, ThreadsError, TurnInput},
    worktrees::{Error as WorktreesError, ManagedWorktrees},
};

const SPAWN_QUEUE_CAPACITY: usize = 64;
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_WATCHERS: usize = 64;
const QUESTION_WATCH_INTERVAL: Duration = Duration::from_millis(500);
const SUMMARY_WAIT_TIMEOUT_MS: u64 = 1_000;

/// Failure from one agent delegation operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Endpoint(#[from] viz_config::ResolveEndpointError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Threads(#[from] ThreadsError),
    #[error(transparent)]
    Worktrees(#[from] WorktreesError),
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Internal(String),
}

impl Error {
    fn peer(env: &str, error: viz_rpc::Error) -> Self {
        match error {
            viz_rpc::Error::Rpc(error) => Self::Rpc(error),
            error @ (viz_rpc::Error::Connect { .. }
            | viz_rpc::Error::Refused(_)
            | viz_rpc::Error::Protocol(_)
            | viz_rpc::Error::Closed(_)
            | viz_rpc::Error::Full(_)
            | viz_rpc::Error::Io(_)) => {
                Self::Unavailable(format!("environment {env} is unreachable: {error}"))
            }
        }
    }
}

/// Validated domain input for spawning one child subagent.
#[derive(Debug, Clone)]
pub struct Spawn {
    pub parent_id: ThreadId,
    pub prompt: String,
    pub title: Option<String>,
    pub env: Option<String>,
    pub worktree: WorktreeMode,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub dedup_key: Option<String>,
}

/// One resolved child reference and its optional parent link.
struct Resolved {
    env: String,
    child: ThreadRef,
    link: Option<ChildLink>,
}

struct SpawnCall {
    spawn: Spawn,
    reply: oneshot::Sender<Result<ChildSummary, Error>>,
}

enum SpawnMessage {
    Call(SpawnCall),
    Done(ThreadId),
}

/// Shared handle for subagent links, peer delegation, and spawn ordering.
#[derive(Debug, Clone)]
pub struct Agents {
    store: Store,
    threads: Threads,
    bots: Bots,
    environment: String,
    endpoints: Arc<BTreeMap<String, Endpoint>>,
    worktrees: ManagedWorktrees,
    spawns: mpsc::Sender<SpawnMessage>,
    tasks: TaskTracker,
    cancel: CancellationToken,
    watch_permits: Arc<Semaphore>,
}

impl Agents {
    /// Loads configured peer endpoints and starts the spawn coordinator.
    ///
    /// # Errors
    /// Returns [`Error`] when `[environments]` cannot be loaded or resolved.
    #[expect(
        clippy::too_many_arguments,
        reason = "the delegation service wires the server-owned store, threads, bots, and task handles"
    )]
    pub fn new(
        store: Store,
        threads: Threads,
        bots: Bots,
        environment: &str,
        config: Option<&std::path::Path>,
        worktrees: ManagedWorktrees,
        cancel: CancellationToken,
        tasks: TaskTracker,
    ) -> Result<Self, Error> {
        let configured: BTreeMap<String, Environment> = Component::Environments.load(config)?;
        let mut endpoints = BTreeMap::new();
        for name in configured.keys() {
            endpoints.insert(name.clone(), Endpoint::resolve(Some(name), config)?);
        }
        let (spawns, calls) = mpsc::channel(SPAWN_QUEUE_CAPACITY);
        let agents = Self {
            store,
            threads,
            bots,
            environment: environment.to_owned(),
            endpoints: Arc::new(endpoints),
            worktrees,
            spawns,
            tasks,
            cancel,
            watch_permits: Arc::new(Semaphore::new(PEER_WATCHERS)),
        };
        let coordinator = Spawner {
            agents: agents.clone(),
            busy: HashSet::new(),
            waiting: VecDeque::new(),
        };
        let _task = agents.tasks.spawn(coordinator.run(calls));
        Ok(agents)
    }

    /// Spawns a child subagent, or returns the existing one for a repeated
    /// dedup key.
    ///
    /// # Errors
    /// Returns [`Error`] when the parent is missing, input is invalid, the
    /// target environment is unknown or offline, or thread creation fails.
    pub async fn spawn(&self, spawn: Spawn) -> Result<ChildSummary, Error> {
        let (reply, result) = oneshot::channel();
        self.spawns
            .send(SpawnMessage::Call(SpawnCall { spawn, reply }))
            .await
            .map_err(|_closed| Error::Unavailable("subagent spawner stopped".to_owned()))?;
        result
            .await
            .map_err(|_closed| Error::Unavailable("subagent spawner stopped".to_owned()))?
    }

    /// Lists a parent's children with live summaries from their environments.
    ///
    /// # Errors
    /// Returns [`Error`] when the parent is missing or a child cannot be read.
    pub async fn list(&self, parent_id: ThreadId) -> Result<Vec<ChildSummary>, Error> {
        self.store
            .get_thread(parent_id.clone())
            .await?
            .ok_or_else(|| Error::NotFound(format!("no thread {parent_id}")))?;
        let links = self.store.list_children(parent_id).await?;
        let mut children = Vec::with_capacity(links.len());
        for link in links {
            children.push(self.link_summary(link).await?);
        }
        Ok(children)
    }

    /// Shows one child's live status and last result.
    ///
    /// # Errors
    /// Returns [`Error`] when the child does not exist or its environment is
    /// unavailable.
    pub async fn show(&self, child: ThreadRef) -> Result<ChildSummary, Error> {
        let resolved = self.resolve(child).await?;
        if let Some(link) = resolved.link {
            return self.link_summary(link).await;
        }
        if self.is_local(&resolved.env) {
            self.local_summary(None, resolved.child.thread_id, None)
                .await
        } else {
            self.remote_summary(&resolved.env, resolved.child, None, None)
                .await
        }
    }

    /// Sends a follow-up prompt to a child.
    ///
    /// # Errors
    /// Returns [`Error`] when the child or environment is unavailable or the
    /// prompt cannot be stored.
    pub async fn send(
        &self,
        child: ThreadRef,
        text: String,
        attachments: Vec<AttachmentInput>,
    ) -> Result<TurnSummary, Error> {
        if text.trim().is_empty() {
            return Err(Error::InvalidInput(
                "subagent prompt must not be empty".to_owned(),
            ));
        }
        let resolved = self.resolve(child).await?;
        if self.is_local(&resolved.env) {
            let thread_id = resolved.child.thread_id;
            self.store
                .get_thread(thread_id.clone())
                .await?
                .ok_or_else(|| Error::NotFound(format!("no thread {thread_id}")))?;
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
                origin: TurnOrigin::Agent,
                reply_to: None,
            };
            Ok(self.threads.send(thread_id, input).await?)
        } else {
            let env = resolved.env;
            let client = self.connect_peer(&env).await?;
            let request = Request::ThreadSend {
                id: resolved.child.thread_id,
                text,
                attachments,
            };
            let response = self.call_peer(&client, &env, request).await?;
            let Response::Turn(turn) = response else {
                return Err(Error::Internal(format!(
                    "environment {env} returned unexpected response to thread.send: {response:?}"
                )));
            };
            if let Some(link) = resolved.link {
                self.watch(link.parent_id, link.child, link.title);
            }
            Ok(turn)
        }
    }

    /// Waits for a child to idle or raise a question.
    ///
    /// # Errors
    /// Returns [`Error`] when the child or its environment is unavailable.
    pub async fn wait(
        &self,
        child: ThreadRef,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, Error> {
        let resolved = self.resolve(child).await?;
        if self.is_local(&resolved.env) {
            return Ok(self.threads.wait(resolved.child.thread_id, timeout).await?);
        }
        let env = resolved.env;
        let client = self.connect_peer(&env).await?;
        let timeout_ms =
            timeout.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        let request = Request::ThreadWait {
            id: resolved.child.thread_id,
            timeout_ms,
        };
        let response = self.call_peer(&client, &env, request).await?;
        let Response::Wait { outcome } = response else {
            return Err(Error::Internal(format!(
                "environment {env} returned unexpected response to thread.wait: {response:?}"
            )));
        };
        Ok(outcome)
    }

    /// Answers a child's pending question on its environment.
    ///
    /// # Errors
    /// Returns [`Error`] when the question, child, or environment is
    /// unavailable or the answer is invalid.
    pub async fn answer(
        &self,
        child: ThreadRef,
        request_id: RequestId,
        answer: QuestionAnswer,
    ) -> Result<(), Error> {
        let resolved = self.resolve(child).await?;
        if self.is_local(&resolved.env) {
            self.threads
                .answer_question(resolved.child.thread_id, request_id, answer)
                .await?;
            return Ok(());
        }
        let env = resolved.env;
        let client = self.connect_peer(&env).await?;
        let request = Request::QuestionAnswer {
            thread_id: resolved.child.thread_id,
            request_id,
            answer,
        };
        let response = self.call_peer(&client, &env, request).await?;
        if !matches!(response, Response::Ok) {
            return Err(Error::Internal(format!(
                "environment {env} returned unexpected response to question.answer: {response:?}"
            )));
        }
        Ok(())
    }

    /// Cancels a child's running turn on its environment.
    ///
    /// # Errors
    /// Returns [`Error`] when the child or its environment is unavailable.
    pub async fn cancel(&self, child: ThreadRef) -> Result<(), Error> {
        let resolved = self.resolve(child).await?;
        if self.is_local(&resolved.env) {
            self.threads.stop(resolved.child.thread_id).await?;
            return Ok(());
        }
        let env = resolved.env;
        let client = self.connect_peer(&env).await?;
        let request = Request::ThreadStop {
            id: resolved.child.thread_id,
        };
        let response = self.call_peer(&client, &env, request).await?;
        if !matches!(response, Response::Ok) {
            return Err(Error::Internal(format!(
                "environment {env} returned unexpected response to thread.stop: {response:?}"
            )));
        }
        Ok(())
    }

    async fn spawn_serial(&self, spawn: Spawn) -> Result<ChildSummary, Error> {
        let Spawn {
            parent_id,
            prompt,
            title,
            env,
            worktree,
            harness,
            model,
            dedup_key: key,
        } = spawn;
        if prompt.trim().is_empty() {
            return Err(Error::InvalidInput(
                "subagent prompt must not be empty".to_owned(),
            ));
        }
        let parent = self
            .store
            .get_thread(parent_id.clone())
            .await?
            .ok_or_else(|| Error::NotFound(format!("no thread {parent_id}")))?;
        if let Some(key) = key.as_deref()
            && let Some(link) = self.store.find_child_by_key(parent_id.clone(), key).await?
        {
            return self.link_summary(link).await;
        }
        let title = subagent_title(title.as_deref(), &prompt);
        match env.as_deref() {
            None => {
                self.spawn_local(
                    parent, parent_id, prompt, title, harness, model, key, worktree,
                )
                .await
            }
            Some(env) if self.is_local(env) => {
                self.spawn_local(
                    parent, parent_id, prompt, title, harness, model, key, worktree,
                )
                .await
            }
            Some(_) if worktree == WorktreeMode::Isolated => Err(Error::Unavailable(
                "isolated worktrees are only supported for local subagents".to_owned(),
            )),
            Some(env) => {
                self.spawn_peer(env, &parent, parent_id, prompt, title, harness, model, key)
                    .await
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one spawn carries the validated parent, task, and agent selection"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "one local spawn creates the worktree, child thread, link, and initial turn"
    )]
    async fn spawn_local(
        &self,
        parent: StoredThread,
        parent_id: ThreadId,
        prompt: String,
        title: String,
        harness: Option<String>,
        model: Option<String>,
        dedup_key: Option<String>,
        worktree: WorktreeMode,
    ) -> Result<ChildSummary, Error> {
        let parent_ref = ThreadRef {
            env: self.environment.clone(),
            thread_id: parent_id.clone(),
        };
        let parent_cwd = parent.summary.cwd.clone();
        let mut thread = NewThread::new(parent.summary.cwd, parent.summary.repo);
        thread.title.clone_from(&title);
        thread.harness = harness;
        thread.model = model;
        thread.parent = Some(parent_ref);
        let created = match worktree {
            WorktreeMode::Inherit => None,
            WorktreeMode::Isolated => {
                let created = self
                    .worktrees
                    .create(&parent_cwd, thread.id.as_str())
                    .await?;
                let path = created.path.to_string_lossy().into_owned();
                thread.cwd.clone_from(&path);
                thread.repo = created.repository.to_string_lossy().into_owned();
                thread.worktree = Some(path);
                Some(created)
            }
        };
        let stored = match self.threads.launch(thread).await {
            Ok(stored) => stored,
            Err(error) => {
                if let Some(created) = &created {
                    created.discard().await;
                }
                return Err(error.into());
            }
        };
        let child_id = stored.summary.id;
        let child_ref = ThreadRef {
            env: self.environment.clone(),
            thread_id: child_id.clone(),
        };
        let link = match self
            .store
            .add_child(
                parent_id.clone(),
                child_ref.clone(),
                dedup_key.as_deref(),
                &title,
            )
            .await
        {
            Ok(link) if link.child == child_ref => link,
            Ok(existing) => {
                let _deleted = self.threads.delete_thread(child_id).await;
                if let Some(created) = &created {
                    created.discard().await;
                }
                return self.link_summary(existing).await;
            }
            Err(error) => {
                let _deleted = self.threads.delete_thread(child_id).await;
                if let Some(created) = &created {
                    created.discard().await;
                }
                return Err(error.into());
            }
        };
        let input = TurnInput {
            prompt: Prompt {
                text: prompt,
                attachments: Vec::new(),
            },
            origin: TurnOrigin::Agent,
            reply_to: None,
        };
        self.threads.send(child_id, input).await?;
        let parent_ref = ThreadRef {
            env: self.environment.clone(),
            thread_id: link.parent_id.clone(),
        };
        self.local_summary(Some(parent_ref), link.child.thread_id, Some(link.title))
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one spawn carries the validated parent, task, and agent selection"
    )]
    async fn spawn_peer(
        &self,
        env: &str,
        parent: &StoredThread,
        parent_id: ThreadId,
        prompt: String,
        title: String,
        harness: Option<String>,
        model: Option<String>,
        dedup_key: Option<String>,
    ) -> Result<ChildSummary, Error> {
        let parent_ref = ThreadRef {
            env: self.environment.clone(),
            thread_id: parent_id.clone(),
        };
        let request = Request::ThreadLaunch {
            cwd: parent.summary.cwd.clone(),
            parent: Some(parent_ref.clone()),
            title: Some(title.clone()),
            worktree_branch: None,
            harness,
            model,
            options: BTreeMap::new(),
            permissions: None,
            prompt: Some(prompt),
            attachments: Vec::new(),
        };
        let client = self.connect_peer(env).await?;
        let response = self.call_peer(&client, env, request).await?;
        let Response::Thread(detail) = response else {
            return Err(Error::Internal(format!(
                "environment {env} returned unexpected response to thread.launch: {response:?}"
            )));
        };
        let detail = *detail;
        let child_ref = ThreadRef {
            env: env.to_owned(),
            thread_id: detail.summary.id.clone(),
        };
        let link = self
            .store
            .add_child(parent_id, child_ref.clone(), dedup_key.as_deref(), &title)
            .await?;
        if link.child != child_ref {
            return self.link_summary(link).await;
        }
        self.watch(
            link.parent_id.clone(),
            link.child.clone(),
            link.title.clone(),
        );
        Ok(ChildSummary {
            parent: parent_ref,
            child: link.child,
            title: link.title,
            status: detail.summary.status,
            pending_question: detail.pending_question,
            last_answer: None,
            error: None,
        })
    }

    async fn resolve(&self, child: ThreadRef) -> Result<Resolved, Error> {
        let link = self.store.child_link(child.thread_id.clone()).await?;
        let (env, child) = if let Some(link) = &link {
            (link.child.env.clone(), link.child.clone())
        } else {
            let env = child.env.clone();
            (env, child)
        };
        Ok(Resolved { env, child, link })
    }

    async fn link_summary(&self, link: ChildLink) -> Result<ChildSummary, Error> {
        let parent = ThreadRef {
            env: self.environment.clone(),
            thread_id: link.parent_id,
        };
        if self.is_local(&link.child.env) {
            self.local_summary(Some(parent), link.child.thread_id, Some(link.title))
                .await
        } else {
            let env = link.child.env.clone();
            self.remote_summary(&env, link.child, Some(parent), Some(link.title))
                .await
        }
    }

    async fn local_summary(
        &self,
        parent: Option<ThreadRef>,
        thread_id: ThreadId,
        title: Option<String>,
    ) -> Result<ChildSummary, Error> {
        let detail = self.threads.detail(thread_id.clone()).await?;
        let (last_answer, error) = match self.store.last_outcome(thread_id.clone()).await? {
            WaitOutcome::Completed { answer, error, .. } => (answer, error),
            WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout => (None, None),
        };
        let parent = parent
            .or_else(|| detail.summary.parent.clone())
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id} is not a subagent")))?;
        Ok(ChildSummary {
            parent,
            child: ThreadRef {
                env: self.environment.clone(),
                thread_id,
            },
            title: summary_title(title, &detail.summary.title),
            status: detail.summary.status,
            pending_question: detail.pending_question,
            last_answer,
            error,
        })
    }

    async fn remote_summary(
        &self,
        env: &str,
        child: ThreadRef,
        parent: Option<ThreadRef>,
        title: Option<String>,
    ) -> Result<ChildSummary, Error> {
        let client = self.connect_peer(env).await?;
        let response = self
            .call_peer(
                &client,
                env,
                Request::ThreadGet {
                    id: child.thread_id.clone(),
                },
            )
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::Internal(format!(
                "environment {env} returned unexpected response to thread.get: {response:?}"
            )));
        };
        let detail = *detail;
        let (last_answer, error) = if detail.running_turn.is_none()
            && detail.pending_question.is_none()
            && detail.queued_turns.is_empty()
        {
            match self
                .call_peer(
                    &client,
                    env,
                    Request::ThreadWait {
                        id: child.thread_id.clone(),
                        timeout_ms: Some(SUMMARY_WAIT_TIMEOUT_MS),
                    },
                )
                .await
            {
                Ok(Response::Wait {
                    outcome: WaitOutcome::Completed { answer, error, .. },
                }) => (answer, error),
                Ok(_) | Err(_) => (None, None),
            }
        } else {
            (None, None)
        };
        let parent = parent
            .or_else(|| detail.summary.parent.clone())
            .ok_or_else(|| {
                Error::NotFound(format!("thread {} is not a subagent", child.thread_id))
            })?;
        Ok(ChildSummary {
            parent,
            child,
            title: summary_title(title, &detail.summary.title),
            status: detail.summary.status,
            pending_question: detail.pending_question,
            last_answer,
            error,
        })
    }

    fn is_local(&self, env: &str) -> bool {
        env == self.environment
    }

    async fn connect_peer(&self, env: &str) -> Result<Client, Error> {
        let endpoint = self
            .endpoints
            .get(env)
            .ok_or_else(|| Error::InvalidInput(format!("unknown environment {env}")))?;
        match tokio::time::timeout(PEER_CONNECT_TIMEOUT, Client::connect(endpoint)).await {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(error)) => Err(Error::peer(env, error)),
            Err(_elapsed) => Err(Error::Unavailable(format!(
                "environment {env} is unreachable: timed out"
            ))),
        }
    }

    async fn call_peer(
        &self,
        client: &Client,
        env: &str,
        request: Request,
    ) -> Result<Response, Error> {
        let response = tokio::select! {
            () = self.cancel.cancelled() => {
                return Err(Error::Unavailable("server is shutting down".to_owned()));
            }
            response = client.call(request) => response.map_err(|error| Error::peer(env, error))?,
        };
        Ok(response)
    }

    fn watch(&self, parent_id: ThreadId, child: ThreadRef, title: String) {
        if !self.bots.is_home(&parent_id) {
            return;
        }
        let Ok(permit) = Arc::clone(&self.watch_permits).try_acquire_owned() else {
            tracing::warn!(thread = %parent_id, "too many peer subagent waits; skipping wakeup watch");
            return;
        };
        let agents = self.clone();
        let _task = self.tasks.spawn(async move {
            let _permit = permit;
            agents.watch_child(parent_id, child, title).await;
        });
    }

    async fn watch_child(&self, parent_id: ThreadId, child: ThreadRef, title: String) {
        match self.follow_child(&child).await {
            Ok(Some((outcome, answer, error))) => {
                let finished = ChildFinished {
                    child,
                    title,
                    outcome,
                    answer,
                    error,
                };
                if let Err(error) = self
                    .threads
                    .record_task_result(parent_id.clone(), finished)
                    .await
                {
                    tracing::warn!(%error, thread = %parent_id, "recording subagent task result");
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, child = %child.thread_id, "following peer subagent");
            }
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "every non-wait peer response is an unexpected-response error"
    )]
    async fn follow_child(
        &self,
        child: &ThreadRef,
    ) -> Result<Option<(TurnOutcome, Option<String>, Option<String>)>, Error> {
        let client = tokio::select! {
            () = self.cancel.cancelled() => return Ok(None),
            client = self.connect_peer(&child.env) => client?,
        };
        loop {
            if self.cancel.is_cancelled() {
                return Ok(None);
            }
            let response = self
                .call_peer(
                    &client,
                    &child.env,
                    Request::ThreadWait {
                        id: child.thread_id.clone(),
                        timeout_ms: None,
                    },
                )
                .await?;
            match response {
                Response::Wait {
                    outcome:
                        WaitOutcome::Completed {
                            status,
                            answer,
                            error,
                        },
                } => return Ok(Some((status, answer, error))),
                Response::Wait {
                    outcome: WaitOutcome::WaitingQuestion { .. },
                } => {
                    tokio::select! {
                        () = self.cancel.cancelled() => return Ok(None),
                        () = tokio::time::sleep(QUESTION_WATCH_INTERVAL) => {}
                    }
                }
                Response::Wait {
                    outcome: WaitOutcome::Timeout,
                } => {}
                response => {
                    return Err(Error::Internal(format!(
                        "environment {} returned unexpected response to thread.wait: {response:?}",
                        child.env
                    )));
                }
            }
        }
    }
}

struct Spawner {
    agents: Agents,
    busy: HashSet<ThreadId>,
    waiting: VecDeque<SpawnCall>,
}

impl Spawner {
    async fn run(mut self, mut calls: mpsc::Receiver<SpawnMessage>) {
        loop {
            tokio::select! {
                () = self.agents.cancel.cancelled() => break,
                message = calls.recv() => match message {
                    Some(SpawnMessage::Call(call)) => self.enqueue(call),
                    Some(SpawnMessage::Done(parent_id)) => self.finish(&parent_id),
                    None => break,
                },
            }
        }
    }

    fn enqueue(&mut self, call: SpawnCall) {
        if self.busy.contains(&call.spawn.parent_id) {
            self.waiting.push_back(call);
            return;
        }
        self.start(call);
    }

    fn start(&mut self, call: SpawnCall) {
        self.busy.insert(call.spawn.parent_id.clone());
        let agents = self.agents.clone();
        let _task = self.agents.tasks.spawn(async move {
            let parent_id = call.spawn.parent_id.clone();
            let result = tokio::select! {
                () = agents.cancel.cancelled() => return,
                result = agents.spawn_serial(call.spawn) => result,
            };
            let _sent = call.reply.send(result);
            let _sent = agents.spawns.send(SpawnMessage::Done(parent_id)).await;
        });
    }

    fn finish(&mut self, parent_id: &ThreadId) {
        if let Some(index) = self
            .waiting
            .iter()
            .position(|call| call.spawn.parent_id == *parent_id)
        {
            if let Some(next) = self.waiting.remove(index) {
                self.start(next);
            }
        } else {
            self.busy.remove(parent_id);
        }
    }
}

fn subagent_title(title: Option<&str>, prompt: &str) -> String {
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        return title.to_owned();
    }
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Subagent");
    line.chars().take(80).collect()
}

fn summary_title(link_title: Option<String>, thread_title: &str) -> String {
    link_title
        .filter(|title| !title.trim().is_empty())
        .or_else(|| (!thread_title.trim().is_empty()).then(|| thread_title.to_owned()))
        .unwrap_or_else(|| "Subagent".to_owned())
}
