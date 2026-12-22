//! The shared atomic thread creation path for launches, children, and forks.

use std::path::Path;

use viz_git::Repository;
use viz_protocol::{Event, RpcError, ThreadId, TurnId, TurnOrigin};

use super::{Threads, ThreadsError};
use crate::{
    store::{
        ChildLink, CreateKind, NewThread, Store, StoreError, StoredThread, ThreadCreate,
        ThreadCreated, TurnCompletion,
    },
    worktrees::{CreatedWorktree, ManagedWorktrees},
};

/// What kind of thread creation the shared launch path should perform.
#[derive(Debug, Clone)]
pub enum LaunchTarget {
    Thread,
    Child {
        dedup_key: Option<String>,
    },
    Fork {
        source: ThreadId,
        up_to_seq: Option<i64>,
    },
}

/// One validated request for the shared atomic thread creation path.
#[derive(Debug, Clone)]
pub struct Launch {
    pub thread: NewThread,
    pub worktree_branch: Option<String>,
    pub prompt: Option<String>,
    pub attachments: Vec<viz_protocol::AttachmentInput>,
    pub turn_id: Option<TurnId>,
    pub target: LaunchTarget,
}

/// Result of the shared thread creation path.
pub enum Launched {
    Thread(Box<StoredThread>),
    Child(ChildLink),
}

struct PreparedThread {
    thread: NewThread,
    created: Option<CreatedWorktree>,
}

impl Threads {
    async fn prepare_thread(
        &self,
        mut thread: NewThread,
        worktree_branch: Option<String>,
        adopt_managed: bool,
    ) -> Result<PreparedThread, RpcError> {
        let raw = thread.cwd.clone();
        let path = Path::new(&raw);
        if !path.is_absolute() {
            return Err(RpcError::invalid_input(
                "working directory must be an absolute path",
            ));
        }
        crate::files::require_directory(path).await?;
        let path = tokio::fs::canonicalize(path)
            .await
            .map_err(|error| crate::files::path_error("resolving", path, &error))?;
        let cwd = path.to_string_lossy().into_owned();
        let created = if let Some(branch) = worktree_branch {
            let created = self.settings.worktrees.create(&cwd, &branch).await?;
            let worktree = tokio::fs::canonicalize(&created.path)
                .await
                .map_err(|error| crate::files::path_error("resolving", &created.path, &error))?;
            let repository =
                tokio::fs::canonicalize(&created.repository)
                    .await
                    .map_err(|error| {
                        crate::files::path_error("resolving", &created.repository, &error)
                    })?;
            thread.cwd = worktree.to_string_lossy().into_owned();
            thread.repo = repository.to_string_lossy().into_owned();
            thread.worktree = Some(thread.cwd.clone());
            Some(created)
        } else {
            if adopt_managed && let Some(managed) = self.settings.worktrees.managed_path(&path) {
                let threads = self.store.list_threads().await.map_err(RpcError::from)?;
                if !ManagedWorktrees::references_any(&threads, &managed) {
                    thread.worktree = Some(managed.to_string_lossy().into_owned());
                }
            }
            thread.repo = Repository::main_root(&path)
                .await
                .map_err(crate::api::git_error)?
                .map_or_else(
                    || cwd.clone(),
                    |root| {
                        std::fs::canonicalize(&root)
                            .unwrap_or(root)
                            .to_string_lossy()
                            .into_owned()
                    },
                );
            thread.cwd = cwd;
            None
        };
        Ok(PreparedThread { thread, created })
    }

    /// Creates a thread, attachments, optional initial running turn, child
    /// link, or fork transcript through one atomic Store transaction.
    ///
    /// # Errors
    /// Returns an RPC error when validation, worktree creation, or storage
    /// fails.
    #[expect(
        clippy::too_many_lines,
        reason = "one creation path validates, prepares, commits, and starts the initial turn"
    )]
    pub async fn create(&self, launch: Launch) -> Result<Launched, RpcError> {
        let Launch {
            thread,
            worktree_branch,
            prompt,
            attachments,
            turn_id,
            target,
        } = launch;
        if prompt.is_none() && !attachments.is_empty() {
            return Err(RpcError::invalid_input(
                "attachments require an initial prompt",
            ));
        }
        let attachments = Store::validate_attachments(&attachments)?;
        if let Some(turn_id) = &turn_id
            && let Some(existing) = self.store.turn(turn_id).await?
            && existing.thread_id != thread.id
        {
            return Err(ThreadsError::Conflict(format!(
                "turn {turn_id} belongs to another thread"
            ))
            .into());
        }
        if matches!(target, LaunchTarget::Thread)
            && let Some(existing) = self.store.get_thread(thread.id.clone()).await?
        {
            if existing.summary.parent != thread.parent {
                return Err(ThreadsError::Conflict(format!(
                    "thread {} already exists with a different parent",
                    thread.id
                ))
                .into());
            }
            if let Some(turn_id) = &turn_id {
                if self
                    .store
                    .turn(turn_id)
                    .await?
                    .is_none_or(|turn| turn.thread_id != thread.id)
                {
                    return Err(ThreadsError::Conflict(format!(
                        "thread {} exists without initial turn {turn_id}",
                        thread.id
                    ))
                    .into());
                }
            } else if prompt.is_some() {
                return Err(ThreadsError::Conflict(format!(
                    "thread {} already exists without a verifiable initial turn",
                    thread.id
                ))
                .into());
            }
            if prompt.is_some()
                && let Err(error) = self.drain(existing.summary.id.clone()).await
            {
                tracing::warn!(%error, thread = %existing.summary.id, "draining retried launch");
            }
            return Ok(Launched::Thread(Box::new(existing)));
        }
        let _resolved = self
            .settings
            .catalog
            .resolve(thread.harness.as_deref(), &thread.settings)
            .await
            .map_err(RpcError::from)?;
        let reservation = match &turn_id {
            Some(turn_id) => Some(self.pending_turn_ids.reserve(turn_id)?),
            None => None,
        };
        let origin = if thread.parent.is_some() {
            TurnOrigin::Agent
        } else {
            TurnOrigin::User
        };
        let is_child = matches!(target, LaunchTarget::Child { .. });
        let is_thread = matches!(target, LaunchTarget::Thread);
        let existing = is_thread && self.store.get_thread(thread.id.clone()).await?.is_some();
        let prepared = if existing {
            PreparedThread {
                thread,
                created: None,
            }
        } else {
            let adopt_managed = is_thread && thread.parent.is_none();
            self.prepare_thread(thread, worktree_branch, adopt_managed)
                .await?
        };
        let kind = match target {
            LaunchTarget::Thread => CreateKind::Thread,
            LaunchTarget::Child { dedup_key } => CreateKind::Child { dedup_key },
            LaunchTarget::Fork { source, up_to_seq } => CreateKind::Fork { source, up_to_seq },
        };
        let created = {
            let _reservation = reservation;
            self.store
                .create_thread(ThreadCreate {
                    thread: prepared.thread,
                    attachments,
                    prompt: prompt.clone(),
                    turn_id,
                    origin,
                    kind,
                })
                .await
        };
        match created {
            Err(error) => {
                discard_created(prepared.created.as_ref()).await;
                Err(error.into())
            }
            Ok(ThreadCreated::Created { thread, child }) => {
                let id = child.as_ref().map_or_else(
                    || thread.summary.id.clone(),
                    |link| link.child.thread_id.clone(),
                );
                if prompt.is_some()
                    && let Err(error) = self.drain(id.clone()).await
                    && let Err(fail_error) = self.fail_initial_turn(id.clone(), &error).await
                {
                    tracing::warn!(%fail_error, thread = %id, "failing initial turn");
                }
                let summary = match self.store.get_thread(id).await {
                    Ok(Some(stored)) => stored.summary,
                    Ok(None) | Err(_) => thread.summary.clone(),
                };
                self.publish(Event::ThreadSummaryUpserted(summary));
                if is_child {
                    let child = child.ok_or_else(|| {
                        RpcError::internal("child creation returned no child link")
                    })?;
                    Ok(Launched::Child(child))
                } else {
                    Ok(Launched::Thread(Box::new(thread)))
                }
            }
            Ok(ThreadCreated::Existing(thread)) => {
                discard_created(prepared.created.as_ref()).await;
                if prompt.is_some()
                    && let Err(error) = self.drain(thread.summary.id.clone()).await
                {
                    tracing::warn!(%error, thread = %thread.summary.id, "draining retried launch");
                }
                Ok(Launched::Thread(Box::new(thread)))
            }
            Ok(ThreadCreated::ExistingChild(link)) => {
                discard_created(prepared.created.as_ref()).await;
                if prompt.is_some()
                    && let Err(error) = self.drain(link.child.thread_id.clone()).await
                {
                    tracing::warn!(%error, thread = %link.child.thread_id, "draining retried child");
                }
                Ok(Launched::Child(link))
            }
        }
    }

    async fn fail_initial_turn(
        &self,
        id: ThreadId,
        error: &ThreadsError,
    ) -> Result<(), StoreError> {
        let Some(started) = self.store.running_turn(id).await? else {
            return Ok(());
        };
        let _finished = self
            .store
            .finish_turn(
                started.summary.id,
                TurnCompletion::Failed {
                    error: format!("could not start initial turn: {error}"),
                },
                None,
            )
            .await?;
        Ok(())
    }
}

async fn discard_created(created: Option<&CreatedWorktree>) {
    if let Some(created) = created {
        created.discard().await;
    }
}
