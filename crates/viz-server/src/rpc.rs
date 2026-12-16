//! Dispatch over the typed JSON RPC protocol.

use std::path::{Path, PathBuf};

use viz_git::Repository;
use viz_protocol::{
    BotInfo, EntryCursor, GitBranch, GitChangeKind, GitDiff, GitFileStatus, GitStatus, GitTarget,
    GitWorktree, Hello, PROTOCOL_VERSION, Patch, Request, Response, RpcError, ThreadDetail,
    ThreadId, Timer, TimerId, TurnStatus, WorkspaceSnapshot,
};

use crate::{
    files,
    store::{Store, StoreError, StoredThread, ThreadPatch},
    threads::Threads,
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
}

impl Rpc {
    /// Builds a dispatcher over the server's store and static catalog.
    pub const fn new(store: Store, environment: String, pinned_repos: Vec<String>) -> Self {
        Self {
            store,
            environment,
            pinned_repos,
            threads: Threads,
        }
    }

    /// Routes one wire request to its handler.
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch match over every protocol request"
    )]
    pub async fn handle(&self, request: Request) -> Result<Response, RpcError> {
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
            Request::ThreadLaunch { .. } => Err(self.threads.not_implemented("thread.launch")),
            Request::ThreadGet { id } => {
                let stored = self.require_thread(&id).await?;
                self.thread_response(stored).await
            }
            Request::ThreadEntries { id, cursor, limit } => {
                self.thread_entries(id, cursor, limit).await
            }
            Request::ThreadSend { .. } => Err(self.threads.not_implemented("thread.send")),
            Request::ThreadStop { .. } => Err(self.threads.not_implemented("thread.stop")),
            Request::ThreadSteer { .. } => Err(self.threads.not_implemented("thread.steer")),
            Request::ThreadUpdate {
                id,
                title,
                archived,
                unread,
                harness,
                model,
                options,
            } => {
                let patch = ThreadPatch {
                    title,
                    archived,
                    unread,
                    harness,
                    model,
                    options,
                    session_id: Patch::Unchanged,
                };
                let stored = self
                    .store
                    .update_thread(id, patch)
                    .await
                    .map_err(store_error)?;
                self.thread_response(stored).await
            }
            Request::ThreadMove { id, cwd } => self.thread_move(id, cwd).await,
            Request::ThreadFork { .. } => Err(self.threads.not_implemented("thread.fork")),
            Request::ThreadDelete { id } => {
                if self
                    .store
                    .delete_thread(id.clone())
                    .await
                    .map_err(store_error)?
                {
                    Ok(Response::Ok)
                } else {
                    Err(RpcError::not_found(format!("no thread {id}")))
                }
            }
            Request::ThreadWait { .. } => Err(self.threads.not_implemented("thread.wait")),
            Request::ThreadCancelQueued { id, turn_id } => {
                self.require_thread(&id).await?;
                match self.store.cancel_queued_turn(id, turn_id).await {
                    Ok(()) => Ok(Response::Ok),
                    Err(StoreError::Invalid(message)) => Err(RpcError::conflict(message)),
                    Err(error) => Err(store_error(error)),
                }
            }
            Request::ThreadSubscribe { .. } => {
                Err(self.threads.not_implemented("thread.subscribe"))
            }
            Request::ThreadUnsubscribe { .. } => {
                Err(self.threads.not_implemented("thread.unsubscribe"))
            }
            Request::QuestionAnswer { .. } => Err(self.threads.not_implemented("question.answer")),
            Request::AgentSpawn { .. } => Err(self.threads.not_implemented("agent.spawn")),
            Request::AgentList { .. } => Err(self.threads.not_implemented("agent.list")),
            Request::AgentShow { .. } => Err(self.threads.not_implemented("agent.show")),
            Request::AgentSend { .. } => Err(self.threads.not_implemented("agent.send")),
            Request::AgentWait { .. } => Err(self.threads.not_implemented("agent.wait")),
            Request::AgentAnswer { .. } => Err(self.threads.not_implemented("agent.answer")),
            Request::AgentCancel { .. } => Err(self.threads.not_implemented("agent.cancel")),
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
                let timer = self
                    .store
                    .add_timer(Timer {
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
                    .store
                    .delete_timer(id.clone())
                    .await
                    .map_err(store_error)?
                {
                    Ok(Response::Ok)
                } else {
                    Err(RpcError::not_found(format!("no timer {id}")))
                }
            }
        }
    }

    async fn workspace_snapshot(&self) -> Result<Response, RpcError> {
        let threads = self.store.list_threads().await.map_err(store_error)?;
        let bots = threads
            .iter()
            .filter_map(|thread| {
                let handle = thread.bot.as_deref()?;
                Some(BotInfo {
                    handle: handle.to_owned(),
                    name: handle.to_owned(),
                    home_thread: thread.id.clone(),
                    avatar: None,
                    discord_connected: false,
                })
            })
            .collect();
        Ok(Response::WorkspaceSnapshot(WorkspaceSnapshot {
            threads,
            pinned_repos: self.pinned_repos.clone(),
            harnesses: Vec::new(),
            bots,
        }))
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
        let stored = self
            .store
            .move_thread(id, &cwd, &repo)
            .await
            .map_err(store_error)?;
        self.thread_response(stored).await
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

    async fn thread_response(&self, stored: StoredThread) -> Result<Response, RpcError> {
        let turns = self
            .store
            .active_turns(stored.summary.id.clone())
            .await
            .map_err(store_error)?;
        let mut running_turn = None;
        let mut queued_turns = Vec::new();
        for turn in turns {
            if turn.status == TurnStatus::Running {
                running_turn = Some(turn);
            } else {
                queued_turns.push(turn);
            }
        }
        Ok(Response::Thread(Box::new(ThreadDetail {
            summary: stored.summary,
            options: stored.options,
            available_options: Vec::new(),
            commands: Vec::new(),
            pending_question: None,
            running_turn,
            queued_turns,
        })))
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
        error @ (viz_git::Error::NotRepository | viz_git::Error::Bare) => {
            RpcError::invalid_input(error.to_string())
        }
        other @ (viz_git::Error::Git { .. }
        | viz_git::Error::Io(_)
        | viz_git::Error::Worker(_)
        | viz_git::Error::Invalid(_)) => RpcError::internal(other.to_string()),
    }
}
