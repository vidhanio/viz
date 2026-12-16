//! Dispatch over the typed JSON RPC protocol.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::sync::broadcast;
use viz_git::Repository;
use viz_protocol::{
    EntryCursor, GitBranch, GitChangeKind, GitDiff, GitFileStatus, GitStatus, GitTarget,
    GitWorktree, HarnessInfo, Hello, PROTOCOL_VERSION, Request, Response, RpcError, ThreadId,
    Timer, TimerId, WorkspaceSnapshot,
};
use viz_rpc::{IncomingRequest, Responder};

use crate::{
    agents::{self, Agents},
    bots::Bots,
    files,
    fork::{Error as ForkError, Fork, ForkRequest},
    store::{Store, StoreError, StoredThread, ThreadPatch},
    subscriptions::{Subscriptions, SubscriptionsError},
    threads::{Subscription, Threads, ThreadsError, TurnInput},
    worktrees::{Error as WorktreesError, ManagedWorktrees},
};

/// Default page size for `thread.entries`.
const DEFAULT_ENTRY_LIMIT: u32 = 100;
/// Default result count for `search`.
const DEFAULT_SEARCH_LIMIT: u32 = 50;

/// Shared RPC dispatcher for one server process.
#[derive(Debug)]
pub struct Rpc {
    store: Store,
    environment: String,
    pinned_repos: Vec<String>,
    threads: Threads,
    harnesses: Vec<HarnessInfo>,
    bots: Bots,
    agents: Agents,
    worktrees: ManagedWorktrees,
    subscriptions: Subscriptions,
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
        pinned_repos: Vec<String>,
        threads: Threads,
        harnesses: Vec<HarnessInfo>,
        bots: Bots,
        agents: Agents,
        worktrees: ManagedWorktrees,
        subscriptions: Subscriptions,
    ) -> Self {
        Self {
            store,
            environment,
            pinned_repos,
            threads,
            harnesses,
            bots,
            agents,
            worktrees,
            subscriptions,
        }
    }

    /// Workspace events every connection forwards to its client.
    #[must_use]
    pub fn workspace_events(&self) -> broadcast::Receiver<viz_protocol::Event> {
        self.threads.workspace_events()
    }

    /// Handles one ordinary wire request and sends its reply.
    pub async fn handle(&self, incoming: IncomingRequest, responder: &Responder) {
        let IncomingRequest { id, request } = incoming;
        let result = self.dispatch(request).await;
        let _sent = responder.reply(id, result).await;
    }

    /// Executes one request without a wire connection, for ACP-hosted MCP.
    pub(crate) async fn call(&self, request: Request) -> Result<Response, RpcError> {
        self.dispatch(request).await
    }

    /// Obtains a thread subscription baseline and receiver.
    ///
    /// # Errors
    /// Returns an RPC error when the actor cannot snapshot the thread.
    pub async fn subscription(&self, thread_id: ThreadId) -> Result<Subscription, RpcError> {
        self.threads
            .subscribe(thread_id)
            .await
            .map_err(threads_error)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch match over every protocol request"
    )]
    async fn dispatch(&self, request: Request) -> Result<Response, RpcError> {
        match request {
            Request::Hello { protocol_version } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(RpcError::invalid_input(format!(
                        "unsupported protocol version {protocol_version}"
                    )));
                }
                Ok(Response::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    environment: self.environment.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                }))
            }
            Request::WorkspaceSnapshot => self.workspace_snapshot().await,
            Request::SubscriptionsRefresh => self
                .subscriptions
                .refresh()
                .await
                .map(|subscriptions| Response::Subscriptions { subscriptions })
                .map_err(subscriptions_error),
            Request::ThreadLaunch {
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
            } => {
                if prompt.is_none() && !attachments.is_empty() {
                    return Err(RpcError::invalid_input(
                        "attachments require an initial prompt",
                    ));
                }
                let prepared = Store::validate_attachments(&attachments).map_err(store_error)?;
                let path = Path::new(&cwd);
                if !path.is_absolute() {
                    return Err(RpcError::invalid_input(
                        "working directory must be an absolute path",
                    ));
                }
                require_directory(path).await?;
                let (cwd, worktree, repo, created) = if let Some(branch) = worktree_branch {
                    let created = self
                        .worktrees
                        .create(&cwd, &branch)
                        .await
                        .map_err(worktrees_error)?;
                    let path = path_string(&created.path);
                    let repository = path_string(&created.repository);
                    (path.clone(), Some(path), repository, Some(created))
                } else {
                    let repo = Repository::main_root(path)
                        .await
                        .map_err(git_error)?
                        .map_or_else(|| cwd.clone(), |root| path_string(&root));
                    (cwd, None, repo, None)
                };
                let mut thread = crate::store::NewThread::new(cwd, repo);
                thread.title = title.unwrap_or_default();
                thread.worktree = worktree;
                thread.harness = harness;
                thread.model = model;
                thread.options = options;
                thread.permissions = permissions;
                thread.parent = parent;
                let origin = if thread.parent.is_some() {
                    viz_protocol::TurnOrigin::Agent
                } else {
                    viz_protocol::TurnOrigin::User
                };
                let stored = match self.threads.launch(thread).await {
                    Ok(stored) => stored,
                    Err(error) => {
                        if let Some(created) = &created {
                            created.discard().await;
                        }
                        return Err(threads_error(error));
                    }
                };
                if let Some(text) = prompt {
                    let input = self
                        .ingest_prompt(stored.summary.id.clone(), text, prepared, origin)
                        .await?;
                    self.threads
                        .send(stored.summary.id.clone(), input)
                        .await
                        .map_err(threads_error)?;
                }
                self.thread_detail(stored.summary.id).await
            }
            Request::ThreadGet { id } => self.thread_detail(id).await,
            Request::ThreadEntries { id, cursor, limit } => {
                self.thread_entries(id, cursor, limit).await
            }
            Request::ThreadSend {
                id,
                text,
                attachments,
            } => {
                self.require_thread(&id).await?;
                let prepared = Store::validate_attachments(&attachments).map_err(store_error)?;
                let input = self
                    .ingest_prompt(id.clone(), text, prepared, viz_protocol::TurnOrigin::User)
                    .await?;
                let turn = self.threads.send(id, input).await.map_err(threads_error)?;
                Ok(Response::Turn(turn))
            }
            Request::ThreadStop { id } => {
                self.threads.stop(id).await.map_err(threads_error)?;
                Ok(Response::Ok)
            }
            Request::ThreadSteer { .. } => {
                Err(RpcError::unavailable("ACP v1 cannot steer a running turn"))
            }
            Request::ThreadUpdate {
                id,
                title,
                archived,
                unread,
                harness,
                model,
                options,
                permissions,
            } => {
                let patch = ThreadPatch {
                    title,
                    archived,
                    unread,
                    harness,
                    model,
                    options,
                    permissions,
                };
                self.threads
                    .update(id.clone(), patch)
                    .await
                    .map_err(threads_error)?;
                self.thread_detail(id).await
            }
            Request::ThreadMove { id, cwd } => self.thread_move(id, cwd).await,
            Request::ThreadFork {
                id,
                up_to_seq,
                title,
                worktree_branch,
            } => {
                let stored = Fork::new(
                    self.store.clone(),
                    self.threads.clone(),
                    self.worktrees.clone(),
                )
                .create(ForkRequest {
                    source: id,
                    up_to_seq,
                    title,
                    worktree_branch,
                })
                .await
                .map_err(fork_error)?;
                self.thread_detail(stored.summary.id).await
            }
            Request::ThreadDelete { id } => {
                let stored = self.require_thread(&id).await?;
                if !self
                    .threads
                    .delete_thread(id.clone())
                    .await
                    .map_err(threads_error)?
                {
                    return Err(RpcError::not_found(format!("no thread {id}")));
                }
                let remaining = self.store.list_threads().await.map_err(store_error)?;
                let outcome = self
                    .worktrees
                    .after_thread_deleted(&stored.summary, &remaining)
                    .await;
                Ok(Response::ThreadDeleted(outcome))
            }
            Request::ThreadWait { id, timeout_ms } => {
                let timeout = timeout_ms.map(Duration::from_millis);
                let outcome = self
                    .threads
                    .wait(id, timeout)
                    .await
                    .map_err(threads_error)?;
                Ok(Response::Wait { outcome })
            }
            Request::ThreadCancelQueued { id, turn_id } => {
                self.threads
                    .cancel_queued(id, turn_id)
                    .await
                    .map_err(threads_error)?;
                Ok(Response::Ok)
            }
            Request::ThreadSubscribe { .. } | Request::ThreadUnsubscribe { .. } => Err(
                RpcError::internal("thread subscription was not handled by the connection"),
            ),
            Request::QuestionAnswer {
                thread_id,
                request_id,
                answer,
            } => {
                self.threads
                    .answer_question(thread_id, request_id, answer)
                    .await
                    .map_err(threads_error)?;
                Ok(Response::Ok)
            }
            Request::AgentSpawn {
                parent_id,
                prompt,
                title,
                env,
                worktree,
                harness,
                model,
                dedup_key,
            } => self
                .agents
                .spawn(agents::Spawn {
                    parent_id,
                    prompt,
                    title,
                    env,
                    worktree,
                    harness,
                    model,
                    dedup_key,
                })
                .await
                .map(Response::Child)
                .map_err(agent_error),
            Request::AgentList { parent_id } => self
                .agents
                .list(parent_id)
                .await
                .map(|children| Response::Children { children })
                .map_err(agent_error),
            Request::AgentShow { child } => self
                .agents
                .show(child)
                .await
                .map(Response::Child)
                .map_err(agent_error),
            Request::AgentSend {
                child,
                text,
                attachments,
            } => self
                .agents
                .send(child, text, attachments)
                .await
                .map(Response::Turn)
                .map_err(agent_error),
            Request::AgentWait { child, timeout_ms } => self
                .agents
                .wait(child, timeout_ms.map(Duration::from_millis))
                .await
                .map(|outcome| Response::Wait { outcome })
                .map_err(agent_error),
            Request::AgentAnswer {
                child,
                request_id,
                answer,
            } => self
                .agents
                .answer(child, request_id, answer)
                .await
                .map(|()| Response::Ok)
                .map_err(agent_error),
            Request::AgentCancel { child } => self
                .agents
                .cancel(child)
                .await
                .map(|()| Response::Ok)
                .map_err(agent_error),
            Request::GitStatus { target } => self.git_status(target).await,
            Request::GitDiff { target, path } => self.git_diff(target, path).await,
            Request::GitBranches { target } => self.git_branches(target).await,
            Request::GitWorktrees { target } => self.git_worktrees(target).await,
            Request::FileRead {
                root,
                path,
                max_bytes,
            } => files::read(&root, &path, max_bytes)
                .await
                .map(Response::FileContent),
            Request::FileBrowse { root, path } => files::browse(&root, path.as_deref())
                .await
                .map(|entries| Response::Files { entries }),
            Request::AttachmentGet { thread_id, digest } => self
                .store
                .get_attachment(thread_id.clone(), &digest)
                .await
                .map_err(store_error)?
                .map(Response::Attachment)
                .ok_or_else(|| {
                    RpcError::not_found(format!("no attachment {digest} for thread {thread_id}"))
                }),
            Request::Search {
                query,
                thread_id,
                limit,
            } => Ok(Response::SearchHits {
                hits: self
                    .store
                    .search(&query, thread_id, limit.unwrap_or(DEFAULT_SEARCH_LIMIT))
                    .await
                    .map_err(store_error)?,
            }),
            Request::BotRemind {
                bot,
                due_at,
                recurrence,
                prompt,
                reply_to,
            } => {
                self.bots
                    .validate_reminder(&bot, recurrence.as_deref(), reply_to.as_deref())
                    .map_err(|error| RpcError::invalid_input(error.to_string()))?;
                let timer = self
                    .store
                    .upsert_timer(Timer {
                        id: TimerId::new(),
                        bot,
                        due_at,
                        recurrence,
                        prompt,
                        reply_to,
                    })
                    .await
                    .map_err(store_error)?;
                Ok(Response::Timer(timer))
            }
            Request::BotReminders { bot } => Ok(Response::Timers {
                timers: self
                    .store
                    .list_timers(bot.as_deref())
                    .await
                    .map_err(store_error)?,
            }),
            Request::BotCancelReminder { id } => {
                if self
                    .bots
                    .cancel_reminder(id.clone())
                    .await
                    .map_err(|error| RpcError::invalid_input(error.to_string()))?
                {
                    Ok(Response::Ok)
                } else {
                    Err(RpcError::not_found(format!("no timer {id}")))
                }
            }
        }
    }

    async fn workspace_snapshot(&self) -> Result<Response, RpcError> {
        let mut threads = self.store.list_threads().await.map_err(store_error)?;
        let live = self.threads.statuses().await.map_err(threads_error)?;
        for thread in &mut threads {
            if let Some(status) = live.get(&thread.id) {
                thread.status = *status;
            }
        }
        let subscriptions = self
            .subscriptions
            .snapshot()
            .await
            .map_err(subscriptions_error)?;
        Ok(Response::WorkspaceSnapshot(WorkspaceSnapshot {
            threads,
            pinned_repos: self.pinned_repos.clone(),
            harnesses: self.harnesses.clone(),
            bots: self.bots.catalog(),
            subscriptions,
        }))
    }

    async fn thread_detail(&self, id: ThreadId) -> Result<Response, RpcError> {
        self.threads
            .detail(id)
            .await
            .map(|detail| Response::Thread(Box::new(detail)))
            .map_err(threads_error)
    }

    async fn ingest_prompt(
        &self,
        thread_id: ThreadId,
        text: String,
        attachments: Vec<crate::store::StoredAttachment>,
        origin: viz_protocol::TurnOrigin,
    ) -> Result<TurnInput, RpcError> {
        let references = self
            .store
            .put_attachments(thread_id, &attachments)
            .await
            .map_err(store_error)?;
        Ok(TurnInput {
            prompt: viz_protocol::Prompt {
                text,
                attachments: references,
            },
            origin,
            reply_to: None,
        })
    }

    async fn thread_entries(
        &self,
        id: ThreadId,
        cursor: EntryCursor,
        limit: Option<u32>,
    ) -> Result<Response, RpcError> {
        self.require_thread(&id).await?;
        let page = self
            .store
            .read_entries(id, cursor, limit.unwrap_or(DEFAULT_ENTRY_LIMIT))
            .await
            .map_err(store_error)?;
        Ok(Response::Entries {
            entries: page.entries,
            turns: page.turns,
            has_more: page.has_more,
        })
    }

    async fn thread_move(&self, id: ThreadId, cwd: String) -> Result<Response, RpcError> {
        let path = Path::new(&cwd);
        if !path.is_absolute() {
            return Err(RpcError::invalid_input(
                "working directory must be an absolute path",
            ));
        }
        require_directory(path).await?;
        let repo = Repository::main_root(path)
            .await
            .map_err(git_error)?
            .map_or_else(|| cwd.clone(), |root| path_string(&root));
        self.threads
            .move_thread(id.clone(), cwd, repo)
            .await
            .map_err(threads_error)?;
        self.thread_detail(id).await
    }

    async fn git_status(&self, target: GitTarget) -> Result<Response, RpcError> {
        let repo = self.open_repository(&target).await?;
        let root = checkout_root(&repo)?;
        let status = repo.status().await.map_err(git_error)?;
        Ok(Response::GitStatus(GitStatus {
            root,
            branch: repo.branch().map(str::to_owned),
            files: status_files(status),
        }))
    }

    async fn git_diff(
        &self,
        target: GitTarget,
        path: Option<String>,
    ) -> Result<Response, RpcError> {
        let filter = diff_filter(path)?;
        let repo = self.open_repository(&target).await?;
        let root = checkout_root(&repo)?;
        let diff = repo.diff(filter.as_deref()).await.map_err(git_error)?;
        Ok(Response::GitDiff(GitDiff {
            root,
            patch: diff.text,
            truncated: diff.truncated,
        }))
    }

    async fn git_branches(&self, target: GitTarget) -> Result<Response, RpcError> {
        let repo = self.open_repository(&target).await?;
        let branches = repo
            .branches()
            .await
            .map_err(git_error)?
            .into_iter()
            .map(|branch| GitBranch {
                name: branch.name,
                remote: branch.remote,
                current: branch.current,
            })
            .collect();
        Ok(Response::GitBranches { branches })
    }

    async fn git_worktrees(&self, target: GitTarget) -> Result<Response, RpcError> {
        let repo = self.open_repository(&target).await?;
        let worktrees = repo
            .worktrees()
            .await
            .map_err(git_error)?
            .into_iter()
            .map(|worktree| GitWorktree {
                path: path_string(&worktree.path),
                branch: worktree.branch,
                main: worktree.main,
                bare: worktree.bare,
            })
            .collect();
        Ok(Response::GitWorktrees { worktrees })
    }

    async fn require_thread(&self, id: &ThreadId) -> Result<StoredThread, RpcError> {
        self.store
            .get_thread(id.clone())
            .await
            .map_err(store_error)?
            .ok_or_else(|| RpcError::not_found(format!("no thread {id}")))
    }

    async fn open_repository(&self, target: &GitTarget) -> Result<Repository, RpcError> {
        let path = match target {
            GitTarget::Thread { thread_id } => {
                PathBuf::from(self.require_thread(thread_id).await?.summary.cwd)
            }
            GitTarget::Path { path } => {
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err(RpcError::invalid_input("Git paths must be absolute"));
                }
                path
            }
        };
        require_directory(&path).await?;
        Repository::open(&path).await.map_err(git_error)
    }
}

async fn require_directory(path: &Path) -> Result<(), RpcError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| files::path_error("accessing", path, &error))?;
    if !metadata.is_dir() {
        return Err(RpcError::invalid_input(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn checkout_root(repo: &Repository) -> Result<String, RpcError> {
    let checkout = repo
        .checkout()
        .ok_or_else(|| RpcError::invalid_input("repository has no working tree"))?;
    Ok(path_string(checkout))
}

fn diff_filter(path: Option<String>) -> Result<Option<PathBuf>, RpcError> {
    path.map(|raw| {
        let relative = files::relative_path(&raw)?;
        if relative.as_os_str().is_empty() {
            return Err(RpcError::invalid_input("diff path must not be empty"));
        }
        Ok(relative)
    })
    .transpose()
}

fn status_files(status: viz_git::Status) -> Vec<GitFileStatus> {
    let convert = |file: viz_git::ChangedFile, staged: bool| GitFileStatus {
        path: path_string(&file.path),
        previous_path: file.previous_path.as_deref().map(path_string),
        status: change_kind(file.state),
        staged,
    };
    status
        .staged
        .into_iter()
        .map(|file| convert(file, true))
        .chain(status.unstaged.into_iter().map(|file| convert(file, false)))
        .chain(status.untracked.into_iter().map(|path| GitFileStatus {
            path: path_string(&path),
            previous_path: None,
            status: GitChangeKind::Untracked,
            staged: false,
        }))
        .collect()
}

const fn change_kind(state: viz_git::FileState) -> GitChangeKind {
    match state {
        viz_git::FileState::Added => GitChangeKind::Added,
        viz_git::FileState::Modified => GitChangeKind::Modified,
        viz_git::FileState::Deleted => GitChangeKind::Deleted,
        viz_git::FileState::Renamed => GitChangeKind::Renamed,
        viz_git::FileState::Copied => GitChangeKind::Copied,
        viz_git::FileState::TypeChanged => GitChangeKind::TypeChanged,
        viz_git::FileState::Conflicted => GitChangeKind::Conflicted,
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn worktrees_error(error: WorktreesError) -> RpcError {
    match error {
        WorktreesError::Git(error) => git_error(error),
        WorktreesError::Io(error) => RpcError::internal(error.to_string()),
        WorktreesError::InvalidInput(message) => RpcError::invalid_input(message),
        WorktreesError::Conflict(message) => RpcError::conflict(message),
    }
}

fn fork_error(error: ForkError) -> RpcError {
    match error {
        ForkError::Store(error) => store_error(error),
        ForkError::Threads(error) => threads_error(error),
        ForkError::Worktrees(error) => worktrees_error(error),
    }
}

fn threads_error(error: ThreadsError) -> RpcError {
    match error {
        ThreadsError::Store(StoreError::Invalid(message)) | ThreadsError::Conflict(message) => {
            RpcError::conflict(message)
        }
        ThreadsError::Store(error) => store_error(error),
        ThreadsError::Acp(error) => RpcError::unavailable(error.to_string()),
        ThreadsError::NoQuestion(id) => RpcError::not_found(format!("no pending question {id}")),
        ThreadsError::InvalidAnswer(message) => RpcError::invalid_input(message),
        ThreadsError::Execution(message) => RpcError::internal(message),
        ThreadsError::Closed => RpcError::unavailable("thread executor stopped"),
    }
}

fn agent_error(error: agents::Error) -> RpcError {
    match error {
        agents::Error::Config(error) => RpcError::internal(error.to_string()),
        agents::Error::Endpoint(error) => RpcError::invalid_input(error.to_string()),
        agents::Error::Store(error) => store_error(error),
        agents::Error::Threads(error) => threads_error(error),
        agents::Error::Worktrees(error) => worktrees_error(error),
        agents::Error::Rpc(error) => error,
        agents::Error::InvalidInput(message) => RpcError::invalid_input(message),
        agents::Error::NotFound(message) => RpcError::not_found(message),
        agents::Error::Unavailable(message) => RpcError::unavailable(message),
        agents::Error::Internal(message) => RpcError::internal(message),
    }
}

fn subscriptions_error(error: SubscriptionsError) -> RpcError {
    match error {
        SubscriptionsError::Closed => RpcError::unavailable(error.to_string()),
    }
}

fn store_error(error: StoreError) -> RpcError {
    match error {
        StoreError::NoThread(id) => RpcError::not_found(format!("no thread {id}")),
        StoreError::NoTurn(id) => RpcError::not_found(format!("no turn {id}")),
        StoreError::Invalid(message) => RpcError::invalid_input(message),
        other @ (StoreError::Open { .. }
        | StoreError::Migrate(_)
        | StoreError::Database(_)
        | StoreError::Json(_)
        | StoreError::Corrupt(_)) => RpcError::internal(other.to_string()),
    }
}

fn git_error(error: viz_git::Error) -> RpcError {
    match error {
        error @ (viz_git::Error::NotRepository
        | viz_git::Error::Bare
        | viz_git::Error::Invalid(_)) => RpcError::invalid_input(error.to_string()),
        error @ (viz_git::Error::BranchCheckedOut(_) | viz_git::Error::WorktreeExists) => {
            RpcError::conflict(error.to_string())
        }
        other
        @ (viz_git::Error::Git { .. }
        | viz_git::Error::Io(_)
        | viz_git::Error::Worker(_)
        | viz_git::Error::Cancelled) => RpcError::internal(other.to_string()),
    }
}
