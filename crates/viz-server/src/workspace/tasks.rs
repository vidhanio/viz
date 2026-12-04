//! Tasks a thread delegated, as the delegating side records them.
//!
//! A task's child is an ordinary thread, here or on a peer; `crate::tasks`
//! launches and follows it. This module keeps the record: what the task asks
//! until its child exists, whether someone wants it stopped, and its outcome.
//! Nothing is pushed into the parent: it reads outcomes by waiting on or
//! listing its tasks, so its conversation only ever holds what it asked for.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use serde::{Deserialize, Serialize};
use viz_protocol::{Placement, Task, TaskId, TaskStatus, ThreadId};

use super::{Workspace, notifications::EntityChange, store};
use crate::error::Error;

/// What a task asks of its child, kept until the child exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delegation {
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) placement: Placement,
    /// An earlier child of the same thread to give the task to.
    #[serde(default)]
    pub(crate) thread: Option<ThreadId>,
    /// Attachments of the delegating thread the child receives.
    #[serde(default)]
    pub(crate) attachments: Vec<String>,
}

/// One row of `tasks`.
#[derive(Debug, Clone)]
pub(crate) struct StoredTask {
    pub(crate) id: TaskId,
    pub(crate) parent: ThreadId,
    pub(crate) environment: String,
    pub(crate) title: String,
    pub(crate) input: Option<Delegation>,
    pub(crate) thread: Option<ThreadId>,
    pub(crate) status: TaskStatus,
    /// Someone asked for the task to stop.
    pub(crate) stop: bool,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
}

/// How a task ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) status: TaskStatus,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
}

impl StoredTask {
    /// The wire task: the durable row plus its environment's live
    /// `reachable`, which never changes how the row is read.
    pub(crate) fn wire(&self, reachable: bool) -> Task {
        Task {
            id: self.id,
            parent: self.parent,
            environment: self.environment.clone(),
            thread: self.thread,
            status: self.status,
            reachable,
            title: self.title.clone(),
            result: self.result.clone(),
            error: self.error.clone(),
        }
    }
}

const COLUMNS: &str = "id, parent, environment, title, input, thread, status, stop, result, error";

fn row(row: &Row<'_>) -> rusqlite::Result<(StoredTask, Option<String>, String)> {
    Ok((
        StoredTask {
            id: row.get(0)?,
            parent: row.get(1)?,
            environment: row.get(2)?,
            title: row.get(3)?,
            input: None,
            thread: row.get(5)?,
            status: TaskStatus::Pending,
            stop: row.get(7)?,
            result: row.get(8)?,
            error: row.get(9)?,
        },
        row.get(4)?,
        row.get(6)?,
    ))
}

fn decode(
    (mut task, input, status): (StoredTask, Option<String>, String),
) -> Result<StoredTask, Error> {
    task.input = input.as_deref().map(store::from_json).transpose()?;
    task.status = match status.as_str() {
        "pending" => TaskStatus::Pending,
        "running" => TaskStatus::Running,
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        "cancelled" => TaskStatus::Cancelled,
        _ => return Err(Error::corrupt(format_args!("unknown task status {status}"))),
    };
    Ok(task)
}

const fn encode(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
    }
}

fn select(
    db: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<StoredTask>, Error> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM tasks WHERE {filter} ORDER BY seq"
    ))?
    .query_map(args, row)?
    .map(|task| decode(task?))
    .collect()
}

fn read(db: &Connection, id: TaskId) -> Result<Option<StoredTask>, Error> {
    Ok(select(db, "id = ?1", [id])?.pop())
}

pub(super) fn all_tasks(db: &Connection) -> Result<Vec<StoredTask>, Error> {
    select(db, "1", [])
}

/// Asks every unfinished task `thread` delegated to stop, returning whether
/// there were any.
pub(super) fn stop_tasks_of(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db.execute(
        "UPDATE tasks SET stop = 1
         WHERE parent = ?1 AND status IN ('pending', 'running')",
        [thread],
    )? > 0)
}

/// Releases the tasks of a thread being deleted: settled ones go, and the
/// rest stay, stopped, until their children have been told.
pub(super) fn release_tasks_of(db: &Connection, thread: ThreadId) -> Result<Vec<TaskId>, Error> {
    stop_tasks_of(db, thread)?;
    Ok(db
        .prepare_cached(
            "DELETE FROM tasks WHERE parent = ?1 AND status NOT IN ('pending', 'running')
             RETURNING id",
        )?
        .query_map([thread], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

impl Workspace {
    /// Records a task `parent` delegates, or returns the one an earlier
    /// request with the same id recorded (with `false`).
    pub(crate) async fn record_task(
        self: &Arc<Self>,
        parent: ThreadId,
        environment: String,
        request_id: Option<String>,
        title: String,
        delegation: Delegation,
    ) -> Result<(StoredTask, bool), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                store::require_thread(tx, parent)?;
                if let Some(request) = &request_id
                    && let Some(task) = select(
                        tx,
                        "parent = ?1 AND request_id = ?2",
                        params![parent, request],
                    )?
                    .pop()
                {
                    return Ok((task, false));
                }
                let id = TaskId::new();
                tx.execute(
                    "INSERT INTO tasks (id, parent, environment, request_id, title, input, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
                    params![
                        id,
                        parent,
                        environment,
                        request_id,
                        title,
                        store::json(&delegation)?
                    ],
                )?;
                let task = read(tx, id)?.ok_or_else(|| Error::corrupt("task vanished"))?;
                tx.after(move || ws.task_changed(id, parent));
                Ok((task, true))
            })
            .await
    }

    pub(crate) async fn task(&self, id: TaskId) -> Result<Option<StoredTask>, Error> {
        self.db.read(move |db| read(db, id)).await
    }

    /// The tasks `parent` delegated, or every task.
    pub(crate) async fn tasks(&self, parent: Option<ThreadId>) -> Result<Vec<StoredTask>, Error> {
        self.db
            .read(move |db| select(db, "?1 IS NULL OR parent = ?1", [parent]))
            .await
    }

    /// Republishes the tasks delegated to `environment`, whose presentation
    /// (`Task::reachable`) follows that environment's link. Their rows are
    /// untouched: reachability is never task state.
    pub(crate) async fn link_changed(&self, environment: String) -> Result<(), Error> {
        let ids: Vec<TaskId> = self
            .db
            .read(move |db| {
                let mut statement =
                    db.prepare_cached("SELECT id FROM tasks WHERE environment = ?1")?;
                let ids = statement
                    .query_map([environment], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
            .await?;
        for id in ids {
            self.emit_entity(EntityChange::TaskUpsert(id));
        }
        Ok(())
    }

    /// The tasks whose parent has yet to be told how they ended.
    pub(crate) async fn owed_tasks(&self) -> Result<Vec<StoredTask>, Error> {
        self.db
            .read(|db| select(db, "status IN ('pending', 'running')", []))
            .await
    }

    /// Records the child a task launched.
    pub(crate) async fn task_launched(
        self: &Arc<Self>,
        id: TaskId,
        thread: ThreadId,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let parent: Option<ThreadId> = tx
                    .query_row(
                        "UPDATE tasks SET thread = ?2, status = 'running', input = NULL
                         WHERE id = ?1 AND status = 'pending' RETURNING parent",
                        params![id, thread],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(parent) = parent else {
                    return Ok(());
                };
                // A deleted parent's unfinished tasks were kept only until
                // their children were told to stop.
                if !store::thread_exists(tx, parent)? {
                    tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
                    tx.after(move || ws.emit_entity(EntityChange::TaskRemoved(id)));
                    return Ok(());
                }
                tx.after(move || ws.task_changed(id, parent));
                Ok(())
            })
            .await
    }

    /// Records how a task ended, unless it already had.
    pub(crate) async fn task_settled(
        self: &Arc<Self>,
        id: TaskId,
        outcome: Outcome,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let parent: Option<ThreadId> = tx
                    .query_row(
                        "UPDATE tasks SET status = ?2, result = ?3, error = ?4, input = NULL
                         WHERE id = ?1 AND status IN ('pending', 'running') RETURNING parent",
                        params![id, encode(outcome.status), outcome.result, outcome.error],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(parent) = parent {
                    tx.after(move || ws.task_changed(id, parent));
                }
                Ok(())
            })
            .await
    }

    /// Asks a task to stop; `parent`, when given, must have delegated it.
    pub(crate) async fn stop_task(
        self: &Arc<Self>,
        id: TaskId,
        parent: Option<ThreadId>,
    ) -> Result<StoredTask, Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let task = read(tx, id)?
                    .filter(|task| parent.is_none_or(|parent| parent == task.parent))
                    .ok_or(Error::NoTask(id))?;
                if task.status.is_settled() || task.stop {
                    return Ok(task);
                }
                tx.execute("UPDATE tasks SET stop = 1 WHERE id = ?1", [id])?;
                let parent = task.parent;
                tx.after(move || {
                    ws.task_changed(id, parent);
                    ws.tasks.notify_one();
                });
                Ok(StoredTask { stop: true, ..task })
            })
            .await
    }

    /// Forgets a task whose launch was refused outright, which its delegating
    /// call reports itself.
    pub(crate) async fn forget_task(self: &Arc<Self>, id: TaskId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let parent: Option<ThreadId> = tx
                    .query_row(
                        "DELETE FROM tasks WHERE id = ?1 RETURNING parent",
                        [id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(parent) = parent {
                    tx.after(move || {
                        ws.emit_entity(EntityChange::TaskRemoved(id));
                        ws.relist(parent);
                    });
                }
                Ok(())
            })
            .await
    }

    /// The attachments `ids` of `thread`, for a task it delegates.
    pub(crate) async fn attachment_infos(
        &self,
        thread: ThreadId,
        ids: Vec<String>,
    ) -> Result<Vec<viz_protocol::BlobInfo>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.db
            .read(move |db| super::attachments::attachment_infos(db, thread, &ids))
            .await
    }

    /// Checks that `child` is a thread `parent` delegated to here.
    pub(crate) async fn require_child(
        &self,
        parent: ThreadId,
        child: ThreadId,
    ) -> Result<(), Error> {
        let binding = self
            .db
            .read(move |db| Ok(store::StoredThread::require(db, child)?.into_binding()))
            .await?;
        if binding.parent != Some(parent) || binding.parent_environment.is_some() {
            return Err(Error::invalid(format!(
                "thread {child} is not a child of thread {parent}"
            )));
        }
        Ok(())
    }

    /// Publishes a task's change, and its parent's, which counts what it
    /// waits on.
    fn task_changed(&self, task: TaskId, parent: ThreadId) {
        self.emit_entity(EntityChange::TaskUpsert(task));
        self.relist(parent);
    }
}
