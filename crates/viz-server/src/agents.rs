//! Delegation and shared thread operations.
//!
//! A resolved destination selects local thread operations or an existing wire
//! request to a peer. SQLite and the parent actor own child links and keyed
//! admission; remote bot-home children are followed by in-memory
//! `thread.wait_turn` tasks, lost on daemon restart.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use sha2::{Digest as _, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;
use viz_config::{Component, Endpoint, Environment};
use viz_protocol::{
    AttachmentInput, ChildSummary, QuestionAnswer, Request, RequestId, Response, RpcError,
    ThreadId, ThreadRef, ThreadStatus, TurnId, TurnOrigin, TurnSummary, WaitOutcome, WorktreeMode,
};
use viz_rpc::Client;

use crate::{
    bots::Bots,
    store::{ChildLink, Store, StoredThread},
    threads::{ChildFinished, Launch, LaunchKind, Launched, SpawnAdmission, Threads},
};

const PEER_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_WATCHERS: usize = 64;

type Result<T> = std::result::Result<T, RpcError>;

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

enum Destination {
    Local,
    Peer(String),
}

struct Resolved {
    env: String,
    child_id: ThreadId,
    link: Option<ChildLink>,
}

struct SpawnReservation {
    threads: Threads,
    parent_id: ThreadId,
    key: Option<String>,
}

impl SpawnReservation {
    async fn release(mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        if let Err(error) = self
            .threads
            .release_spawn(self.parent_id.clone(), key)
            .await
        {
            tracing::warn!(%error, "releasing spawn reservation");
        }
    }
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let threads = self.threads.clone();
        let parent_id = self.parent_id.clone();
        tokio::spawn(async move {
            if let Err(error) = threads.release_spawn(parent_id, key).await {
                tracing::debug!(%error, "releasing cancelled spawn reservation");
            }
        });
    }
}

/// Shared handle for subagent links, destination routing, and thread ops.
#[derive(Debug, Clone)]
pub struct Agents {
    store: Store,
    threads: Threads,
    bots: Bots,
    environment: String,
    endpoints: Arc<BTreeMap<String, Endpoint>>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    watch_permits: Arc<Semaphore>,
}

impl Agents {
    /// Loads configured peer endpoints.
    ///
    /// # Errors
    /// Returns an error string when `[environments]` cannot be loaded or
    /// resolved.
    #[expect(
        clippy::too_many_arguments,
        reason = "the delegation service wires the server-owned store, threads, bots, and task handles"
    )]
    pub fn new(
        store: Store,
        threads: Threads,
        bots: Bots,
        environment: &str,
        config: Option<&Path>,
        cancel: CancellationToken,
        tasks: TaskTracker,
    ) -> std::result::Result<Self, String> {
        let configured: BTreeMap<String, Environment> = Component::Environments
            .load(config)
            .map_err(|error| format!("loading environments: {error}"))?;
        let mut endpoints = BTreeMap::new();
        for name in configured.keys() {
            endpoints.insert(
                name.clone(),
                Endpoint::resolve(Some(name), config).map_err(|error| error.to_string())?,
            );
        }
        Ok(Self {
            store,
            threads,
            bots,
            environment: environment.to_owned(),
            endpoints: Arc::new(endpoints),
            cancel,
            tasks,
            watch_permits: Arc::new(Semaphore::new(PEER_WATCHERS)),
        })
    }

    // ----- delegation operations -----

    /// Spawns a child subagent, or returns the existing one for a repeated
    /// dedup key.
    ///
    /// # Errors
    /// Returns an RPC error when input, the parent, target, or creation fails.
    pub async fn spawn(&self, spawn: Spawn) -> Result<ChildSummary> {
        if spawn.prompt.trim().is_empty() {
            return Err(RpcError::invalid_input("subagent prompt must not be empty"));
        }
        if let Some(key) = spawn.dedup_key.clone() {
            match self
                .threads
                .reserve_spawn(spawn.parent_id.clone(), key.clone())
                .await?
            {
                SpawnAdmission::Existing(link) => return self.link_summary(link).await,
                SpawnAdmission::Reserved => {
                    let reservation = SpawnReservation {
                        threads: self.threads.clone(),
                        parent_id: spawn.parent_id.clone(),
                        key: Some(key),
                    };
                    let result = self.spawn_ready(spawn).await;
                    reservation.release().await;
                    return result;
                }
            }
        }
        self.spawn_ready(spawn).await
    }

    async fn spawn_ready(&self, spawn: Spawn) -> Result<ChildSummary> {
        let parent = self
            .store
            .get_thread(spawn.parent_id.clone())
            .await?
            .ok_or_else(|| RpcError::not_found(format!("no thread {}", spawn.parent_id)))?;
        let destination = match spawn.env.as_deref() {
            None => Destination::Local,
            Some(env) => self.destination(env)?,
        };
        if matches!(destination, Destination::Peer(_)) && spawn.worktree == WorktreeMode::Isolated {
            return Err(RpcError::unavailable(
                "isolated worktrees are only supported for local subagents",
            ));
        }
        match destination {
            Destination::Local => self.spawn_local(parent, spawn).await,
            Destination::Peer(env) => self.spawn_peer(env, &parent, spawn).await,
        }
    }

    async fn spawn_local(&self, parent: StoredThread, spawn: Spawn) -> Result<ChildSummary> {
        let title = subagent_title(spawn.title.as_deref(), &spawn.prompt);
        let (child_id, turn_id) = spawn_ids(&spawn);
        let worktree_branch =
            (spawn.worktree == WorktreeMode::Isolated).then(|| child_id.as_str().to_owned());
        let launched = self
            .threads
            .launch_shared(Launch {
                thread_id: Some(child_id),
                turn_id: Some(turn_id),
                cwd: parent.summary.cwd,
                parent: Some(ThreadRef {
                    env: self.environment.clone(),
                    thread_id: spawn.parent_id,
                }),
                title,
                worktree_branch,
                harness: spawn.harness,
                model: spawn.model,
                options: BTreeMap::new(),
                permissions: None,
                prompt: Some(spawn.prompt),
                attachments: Vec::new(),
                kind: LaunchKind::Child,
                dedup_key: spawn.dedup_key,
            })
            .await?;
        let Launched::Child(link) = launched else {
            return Err(RpcError::internal(
                "child launch returned an ordinary thread",
            ));
        };
        self.link_summary(link).await
    }

    #[expect(clippy::significant_drop_tightening, reason = "peer launch")]
    async fn spawn_peer(
        &self,
        env: String,
        parent: &StoredThread,
        spawn: Spawn,
    ) -> Result<ChildSummary> {
        let title = subagent_title(spawn.title.as_deref(), &spawn.prompt);
        let (child_id, turn_id) = spawn_ids(&spawn);
        let watch = self.reserve_watch(&spawn.parent_id)?;
        let request = Request::ThreadLaunch {
            cwd: parent.summary.cwd.clone(),
            parent: Some(ThreadRef {
                env: self.environment.clone(),
                thread_id: spawn.parent_id.clone(),
            }),
            thread_id: Some(child_id.clone()),
            turn_id: Some(turn_id.clone()),
            title: Some(title.clone()),
            worktree_branch: None,
            harness: spawn.harness,
            model: spawn.model,
            options: BTreeMap::new(),
            permissions: None,
            prompt: Some(spawn.prompt),
            attachments: Vec::new(),
        };
        let response = self
            .peer_request(&env, request, Some(PEER_OPERATION_TIMEOUT))
            .await?;
        let Response::Thread(detail) = response else {
            return Err(unexpected(&env, "thread.launch", &response));
        };
        if detail.summary.id != child_id {
            return Err(RpcError::internal(format!(
                "environment {env} launched thread {} instead of {child_id}",
                detail.summary.id
            )));
        }
        let child_ref = ThreadRef {
            env,
            thread_id: child_id,
        };
        let link = self
            .store
            .add_child(
                spawn.parent_id,
                child_ref.clone(),
                spawn.dedup_key.as_deref(),
                &title,
            )
            .await?;
        let remaining = match (watch, link.child == child_ref) {
            (Some(permit), true) => {
                self.start_watch(permit, link.clone(), turn_id);
                None
            }
            (permit, _) => permit,
        };
        drop(remaining);
        self.link_summary(link).await
    }

    /// Lists a parent's children, degrading unavailable children individually.
    ///
    /// # Errors
    /// Returns an RPC error when the parent or its links cannot be read.
    pub async fn list(&self, parent_id: ThreadId) -> Result<Vec<ChildSummary>> {
        self.store
            .get_thread(parent_id.clone())
            .await?
            .ok_or_else(|| RpcError::not_found(format!("no thread {parent_id}")))?;
        let links = self.store.list_children(parent_id).await?;
        let mut children = Vec::with_capacity(links.len());
        for link in links {
            match self.link_summary(link.clone()).await {
                Ok(summary) => children.push(summary),
                Err(error) => children.push(ChildSummary {
                    parent: ThreadRef {
                        env: self.environment.clone(),
                        thread_id: link.parent_id,
                    },
                    child: link.child,
                    title: link.title,
                    status: ThreadStatus::Error,
                    pending_question: None,
                    last_answer: None,
                    error: Some(error.to_string()),
                }),
            }
        }
        Ok(children)
    }

    /// Shows one child's live status and last result.
    ///
    /// # Errors
    /// Returns an RPC error when the child or its environment is unavailable.
    pub async fn show(&self, child: ThreadRef) -> Result<ChildSummary> {
        if let Some(link) = self.store.child_link(child.thread_id.clone()).await? {
            return self.link_summary(link).await;
        }
        match self.destination(&child.env)? {
            Destination::Local => Ok(self
                .threads
                .child_summary(child.thread_id, &self.environment)
                .await?),
            Destination::Peer(env) => self.peer_summary(&env, child.thread_id).await,
        }
    }

    /// Sends a follow-up prompt to a child.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    #[expect(clippy::significant_drop_tightening, reason = "held for the peer send")]
    pub async fn send(
        &self,
        child: ThreadRef,
        text: String,
        attachments: Vec<AttachmentInput>,
    ) -> Result<TurnSummary> {
        if text.trim().is_empty() {
            return Err(RpcError::invalid_input("subagent prompt must not be empty"));
        }
        let resolved = self.resolve(child).await?;
        match self.destination(&resolved.env)? {
            Destination::Local => Ok(self
                .threads
                .send_prompt(resolved.child_id, text, attachments, TurnOrigin::Agent)
                .await?),
            Destination::Peer(env) => {
                let watch = match &resolved.link {
                    Some(link) => self.reserve_watch(&link.parent_id)?,
                    None => None,
                };
                let request = Request::ThreadSend {
                    id: resolved.child_id,
                    text,
                    attachments,
                };
                let response = self
                    .peer_request(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await?;
                let Response::Turn(turn) = response else {
                    return Err(unexpected(&env, "thread.send", &response));
                };
                let remaining = match (watch, resolved.link) {
                    (Some(permit), Some(link)) => {
                        self.start_watch(permit, link, turn.id.clone());
                        None
                    }
                    (permit, _) => permit,
                };
                drop(remaining);
                Ok(turn)
            }
        }
    }

    /// Waits for a child to idle or raise a question.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    pub async fn wait(&self, child: ThreadRef, timeout: Option<Duration>) -> Result<WaitOutcome> {
        let resolved = self.resolve(child).await?;
        match self.destination(&resolved.env)? {
            Destination::Local => Ok(self.threads.wait(resolved.child_id, timeout).await?),
            Destination::Peer(env) => {
                let timeout_ms =
                    timeout.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
                let request = Request::ThreadWait {
                    id: resolved.child_id,
                    timeout_ms,
                };
                match self.peer_request(&env, request, timeout).await {
                    Ok(Response::Wait { outcome }) => Ok(outcome),
                    Ok(response) => Err(unexpected(&env, "thread.wait", &response)),
                    Err(error) if error.code == viz_protocol::ErrorCode::Timeout => {
                        Ok(WaitOutcome::Timeout)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// Answers a child's pending question on its environment.
    ///
    /// # Errors
    /// Returns an RPC error when the question, child, or environment fails.
    pub async fn answer(
        &self,
        child: ThreadRef,
        request_id: RequestId,
        answer: QuestionAnswer,
    ) -> Result<()> {
        let resolved = self.resolve(child).await?;
        match self.destination(&resolved.env)? {
            Destination::Local => {
                self.threads
                    .answer_question(resolved.child_id, request_id, answer)
                    .await?;
                Ok(())
            }
            Destination::Peer(env) => {
                let request = Request::QuestionAnswer {
                    thread_id: resolved.child_id,
                    request_id,
                    answer,
                };
                let response = self
                    .peer_request(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await?;
                expect_ok(&env, "question.answer", &response)
            }
        }
    }

    /// Cancels a child's running turn on its environment.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    pub async fn cancel(&self, child: ThreadRef) -> Result<()> {
        let resolved = self.resolve(child).await?;
        match self.destination(&resolved.env)? {
            Destination::Local => {
                self.threads.stop(resolved.child_id).await?;
                Ok(())
            }
            Destination::Peer(env) => {
                let request = Request::ThreadStop {
                    id: resolved.child_id,
                };
                let response = self
                    .peer_request(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await?;
                expect_ok(&env, "thread.stop", &response)
            }
        }
    }

    // ----- helpers -----

    fn destination(&self, env: &str) -> Result<Destination> {
        if env == self.environment {
            return Ok(Destination::Local);
        }
        if self.endpoints.contains_key(env) {
            return Ok(Destination::Peer(env.to_owned()));
        }
        Err(RpcError::invalid_input(format!(
            "unknown environment {env}"
        )))
    }

    async fn resolve(&self, child: ThreadRef) -> Result<Resolved> {
        let link = self.store.child_link(child.thread_id.clone()).await?;
        let (env, child_id) = match &link {
            Some(link) => (link.child.env.clone(), link.child.thread_id.clone()),
            None => (child.env, child.thread_id),
        };
        Ok(Resolved {
            env,
            child_id,
            link,
        })
    }

    async fn link_summary(&self, link: ChildLink) -> Result<ChildSummary> {
        let thread_id = link.child.thread_id.clone();
        let mut summary = match self.destination(&link.child.env)? {
            Destination::Local => {
                self.threads
                    .child_summary(thread_id, &self.environment)
                    .await?
            }
            Destination::Peer(env) => self.peer_summary(&env, thread_id).await?,
        };
        summary.parent = ThreadRef {
            env: self.environment.clone(),
            thread_id: link.parent_id,
        };
        summary.child = link.child;
        if !link.title.trim().is_empty() {
            summary.title = link.title;
        }
        Ok(summary)
    }

    async fn peer_summary(&self, env: &str, thread_id: ThreadId) -> Result<ChildSummary> {
        let response = self
            .peer_request(
                env,
                Request::AgentShowLocal { thread_id },
                Some(PEER_OPERATION_TIMEOUT),
            )
            .await?;
        let Response::Child(summary) = response else {
            return Err(unexpected(env, "agent.show_local", &response));
        };
        Ok(summary)
    }

    fn reserve_watch(&self, parent_id: &ThreadId) -> Result<Option<OwnedSemaphorePermit>> {
        if !self.bots.is_home(parent_id) {
            return Ok(None);
        }
        Arc::clone(&self.watch_permits)
            .try_acquire_owned()
            .map(Some)
            .map_err(|_closed| RpcError::unavailable("too many pending remote subagent waits"))
    }

    fn start_watch(&self, permit: OwnedSemaphorePermit, link: ChildLink, turn_id: TurnId) {
        let agents = self.clone();
        let _task = self.tasks.spawn(async move {
            let _permit = permit;
            if let Err(error) = agents.watch_turn(link, turn_id).await {
                tracing::warn!(%error, "following peer subagent turn");
            }
        });
    }

    async fn watch_turn(&self, link: ChildLink, turn_id: TurnId) -> Result<()> {
        let request = Request::ThreadWaitTurn {
            id: link.child.thread_id.clone(),
            turn_id,
            timeout_ms: None,
        };
        let response = self.peer_request(&link.child.env, request, None).await?;
        let Response::Wait {
            outcome:
                WaitOutcome::Completed {
                    status,
                    answer,
                    error,
                },
        } = response
        else {
            return Err(unexpected(&link.child.env, "thread.wait_turn", &response));
        };
        let _recorded = self
            .threads
            .record_task_result(
                link.parent_id,
                ChildFinished {
                    child: link.child,
                    title: link.title,
                    outcome: status,
                    answer,
                    error,
                },
            )
            .await?;
        Ok(())
    }

    async fn peer_request(
        &self,
        env: &str,
        request: Request,
        deadline: Option<Duration>,
    ) -> Result<Response> {
        let endpoint = self
            .endpoints
            .get(env)
            .ok_or_else(|| RpcError::invalid_input(format!("unknown environment {env}")))?;
        let call = async {
            let rpc = async {
                let client = Client::connect(endpoint)
                    .await
                    .map_err(|error| peer_error(env, &error))?;
                client
                    .call(request)
                    .await
                    .map_err(|error| peer_error(env, &error))
            };
            tokio::select! {
                () = self.cancel.cancelled() => Err(RpcError::unavailable("server is shutting down")),
                response = rpc => response,
            }
        };
        match deadline {
            Some(deadline) => tokio::time::timeout(deadline, call)
                .await
                .map_err(|_elapsed| {
                    RpcError::timeout(format!(
                        "environment {env} did not answer within {} ms",
                        deadline.as_millis()
                    ))
                })
                .flatten(),
            None => call.await,
        }
    }
}

fn peer_error(env: &str, error: &viz_rpc::Error) -> RpcError {
    if let viz_rpc::Error::Rpc(error) = error {
        error.clone()
    } else {
        RpcError::unavailable(format!("environment {env} is unreachable: {error}"))
    }
}

fn expect_ok(env: &str, method: &str, response: &Response) -> Result<()> {
    if matches!(response, Response::Ok) {
        Ok(())
    } else {
        Err(unexpected(env, method, response))
    }
}

fn unexpected(env: &str, method: &str, response: &Response) -> RpcError {
    RpcError::internal(format!(
        "environment {env} returned unexpected response to {method}: {response:?}"
    ))
}

fn spawn_ids(spawn: &Spawn) -> (ThreadId, TurnId) {
    spawn.dedup_key.as_deref().map_or_else(
        || (ThreadId::new(), TurnId::new()),
        |key| keyed_ids(&spawn.parent_id, key),
    )
}

fn keyed_ids(parent_id: &ThreadId, key: &str) -> (ThreadId, TurnId) {
    (
        ThreadId::from_uuid(keyed_uuid("thread", parent_id, key)),
        TurnId::from_uuid(keyed_uuid("turn", parent_id, key)),
    )
}

fn keyed_uuid(label: &str, parent_id: &ThreadId, key: &str) -> Uuid {
    let digest = Sha256::digest(format!("{label}\0{}\0{key}", parent_id.as_str()).as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn subagent_title(title: Option<&str>, prompt: &str) -> String {
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let line = prompt.lines().map(str::trim).find(|line| !line.is_empty());
    title
        .or(line)
        .unwrap_or("Subagent")
        .chars()
        .take(80)
        .collect()
}
