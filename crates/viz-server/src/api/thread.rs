//! Thread lifecycle, transcript, wait, and question RPC handlers.

use std::{path::Path, time::Duration};

use viz_git::Repository;
use viz_protocol::{Response, RpcError, ThreadId, TurnOrigin, methods};

use super::{Rpc, git_error};
use crate::{
    files,
    store::{NewThread, StoredThread, ThreadPatch},
    threads::{Launch, LaunchTarget, Launched},
};

const DEFAULT_ENTRY_LIMIT: u32 = 100;

impl Rpc {
    pub(super) async fn thread_launch(
        &self,
        params: methods::ThreadLaunch,
    ) -> Result<Response, RpcError> {
        let mut thread = NewThread::new(params.cwd, "");
        if let Some(id) = params.thread_id {
            thread.id = id;
        }
        thread.title = params.title.unwrap_or_default();
        thread.harness = params.harness;
        thread.settings = params.settings;
        thread.parent = params.parent;
        let launched = self
            .threads
            .create(Launch {
                thread,
                worktree_branch: params.worktree_branch,
                prompt: params.prompt,
                attachments: params.attachments,
                turn_id: params.turn_id,
                target: LaunchTarget::Thread,
            })
            .await?;
        self.thread_detail(launched_thread(launched)?.summary.id)
            .await
    }

    pub(super) async fn thread_get(
        &self,
        params: methods::ThreadGet,
    ) -> Result<Response, RpcError> {
        self.thread_detail(params.id).await
    }

    pub(super) async fn thread_entries(
        &self,
        params: methods::ThreadEntries,
    ) -> Result<Response, RpcError> {
        self.require_thread(&params.id).await?;
        let page = self
            .store
            .read_entries(
                params.id,
                params.cursor,
                params.limit.unwrap_or(DEFAULT_ENTRY_LIMIT),
            )
            .await?;
        Ok(Response::Entries(page))
    }

    pub(super) async fn thread_send(
        &self,
        params: methods::ThreadSend,
    ) -> Result<Response, RpcError> {
        let outcome = self
            .threads
            .send_prompt(
                params.id,
                params.text,
                params.attachments,
                TurnOrigin::User,
                params.turn_id,
            )
            .await?;
        Ok(Response::Send(outcome))
    }

    pub(super) async fn thread_stop(
        &self,
        params: methods::ThreadStop,
    ) -> Result<Response, RpcError> {
        self.threads.stop(params.id).await?;
        Ok(Response::Ok)
    }

    pub(super) async fn thread_update(
        &self,
        params: methods::ThreadUpdate,
    ) -> Result<Response, RpcError> {
        let id = params.id.clone();
        let patch = ThreadPatch {
            title: params.title,
            archived: params.archived,
            unread: params.unread,
            harness: params.harness,
            settings: params.settings,
        };
        self.threads.update(id.clone(), patch).await?;
        self.thread_detail(id).await
    }

    pub(super) async fn thread_move(
        &self,
        params: methods::ThreadMove,
    ) -> Result<Response, RpcError> {
        let id = params.id;
        let cwd = params.cwd;
        let path = Path::new(&cwd);
        if !path.is_absolute() {
            return Err(RpcError::invalid_input(
                "working directory must be an absolute path",
            ));
        }
        files::require_directory(path).await?;
        let path = tokio::fs::canonicalize(path)
            .await
            .map_err(|error| files::path_error("resolving", path, &error))?;
        let cwd = path.to_string_lossy().into_owned();
        if self.worktrees.contains(&path) {
            let current = self.require_thread(&id).await?;
            let owned = current
                .summary
                .worktree
                .as_deref()
                .is_some_and(|worktree| path.starts_with(worktree));
            if !owned {
                return Err(RpcError::conflict(
                    "managed worktrees cannot be acquired by move",
                ));
            }
        }
        let repo = Repository::main_root(&path)
            .await
            .map_err(git_error)?
            .map_or_else(
                || cwd.clone(),
                |root| {
                    std::fs::canonicalize(&root)
                        .unwrap_or(root)
                        .to_string_lossy()
                        .into_owned()
                },
            );
        self.threads.move_thread(id.clone(), cwd, repo).await?;
        self.thread_detail(id).await
    }

    pub(super) async fn thread_fork(
        &self,
        params: methods::ThreadFork,
    ) -> Result<Response, RpcError> {
        let source = self.require_thread(&params.id).await?;
        let mut thread = NewThread::new(source.summary.cwd.clone(), source.summary.repo);
        thread.title = params.title.unwrap_or_else(|| source.summary.title.clone());
        thread.harness = source.summary.harness;
        thread.settings = source.summary.settings;
        let launched = self
            .threads
            .create(Launch {
                thread,
                worktree_branch: params.worktree_branch,
                prompt: None,
                attachments: Vec::new(),
                turn_id: None,
                target: LaunchTarget::Fork {
                    source: params.id,
                    up_to_seq: params.up_to_seq,
                },
            })
            .await?;
        self.thread_detail(launched_thread(launched)?.summary.id)
            .await
    }

    pub(super) async fn thread_delete(
        &self,
        params: methods::ThreadDelete,
    ) -> Result<Response, RpcError> {
        let id = params.id;
        let stored = self.require_thread(&id).await?;
        let _guard = self.worktree_delete.lock().await;
        if !self.threads.delete_thread(id.clone()).await? {
            return Err(RpcError::not_found(format!("no thread {id}")));
        }
        let remaining = self.store.list_threads().await?;
        let outcome = self
            .worktrees
            .after_thread_deleted(&stored.summary, &remaining)
            .await;
        Ok(Response::ThreadDeleted(outcome))
    }

    pub(super) async fn thread_wait(
        &self,
        params: methods::ThreadWait,
    ) -> Result<Response, RpcError> {
        let timeout = params.timeout_ms.map(Duration::from_millis);
        Ok(Response::Wait {
            outcome: self.threads.wait(params.id, timeout).await?,
        })
    }

    pub(super) async fn thread_wait_turn(
        &self,
        params: methods::ThreadWaitTurn,
    ) -> Result<Response, RpcError> {
        let timeout = params.timeout_ms.map(Duration::from_millis);
        Ok(Response::Wait {
            outcome: self
                .threads
                .wait_turn(params.id, params.turn_id, timeout)
                .await?,
        })
    }

    pub(super) async fn question_answer(
        &self,
        params: methods::QuestionAnswer,
    ) -> Result<Response, RpcError> {
        self.threads
            .answer_question(params.thread_id, params.request_id, params.answer)
            .await?;
        Ok(Response::Ok)
    }

    pub(super) async fn attachment_get(
        &self,
        params: methods::AttachmentGet,
    ) -> Result<Response, RpcError> {
        self.store
            .get_attachment(params.thread_id.clone(), &params.digest)
            .await?
            .map(Response::Attachment)
            .ok_or_else(|| {
                RpcError::not_found(format!(
                    "no attachment {} for thread {}",
                    params.digest, params.thread_id
                ))
            })
    }

    async fn thread_detail(&self, id: ThreadId) -> Result<Response, RpcError> {
        self.threads
            .detail(id)
            .await
            .map(|detail| Response::Thread(Box::new(detail)))
            .map_err(RpcError::from)
    }
}

fn launched_thread(launched: Launched) -> Result<StoredThread, RpcError> {
    match launched {
        Launched::Thread(thread) => Ok(*thread),
        Launched::Child(_) => Err(RpcError::internal("thread creation returned a child link")),
    }
}
