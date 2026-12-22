//! Delegation and shared thread operations.
//!
//! A resolved destination selects local thread operations or an existing wire
//! request to a peer. SQLite and the parent actor own child links and keyed
//! admission; remote bot-home children are followed by in-memory
//! `thread.wait_turn` tasks, lost on daemon restart.

use std::{collections::BTreeMap, future::Future, path::Path, sync::Arc, time::Duration};

use sha2::{Digest as _, Sha256};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;
use viz_config::{Component, Endpoint, Environment};
use viz_protocol::{
    AttachmentInput, ChildSummary, Method, QuestionAnswer, RequestId, RpcError, SendOutcome,
    ThreadId, ThreadRef, ThreadSettings, ThreadStatus, TurnId, TurnOrigin, TurnOutcome,
    WaitOutcome, WorktreeMode, methods,
};
use viz_rpc::Client;

use crate::{
    store::{ChildLink, NewThread, Store, StoredThread},
    threads::{ChildFinished, SpawnAdmission, Threads},
};

const PEER_OPERATION_TIMEOUT: Duration = Duration::from_secs(20);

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
    pub settings: ThreadSettings,
    pub dedup_key: Option<String>,
}

enum Target {
    Local {
        child_id: ThreadId,
    },
    Peer {
        env: String,
        child_id: ThreadId,
        link: Option<ChildLink>,
    },
}

/// Shared handle for subagent links, destination routing, and thread ops.
#[derive(Debug, Clone)]
pub struct Agents {
    store: Store,
    threads: Threads,
    environment: String,
    endpoints: Arc<BTreeMap<String, Endpoint>>,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl Agents {
    /// Loads configured peer endpoints.
    ///
    /// # Errors
    /// Returns an error string when `[environments]` cannot be loaded or
    /// resolved.
    #[expect(
        clippy::too_many_arguments,
        reason = "the delegation service wires the server-owned store, threads, and task handles"
    )]
    pub fn new(
        store: Store,
        threads: Threads,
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
            environment: environment.to_owned(),
            endpoints: Arc::new(endpoints),
            cancel,
            tasks,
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
            let _reservation = match self
                .threads
                .reserve_spawn(spawn.parent_id.clone(), key)
                .await?
            {
                SpawnAdmission::Existing(link) => return self.link_summary(link).await,
                SpawnAdmission::Reserved(reservation) => reservation,
            };
            return self.spawn_ready(spawn).await;
        }
        self.spawn_ready(spawn).await
    }

    async fn spawn_ready(&self, spawn: Spawn) -> Result<ChildSummary> {
        let parent = self
            .store
            .get_thread(spawn.parent_id.clone())
            .await?
            .ok_or_else(|| RpcError::not_found(format!("no thread {}", spawn.parent_id)))?;
        let peer_env = match spawn.env.as_deref() {
            None => None,
            Some(env) if env == self.environment => None,
            Some(env) if self.endpoints.contains_key(env) => Some(env.to_owned()),
            Some(env) => {
                return Err(RpcError::invalid_input(format!(
                    "unknown environment {env}"
                )));
            }
        };
        if peer_env.is_some() && spawn.worktree == WorktreeMode::Isolated {
            return Err(RpcError::unavailable(
                "isolated worktrees are only supported for local subagents",
            ));
        }
        match peer_env {
            None => self.spawn_local(parent, spawn).await,
            Some(env) => self.spawn_peer(env, &parent, spawn).await,
        }
    }

    async fn spawn_local(&self, parent: StoredThread, spawn: Spawn) -> Result<ChildSummary> {
        let title = subagent_title(spawn.title.as_deref(), &spawn.prompt);
        let (child_id, turn_id) = spawn_ids(&spawn);
        let worktree_branch =
            (spawn.worktree == WorktreeMode::Isolated).then(|| child_id.as_str().to_owned());
        let mut thread = NewThread::new(parent.summary.cwd, "");
        thread.id = child_id;
        thread.title = title;
        thread.harness = spawn.harness;
        thread.settings = spawn.settings;
        thread.parent = Some(ThreadRef {
            env: self.environment.clone(),
            thread_id: spawn.parent_id,
        });
        let launched = self
            .threads
            .create(crate::threads::Launch {
                thread,
                worktree_branch,
                prompt: Some(spawn.prompt),
                attachments: Vec::new(),
                turn_id: Some(turn_id),
                target: crate::threads::LaunchTarget::Child {
                    dedup_key: spawn.dedup_key,
                },
            })
            .await?;
        let crate::threads::Launched::Child(link) = launched else {
            return Err(RpcError::internal("child launch returned a thread detail"));
        };
        self.link_summary(link).await
    }

    async fn spawn_peer(
        &self,
        env: String,
        parent: &StoredThread,
        spawn: Spawn,
    ) -> Result<ChildSummary> {
        let title = subagent_title(spawn.title.as_deref(), &spawn.prompt);
        let (child_id, turn_id) = spawn_ids(&spawn);
        let watch = parent.summary.bot.is_some();
        let request = methods::ThreadLaunch {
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
            settings: spawn.settings,
            prompt: Some(spawn.prompt),
            attachments: Vec::new(),
        };
        let detail = self
            .peer_call(&env, request, Some(PEER_OPERATION_TIMEOUT))
            .await?;
        if detail.summary.id != child_id {
            return Err(RpcError::internal(format!(
                "environment {env} launched thread {} instead of {child_id}",
                detail.summary.id
            )));
        }
        let child_ref = ThreadRef {
            env: env.clone(),
            thread_id: child_id,
        };
        let link = self
            .store
            .add_child(
                spawn.parent_id.clone(),
                child_ref.clone(),
                spawn.dedup_key.as_deref(),
                &title,
            )
            .await?;
        if link.child != child_ref {
            return self.link_summary(link).await;
        }
        if watch {
            self.start_watch(link, turn_id);
        }
        Ok(ChildSummary {
            parent: ThreadRef {
                env: self.environment.clone(),
                thread_id: spawn.parent_id,
            },
            child: child_ref,
            title,
            status: detail.summary.status,
            pending_question: detail.pending_question,
            last_answer: None,
            error: None,
        })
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
        let children = futures_util::future::join_all(links.into_iter().map(|link| {
            let parent = ThreadRef {
                env: self.environment.clone(),
                thread_id: link.parent_id.clone(),
            };
            let child = link.child.clone();
            let title = link.title.clone();
            async move {
                match self.link_summary(link).await {
                    Ok(summary) => summary,
                    Err(error) => ChildSummary {
                        parent,
                        child,
                        title,
                        status: ThreadStatus::Error,
                        pending_question: None,
                        last_answer: None,
                        error: Some(error.to_string()),
                    },
                }
            }
        }))
        .await;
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
        match self.target(child, None)? {
            Target::Local { child_id, .. } => Ok(self
                .threads
                .child_summary(child_id, &self.environment)
                .await?),
            Target::Peer { env, child_id, .. } => self.peer_summary(&env, child_id).await,
        }
    }

    /// Sends a follow-up prompt to a child.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    pub async fn send(
        &self,
        child: ThreadRef,
        text: String,
        attachments: Vec<AttachmentInput>,
    ) -> Result<SendOutcome> {
        if text.trim().is_empty() {
            return Err(RpcError::invalid_input("subagent prompt must not be empty"));
        }
        match self.resolve(child).await? {
            Target::Local { child_id, .. } => Ok(self
                .threads
                .send_prompt(child_id, text, attachments, TurnOrigin::Agent, None)
                .await?),
            Target::Peer {
                env,
                child_id,
                link,
            } => {
                let watch = match link.as_ref() {
                    Some(link) => self.bot_home(&link.parent_id).await,
                    None => false,
                };
                let request = methods::ThreadSend {
                    id: child_id,
                    text,
                    attachments,
                    turn_id: None,
                };
                let outcome = self
                    .peer_call(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await?;
                if watch && let Some(link) = link {
                    self.start_watch(link, outcome.turn_id().clone());
                }
                Ok(outcome)
            }
        }
    }

    async fn bot_home(&self, thread_id: &ThreadId) -> bool {
        matches!(
            self.store.get_thread(thread_id.clone()).await,
            Ok(Some(thread)) if thread.summary.bot.is_some()
        )
    }

    /// Waits for a child to idle or raise a question.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    pub async fn wait(&self, child: ThreadRef, timeout: Option<Duration>) -> Result<WaitOutcome> {
        match self.resolve(child).await? {
            Target::Local { child_id, .. } => Ok(self.threads.wait(child_id, timeout).await?),
            Target::Peer { env, child_id, .. } => {
                let timeout_ms =
                    timeout.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
                let request = methods::ThreadWait {
                    id: child_id,
                    timeout_ms,
                };
                let deadline =
                    timeout.map(|duration| duration.saturating_add(PEER_OPERATION_TIMEOUT));
                self.peer_call(&env, request, deadline).await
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
        match self.resolve(child).await? {
            Target::Local { child_id, .. } => {
                self.threads
                    .answer_question(child_id, request_id, answer)
                    .await?;
                Ok(())
            }
            Target::Peer { env, child_id, .. } => {
                let request = methods::QuestionAnswer {
                    thread_id: child_id,
                    request_id,
                    answer,
                };
                self.peer_call(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await
            }
        }
    }

    /// Cancels a child's running turn on its environment.
    ///
    /// # Errors
    /// Returns an RPC error when the child or environment is unavailable.
    pub async fn cancel(&self, child: ThreadRef) -> Result<()> {
        match self.resolve(child).await? {
            Target::Local { child_id, .. } => {
                self.threads.stop(child_id).await?;
                Ok(())
            }
            Target::Peer { env, child_id, .. } => {
                let request = methods::ThreadStop { id: child_id };
                self.peer_call(&env, request, Some(PEER_OPERATION_TIMEOUT))
                    .await
            }
        }
    }

    // ----- helpers -----

    fn target(&self, child: ThreadRef, link: Option<ChildLink>) -> Result<Target> {
        let (env, child_id) = match &link {
            Some(link) => (link.child.env.clone(), link.child.thread_id.clone()),
            None => (child.env, child.thread_id),
        };
        if env == self.environment {
            Ok(Target::Local { child_id })
        } else if self.endpoints.contains_key(&env) {
            Ok(Target::Peer {
                env,
                child_id,
                link,
            })
        } else {
            Err(RpcError::invalid_input(format!(
                "unknown environment {env}"
            )))
        }
    }

    async fn resolve(&self, child: ThreadRef) -> Result<Target> {
        let link = self.store.child_link(child.thread_id.clone()).await?;
        self.target(child, link)
    }

    async fn link_summary(&self, link: ChildLink) -> Result<ChildSummary> {
        let thread_ref = ThreadRef {
            env: link.child.env.clone(),
            thread_id: link.child.thread_id.clone(),
        };
        let mut summary = match self.target(thread_ref, Some(link.clone()))? {
            Target::Local { child_id, .. } => {
                self.threads
                    .child_summary(child_id, &self.environment)
                    .await?
            }
            Target::Peer { env, child_id, .. } => self.peer_summary(&env, child_id).await?,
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
        let endpoint = self.endpoint(env)?;
        self.with_deadline(env, Some(PEER_OPERATION_TIMEOUT), async {
            let client = Client::connect(endpoint)
                .await
                .map_err(|error| peer_error(env, &error))?;
            let request = methods::AgentShow {
                child: ThreadRef {
                    env: client.hello().environment.clone(),
                    thread_id,
                },
            };
            client
                .call(request)
                .await
                .map_err(|error| peer_error(env, &error))
        })
        .await
    }

    fn start_watch(&self, link: ChildLink, turn_id: TurnId) {
        let agents = self.clone();
        let _task = self.tasks.spawn(async move {
            if let Err(error) = agents.watch_turn(link, turn_id).await {
                tracing::warn!(%error, "following peer subagent turn");
            }
        });
    }

    async fn watch_turn(&self, link: ChildLink, turn_id: TurnId) -> Result<()> {
        let request = methods::ThreadWaitTurn {
            id: link.child.thread_id.clone(),
            turn_id,
            timeout_ms: None,
        };
        let outcome = self.peer_call(&link.child.env, request, None).await?;
        let (status, answer, error) = match outcome {
            WaitOutcome::Completed {
                status,
                answer,
                error,
            } => (status, answer, error),
            WaitOutcome::Discarded { error } => error
                .map_or((TurnOutcome::Cancelled, None, None), |error| {
                    (TurnOutcome::Failed, None, Some(error))
                }),
            WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout => {
                return Err(RpcError::internal(format!(
                    "environment {} ended an untimed turn wait without a terminal outcome",
                    link.child.env
                )));
            }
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

    /// Calls one typed method on a peer over a fresh negotiated connection.
    async fn peer_call<M: Method>(
        &self,
        env: &str,
        params: M,
        deadline: Option<Duration>,
    ) -> Result<M::Output> {
        let endpoint = self.endpoint(env)?;
        self.with_deadline(env, deadline, async {
            let client = Client::connect(endpoint)
                .await
                .map_err(|error| peer_error(env, &error))?;
            client
                .call(params)
                .await
                .map_err(|error| peer_error(env, &error))
        })
        .await
    }

    fn endpoint(&self, env: &str) -> Result<&Endpoint> {
        self.endpoints
            .get(env)
            .ok_or_else(|| RpcError::invalid_input(format!("unknown environment {env}")))
    }

    async fn with_deadline<T>(
        &self,
        env: &str,
        deadline: Option<Duration>,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let call = async {
            tokio::select! {
                () = self.cancel.cancelled() => Err(RpcError::unavailable("server is shutting down")),
                response = call => response,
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
    match error {
        viz_rpc::Error::Rpc(error) => error.clone(),
        viz_rpc::Error::Unexpected(_) | viz_rpc::Error::VersionMismatch { .. } => {
            RpcError::internal(format!("environment {env}: {error}"))
        }
        viz_rpc::Error::Connect { .. }
        | viz_rpc::Error::Refused(_)
        | viz_rpc::Error::Protocol(_)
        | viz_rpc::Error::Closed(_)
        | viz_rpc::Error::Full(_)
        | viz_rpc::Error::Io(_) => {
            RpcError::unavailable(format!("environment {env} is unreachable: {error}"))
        }
    }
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
