//! Dispatch over the typed JSON RPC protocol, split by domain.

use tokio::sync::broadcast;
use viz_protocol::{
    Event, Hello, PROTOCOL_VERSION, Request, Response, RpcError, ThreadId, WorkspaceSnapshot,
    methods,
};
use viz_rpc::{IncomingRequest, Responder};

use crate::{
    agents::Agents,
    bots::Bots,
    catalog::HarnessCatalog,
    store::{Store, StoreError, StoredThread},
    subscriptions::{Subscriptions, SubscriptionsError},
    threads::{Subscription, Threads, ThreadsError},
    worktrees::{Error as WorktreesError, ManagedWorktrees},
};

mod agent;
mod bot;
mod catalog;
mod file;
mod search;
mod thread;
mod usage;
mod worktree;

pub use self::worktree::git_error;

#[expect(
    clippy::disallowed_types,
    reason = "serializes thread.delete worktree cleanup across concurrent requests"
)]
type WorktreeDeleteLock = tokio::sync::Mutex<()>;

/// Shared RPC dispatcher for one server process.
#[derive(Debug)]
pub struct Rpc {
    store: Store,
    environment: String,
    /// Ephemeral identifier of this server process, returned in `hello`.
    server_instance_id: String,
    pinned_repos: Vec<String>,
    threads: Threads,
    catalog: HarnessCatalog,
    bots: Bots,
    agents: Agents,
    worktrees: ManagedWorktrees,
    subscriptions: Subscriptions,
    worktree_delete: WorktreeDeleteLock,
}

impl Rpc {
    /// Builds a dispatcher over the server's store and static catalogs.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the dispatcher owns the static catalogs used by every RPC"
    )]
    pub const fn new(
        store: Store,
        environment: String,
        server_instance_id: String,
        pinned_repos: Vec<String>,
        threads: Threads,
        catalog: HarnessCatalog,
        bots: Bots,
        agents: Agents,
        worktrees: ManagedWorktrees,
        subscriptions: Subscriptions,
    ) -> Self {
        Self {
            store,
            environment,
            server_instance_id,
            pinned_repos,
            threads,
            catalog,
            bots,
            agents,
            worktrees,
            subscriptions,
            worktree_delete: WorktreeDeleteLock::const_new(()),
        }
    }

    /// Workspace events every connection forwards to its client.
    #[must_use]
    pub fn workspace_events(&self) -> broadcast::Receiver<Event> {
        self.threads.workspace_events()
    }

    /// Handles one ordinary wire request and sends its reply.
    pub async fn handle(&self, incoming: IncomingRequest, responder: &Responder) {
        let IncomingRequest { id, request } = incoming;
        let result = self.dispatch(request).await;
        let _sent = responder.reply(id, result).await;
    }

    /// Obtains a thread subscription baseline and receiver.
    ///
    /// # Errors
    /// Returns an RPC error when the actor cannot snapshot the thread.
    pub async fn subscription(&self, thread_id: ThreadId) -> Result<Subscription, RpcError> {
        self.threads
            .subscribe(thread_id)
            .await
            .map_err(RpcError::from)
    }

    async fn dispatch(&self, request: Request) -> Result<Response, RpcError> {
        match request {
            Request::Hello(methods::Hello { protocol_version }) => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(RpcError::invalid_input(format!(
                        "unsupported protocol version {protocol_version}"
                    )));
                }
                Ok(Response::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    environment: self.environment.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    server_instance_id: self.server_instance_id.clone(),
                }))
            }
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot) => {
                self.workspace_snapshot().await
            }
            Request::SubscriptionsRefresh(methods::SubscriptionsRefresh) => {
                self.subscriptions_refresh().await
            }
            Request::HarnessesRefresh(methods::HarnessesRefresh) => self.harnesses_refresh().await,
            Request::HarnessesThinking(params) => self.harnesses_thinking(params).await,
            Request::ThreadLaunch(params) => self.thread_launch(params).await,
            Request::ThreadGet(params) => self.thread_get(params).await,
            Request::ThreadEntries(params) => self.thread_entries(params).await,
            Request::ThreadSend(params) => self.thread_send(params).await,
            Request::ThreadStop(params) => self.thread_stop(params).await,
            Request::ThreadUpdate(params) => self.thread_update(params).await,
            Request::ThreadMove(params) => self.thread_move(params).await,
            Request::ThreadFork(params) => self.thread_fork(params).await,
            Request::ThreadDelete(params) => self.thread_delete(params).await,
            Request::ThreadWait(params) => self.thread_wait(params).await,
            Request::ThreadWaitTurn(params) => self.thread_wait_turn(params).await,
            Request::ThreadSubscribe(_) | Request::ThreadUnsubscribe(_) => Err(RpcError::internal(
                "thread subscription was not handled by the connection",
            )),
            Request::QuestionAnswer(params) => self.question_answer(params).await,
            Request::AgentSpawn(params) => self.agent_spawn(params).await,
            Request::AgentList(params) => self.agent_list(params).await,
            Request::AgentShow(params) => self.agent_show(params).await,
            Request::AgentSend(params) => self.agent_send(params).await,
            Request::AgentWait(params) => self.agent_wait(params).await,
            Request::AgentAnswer(params) => self.agent_answer(params).await,
            Request::AgentCancel(params) => self.agent_cancel(params).await,
            Request::GitBranches(params) => self.git_branches(params.target).await,
            Request::GitWorktrees(params) => self.git_worktrees(params.target).await,
            Request::FileRead(params) => self.file_read(params).await,
            Request::FileBrowse(params) => self.file_browse(params).await,
            Request::AttachmentGet(params) => self.attachment_get(params).await,
            Request::Search(params) => self.search(params).await,
            Request::BotRemind(params) => self.bot_remind(params).await,
            Request::BotReminders(params) => self.bot_reminders(params).await,
            Request::BotCancelReminder(params) => self.bot_cancel_reminder(params).await,
        }
    }

    async fn workspace_snapshot(&self) -> Result<Response, RpcError> {
        let mut threads = self.store.list_threads().await?;
        let live = self.threads.statuses().await?;
        for thread in &mut threads {
            if let Some(status) = live.get(&thread.id) {
                thread.status = *status;
            }
        }
        let subscriptions = self.subscriptions.snapshot();
        Ok(Response::WorkspaceSnapshot(WorkspaceSnapshot {
            threads,
            pinned_repos: self.pinned_repos.clone(),
            harnesses: self.catalog.infos(),
            bots: self.bots.catalog(),
            subscriptions,
        }))
    }

    pub(super) async fn require_thread(&self, id: &ThreadId) -> Result<StoredThread, RpcError> {
        self.store
            .get_thread(id.clone())
            .await?
            .ok_or_else(|| RpcError::not_found(format!("no thread {id}")))
    }
}

impl From<WorktreesError> for RpcError {
    fn from(error: WorktreesError) -> Self {
        match error {
            WorktreesError::Git(error) => git_error(error),
            WorktreesError::InvalidInput(message) => Self::invalid_input(message),
            WorktreesError::Conflict(message) => Self::conflict(message),
        }
    }
}

impl From<ThreadsError> for RpcError {
    fn from(error: ThreadsError) -> Self {
        match error {
            ThreadsError::Conflict(message) => Self::conflict(message),
            ThreadsError::Store(error) => error.into(),
            ThreadsError::Acp(error) => Self::unavailable(error.to_string()),
            ThreadsError::NoQuestion(id) => Self::not_found(format!("no pending question {id}")),
            ThreadsError::InvalidAnswer(message) => Self::invalid_input(message),
            ThreadsError::Execution(message) => Self::internal(message),
            ThreadsError::Closed => Self::unavailable("thread executor stopped"),
            ThreadsError::Settings(error) => error.into(),
        }
    }
}

impl From<StoreError> for RpcError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NoThread(id) => Self::not_found(format!("no thread {id}")),
            StoreError::NoTurn(id) => Self::not_found(format!("no turn {id}")),
            StoreError::Invalid(message) => Self::invalid_input(message),
            StoreError::Conflict(message) => Self::conflict(message),
            other @ (StoreError::Open { .. }
            | StoreError::Migrate(_)
            | StoreError::SchemaMismatch { .. }
            | StoreError::Database(_)
            | StoreError::Json(_)
            | StoreError::Corrupt(_)) => Self::internal(other.to_string()),
        }
    }
}

pub fn subscriptions_error(error: SubscriptionsError) -> RpcError {
    match error {
        SubscriptionsError::Closed => RpcError::unavailable(error.to_string()),
    }
}
