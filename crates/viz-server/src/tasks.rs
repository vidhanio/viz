//! Durable delegation endpoints. The supervisor runs persisted work from the
//! store.

mod delivery;
mod drive;
pub(crate) mod store;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    sync::{Mutex as AsyncMutex, Notify, broadcast},
    task::JoinHandle,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    CancelTask, ClearTasks, Cleared, DelegateInput, DelegateTask, DeleteTask, Empty, ListTasks,
    TaskId, TaskList, TaskResult, TaskStatus, TaskStatusRequest, TaskStatusResult,
    peer::ReceiveTask,
};

use self::store::{New, Stored, find_request, is_stopping};
use crate::{
    environments::Peers,
    error::Error,
    rpc::handlers,
    wire::{RunId, Task, ThreadId},
    workspace::{
        LocalDelegation, Workspace, active_run_from,
        decisions::tasks::{self as decisions, Command, Delegator, Rejection, is_settled},
        sql,
    },
};

const POLL: Duration = Duration::from_secs(1);
const ADMISSION_GRACE: Duration = Duration::from_millis(500);
const DEFAULT_WAIT: u64 = 30_000;
const MAX_WAIT: u64 = 120_000;

pub(crate) struct Tasks {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    changed: broadcast::Sender<()>,
    scan: Arc<Notify>,
    shutdown: CancellationToken,
    /// Serializes a cancellation's entry-only decision against delivery of its
    /// descendants.
    delivery: AsyncMutex<()>,
    /// Tasks whose delegating call is still waiting to see them admitted. A
    /// refusal the call itself reports is not delivered again.
    awaited: Mutex<HashSet<TaskId>>,
}

/// Keeps a task in [`Tasks::awaited`].
struct Awaited {
    tasks: Arc<Tasks>,
    id: TaskId,
}

impl Drop for Awaited {
    fn drop(&mut self) {
        self.tasks
            .awaited
            .lock()
            .expect("workspace lock poisoned")
            .remove(&self.id);
        let _ = self.tasks.changed.send(());
    }
}

impl std::fmt::Debug for Tasks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Tasks").finish_non_exhaustive()
    }
}

handlers! {
    Arc<Tasks> {
        ListTasks, |tasks, ListTasks { parent }| {
            let rev = tasks.workspace.revision();
            Ok(TaskList { rev, tasks: tasks.list(parent).await? })
        }
        DelegateTask, |tasks, ctx, DelegateTask { parent, input }| {
            Ok(TaskResult { task: tasks.delegate(&ctx.principal.key(), parent, None, input).await? })
        }
        TaskStatusRequest, |tasks, TaskStatusRequest { task, wait, timeout_ms }| {
            tasks.status(&task, None, wait, timeout_ms).await
        }
        CancelTask, |tasks, CancelTask { task }| {
            Ok(TaskResult { task: tasks.cancel(&task, None).await? })
        }
        DeleteTask, |tasks, DeleteTask { task }| {
            tasks.delete(&task, None).await?;
            Ok(Empty {})
        }
        ClearTasks, |tasks, ClearTasks { parent }| {
            Ok(Cleared { count: tasks.clear(parent).await? })
        }
    }
}

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
enum Job {
    Task(TaskId),
    FollowUp {
        environment: String,
        task: TaskId,
        run: RunId,
    },
    Stop {
        thread: ThreadId,
        run: RunId,
    },
}

impl Tasks {
    pub(crate) fn new(workspace: Arc<Workspace>, peers: Arc<Peers>) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            peers,
            changed: broadcast::channel(64).0,
            scan: Arc::new(Notify::new()),
            shutdown: CancellationToken::new(),
            delivery: AsyncMutex::new(()),
            awaited: Mutex::default(),
        })
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }

    pub(crate) fn resume(self: &Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(Arc::clone(self).supervise())
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) async fn list(&self, parent: Option<ThreadId>) -> Result<Vec<Task>, Error> {
        let stored = self
            .workspace
            .db
            .orm_read(move |db| Box::pin(async move { store::list_tasks(db, parent).await }))
            .await?;
        Ok(stored.into_iter().map(|task| self.task(task)).collect())
    }

    pub(crate) async fn delegate(
        self: &Arc<Self>,
        principal_key: &str,
        parent: ThreadId,
        turn: Option<RunId>,
        input: DelegateInput,
    ) -> Result<Task, Error> {
        let environment = input
            .environment
            .clone()
            .unwrap_or_else(|| self.peers.local.clone());
        if environment != self.peers.local && self.peers.get(&environment).is_none() {
            return Err(Rejection::UnknownEnvironment(environment).into());
        }
        decisions::validate_request(&input.text)?;
        let title = decisions::title(input.title.as_deref(), &input.text)?;
        if let Some(request_id) = input.request_id.clone()
            && let Some(id) = self
                .workspace
                .db
                .orm_read(move |db| {
                    Box::pin(async move { find_request(db, parent, request_id.as_str()).await })
                })
                .await?
        {
            return self.admitted(&id, parent).await;
        }
        let attachments = self
            .workspace
            .prepare_delegated_attachments(principal_key, parent, input.attachments.clone())
            .await?;
        if environment == self.peers.local {
            let (stored, created) = self
                .workspace
                .admit_local(LocalDelegation {
                    parent,
                    turn,
                    title,
                    input,
                    attachments,
                })
                .await?;
            if created {
                let _ = self.changed.send(());
                self.scan.notify_one();
            }
            return Ok(self.task(stored));
        }
        self.delegate_remote(parent, turn, environment, title, input, attachments)
            .await
    }

    async fn delegate_remote(
        self: &Arc<Self>,
        parent: ThreadId,
        turn: Option<RunId>,
        environment: String,
        title: String,
        input: DelegateInput,
        attachments: Vec<viz_protocol::peer::PeerAttachment>,
    ) -> Result<Task, Error> {
        let environment_for_wake = environment.clone();
        let local_env = self.peers.local.clone();
        let tasks = Arc::clone(self);
        let (id, awaited, created) = self
            .workspace
            .db
            .orm_write(async move |mut db| {
                let (id, created) = sql::orm_transaction(&mut db, async |tx| {
                    let prior = if let Some(request_id) = input
                        .request_id
                        .as_ref()
                        .map(viz_protocol::IdempotencyKey::as_str)
                    {
                        find_request(tx, parent, request_id).await?
                    } else {
                        None
                    };
                    if let Some(id) = prior {
                        return Ok((id, false));
                    }
                    let active = active_run_from(tx, parent).await?;
                    let stopping = match active {
                        Some(run) => is_stopping(tx, parent, run).await?,
                        None => false,
                    };
                    let parent_run = decisions::open(Delegator { active, stopping }, turn)?;
                    let id = TaskId::new();
                    let payload = serde_json::to_string(&ReceiveTask {
                        task: id,
                        origin_environment: local_env,
                        parent,
                        thread: input.thread,
                        target: input.placement,
                        title: input.title,
                        text: input.text,
                        attachments,
                    })?;
                    store::insert(
                        tx,
                        New {
                            id: &id,
                            parent,
                            parent_run,
                            environment: &environment,
                            title: &title,
                            payload: &payload,
                            request_id: input
                                .request_id
                                .as_ref()
                                .map(viz_protocol::IdempotencyKey::as_str),
                        },
                    )
                    .await?;
                    Ok((id, true))
                })
                .await?;
                let awaited = (created && turn.is_some()).then(|| hold_admission(&tasks, &id));
                if created {
                    tasks.signal_upsert(&id, Some(parent));
                    tasks.scan.notify_one();
                }
                Ok((id, awaited, created))
            })
            .await?;
        if created {
            self.peers.wake(&environment_for_wake);
        }
        let task = self.admitted(&id, parent).await?;
        if awaited.is_some() && task.thread.is_none() && task.status == TaskStatus::Failed {
            self.apply(&id, Command::Seen).await?;
        }
        drop(awaited);
        Ok(task)
    }

    fn held(&self, id: &TaskId) -> bool {
        self.awaited
            .lock()
            .expect("workspace lock poisoned")
            .contains(id)
    }

    /// Remove a settled task from its parent's list.
    pub(crate) async fn delete(
        &self,
        task: &TaskId,
        parent: Option<ThreadId>,
    ) -> Result<(), Error> {
        let task_owned = *task;
        let changed = self.changed.clone();
        self.workspace
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let stored = store::read_task(tx, task_owned, parent).await?;
                        store::save_task(tx, task_owned, decisions::dismiss(&stored.state)?)
                            .await?;
                        Ok(stored.parent)
                    })
                },
                move |ws, &owner| {
                    let _ = changed.send(());
                    ws.task_removed(task_owned, Some(owner));
                },
            )
            .await?;
        Ok(())
    }

    /// Remove every removable task from a thread's list.
    pub(crate) async fn clear(&self, parent: ThreadId) -> Result<usize, Error> {
        let changed = self.changed.clone();
        let removed: Vec<TaskId> = self
            .workspace
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let mut removed = Vec::new();
                        for task in store::list_tasks(tx, Some(parent)).await? {
                            if let Ok(next) = decisions::dismiss(&task.state) {
                                store::save_task(tx, task.id, next).await?;
                                removed.push(task.id);
                            }
                        }
                        Ok(removed)
                    })
                },
                move |ws, removed| {
                    if !removed.is_empty() {
                        let _ = changed.send(());
                        for &task in removed {
                            ws.emit_entity(crate::workspace::EntityChange::TaskRemoved(task));
                        }
                        ws.emit_entity(crate::workspace::EntityChange::ThreadUpsert(parent));
                    }
                },
            )
            .await?;
        Ok(removed.len())
    }

    pub(crate) async fn status(
        &self,
        task: &TaskId,
        parent: Option<ThreadId>,
        wait: bool,
        timeout_ms: Option<u64>,
    ) -> Result<TaskStatusResult, Error> {
        let timeout_ms = timeout_ms.unwrap_or(DEFAULT_WAIT);
        if timeout_ms > MAX_WAIT {
            return Err(Error::invalid("task wait is limited to 120 seconds"));
        }
        if !wait {
            return Ok(TaskStatusResult {
                task: self.read(task, parent).await?,
                timed_out: false,
            });
        }
        self.wait_for(task, parent, Duration::from_millis(timeout_ms), |task| {
            is_settled(task.status)
        })
        .await
    }

    pub(crate) async fn cancel(
        &self,
        task: &TaskId,
        parent: Option<ThreadId>,
    ) -> Result<Task, Error> {
        let task_owned = *task;
        let current = self
            .workspace
            .db
            .orm_read(move |db| {
                Box::pin(async move { store::read_task(db, task_owned, parent).await })
            })
            .await?;
        if is_settled(current.state.status) {
            return Ok(self.task(current));
        }
        self.apply(task, Command::Cancel).await?;
        if current.environment == self.peers.local {
            if let Some(receipt) = current.state.phase.receipt() {
                self.record_and_stop_local(receipt.thread, receipt.run)
                    .await?;
            }
        } else {
            self.peers.wake(&current.environment);
        }
        self.scan.notify_one();
        Ok(self
            .wait_for(task, parent, ADMISSION_GRACE, |record| {
                is_settled(record.status)
            })
            .await?
            .task)
    }

    async fn admitted(&self, id: &TaskId, parent: ThreadId) -> Result<Task, Error> {
        Ok(self
            .wait_for(id, Some(parent), ADMISSION_GRACE, |task| {
                task.thread.is_some() || is_settled(task.status)
            })
            .await?
            .task)
    }

    async fn wait_for(
        &self,
        id: &TaskId,
        parent: Option<ThreadId>,
        timeout: Duration,
        done: impl Fn(&Task) -> bool,
    ) -> Result<TaskStatusResult, Error> {
        let mut changes = self.subscribe();
        let deadline = Instant::now() + timeout;
        loop {
            let task = self.read(id, parent).await?;
            let complete = done(&task);
            if complete || Instant::now() >= deadline {
                return Ok(TaskStatusResult {
                    task,
                    timed_out: !complete,
                });
            }
            let _ = time::timeout_at(deadline, changes.recv()).await;
        }
    }

    async fn read(&self, id: &TaskId, parent: Option<ThreadId>) -> Result<Task, Error> {
        let id = *id;
        let stored = self
            .workspace
            .db
            .orm_read(move |db| Box::pin(async move { store::read_task(db, id, parent).await }))
            .await?;
        Ok(self.task(stored))
    }

    pub(crate) async fn read_opt(&self, id: &TaskId) -> Result<Option<Task>, Error> {
        let id = *id;
        let stored = self
            .workspace
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    match store::read_task(db, id, None).await {
                        Ok(task) => Ok(Some(task)),
                        Err(Error::NoTask(_)) => Ok(None),
                        Err(error) => Err(error),
                    }
                })
            })
            .await?;
        Ok(stored
            .filter(|task| !task.state.dismissed)
            .map(|task| self.task(task)))
    }

    fn task(&self, stored: Stored) -> Task {
        let receipt = stored.state.phase.receipt();
        Task {
            id: stored.id,
            parent: stored.parent,
            reachable: self.peers.reachable(&stored.environment),
            environment: stored.environment,
            thread: receipt.map(|receipt| receipt.thread),
            run: receipt.map(|receipt| receipt.run),
            status: stored.state.status,
            title: stored.title,
            result: stored.state.result,
            error: stored.state.error,
        }
    }

    fn signal_upsert(&self, task: &TaskId, parent: Option<ThreadId>) {
        let _ = self.changed.send(());
        self.workspace.task_upserted(*task, parent);
    }
}

/// Hold back the task's delivery while its delegating call waits.
fn hold_admission(tasks: &Arc<Tasks>, id: &TaskId) -> Awaited {
    tasks
        .awaited
        .lock()
        .expect("workspace lock poisoned")
        .insert(*id);
    Awaited {
        tasks: Arc::clone(tasks),
        id: *id,
    }
}
