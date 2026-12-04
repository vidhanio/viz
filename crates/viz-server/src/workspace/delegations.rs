//! Durable delivery and cached outcomes for a parent's delegated runs.
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use serde::{Deserialize, Serialize};
use viz_protocol::{ChildThread, Placement, RunId, RunStatus, ThreadId};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    Unsent,
    PossiblyReceived,
}

/// One row of `delegated_runs`.
#[derive(Debug, Clone)]
pub(crate) struct DelegatedRun {
    pub(crate) id: RunId,
    pub(crate) child: ThreadId,
    pub(crate) run: Option<RunId>,
    pub(crate) legacy: bool,
    legacy_task_ids: Vec<viz_protocol::LegacyTaskId>,
    pub(crate) parent: ThreadId,
    pub(crate) environment: String,
    pub(crate) title: String,
    pub(crate) input: Option<Delegation>,
    pub(crate) started: bool,
    pub(crate) dispatch: Dispatch,
    pub(crate) status: RunStatus,
    /// Someone asked for the task to stop.
    pub(crate) stop: bool,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
}

/// How a task ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) status: RunStatus,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
}

impl DelegatedRun {
    /// The wire task: the durable row plus its environment's live
    /// `reachable`, which never changes how the row is read.
    pub(crate) fn wire(&self, reachable: bool) -> ChildThread {
        ChildThread {
            id: self.child,
            parent: self.parent,
            environment: self.environment.clone(),
            started: self.started,
            run: self.run,
            legacy_task_ids: self.legacy_task_ids.clone(),
            status: self.status,
            reachable,
            title: self.title.clone(),
            result: self.result.clone(),
            error: self.error.clone(),
        }
    }
}

const COLUMNS: &str = "id, parent, environment, title, input, started, status, stop, result, error, child, run, legacy,
    (SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
     WHERE previous.child = delegated_runs.child AND previous.legacy = 1), dispatched";

fn row(row: &Row<'_>) -> rusqlite::Result<(DelegatedRun, Option<String>, String, Option<String>)> {
    Ok((
        DelegatedRun {
            id: row.get(0)?,
            child: row.get(10)?,
            run: row.get(11)?,
            legacy: row.get(12)?,
            legacy_task_ids: Vec::new(),
            parent: row.get(1)?,
            environment: row.get(2)?,
            title: row.get(3)?,
            input: None,
            started: row.get(5)?,
            dispatch: if row.get(14)? {
                Dispatch::PossiblyReceived
            } else {
                Dispatch::Unsent
            },
            status: RunStatus::Queued,
            stop: row.get(7)?,
            result: row.get(8)?,
            error: row.get(9)?,
        },
        row.get(4)?,
        row.get(6)?,
        row.get(13)?,
    ))
}

fn decode(
    (mut task, input, status, aliases): (DelegatedRun, Option<String>, String, Option<String>),
) -> Result<DelegatedRun, Error> {
    task.input = input.as_deref().map(store::from_json).transpose()?;
    task.status = match status.as_str() {
        "pending" => RunStatus::Queued,
        "running" => RunStatus::Running,
        "completed" => RunStatus::Completed,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        "interrupted" => RunStatus::Interrupted,
        _ => return Err(Error::corrupt(format_args!("unknown task status {status}"))),
    };
    if let Some(aliases) = aliases {
        task.legacy_task_ids = aliases
            .split(',')
            .map(|hex| {
                u128::from_str_radix(hex, 16)
                    .map(viz_protocol::LegacyTaskId::from_u128)
                    .map_err(|error| Error::corrupt(error.to_string()))
            })
            .collect::<Result<_, _>>()?;
    }
    Ok(task)
}

const fn encode(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "pending",
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Interrupted => "interrupted",
    }
}

fn select(
    db: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<DelegatedRun>, Error> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM delegated_runs WHERE {filter} ORDER BY seq"
    ))?
    .query_map(args, row)?
    .map(|task| decode(task?))
    .collect()
}

fn read(db: &Connection, id: RunId) -> Result<Option<DelegatedRun>, Error> {
    Ok(select(db, "id = ?1", [id])?.pop())
}

// Follow only the most recent delegation when projecting a child into its
// parent's workspace. Earlier runs still have their own delivery receipts.
const LATEST_CHILD: &str = "seq = (
    SELECT max(latest.seq) FROM delegated_runs AS latest
    WHERE latest.child = delegated_runs.child
) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)";

fn read_child(db: &Connection, child: ThreadId) -> Result<Option<DelegatedRun>, Error> {
    Ok(select(db, &format!("child = ?1 AND {LATEST_CHILD}"), [child])?.pop())
}

pub(super) fn all_children(db: &Connection) -> Result<Vec<DelegatedRun>, Error> {
    select(db, LATEST_CHILD, [])
}

/// Asks every unfinished task `thread` delegated to stop, returning whether
/// there were any.
pub(super) fn stop_delegations_of(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db.execute(
        "UPDATE delegated_runs SET stop = 1
         WHERE parent = ?1 AND status IN ('pending', 'running')",
        [thread],
    )? > 0)
}

/// Releases the delegations of a thread being deleted: settled ones go, and the
/// rest stay, stopped, until their children have been told.
pub(super) fn release_delegations_of(
    db: &Connection,
    thread: ThreadId,
) -> Result<Vec<ThreadId>, Error> {
    stop_delegations_of(db, thread)?;
    let children = db
        .prepare_cached("SELECT DISTINCT child FROM delegated_runs WHERE parent = ?1")?
        .query_map([thread], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    db.execute(
        "DELETE FROM delegated_runs WHERE parent = ?1 AND status NOT IN ('pending', 'running')
             ",
        [thread],
    )?;
    Ok(children)
}

impl Workspace {
    /// Records a task `parent` delegates, or returns the one an earlier
    /// request with the same id recorded (with `false`).
    pub(crate) async fn record_delegation(
        self: &Arc<Self>,
        parent: ThreadId,
        environment: String,
        request_id: Option<String>,
        title: String,
        delegation: Delegation,
    ) -> Result<(DelegatedRun, bool), Error> {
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
                if let Some(child) = delegation.thread {
                    let prior = read_child(tx, child)?
                        .filter(|prior| prior.parent == parent && prior.environment == environment)
                        .ok_or(Error::NoChild(child))?;
                    if !prior.started || prior.status == RunStatus::Queued {
                        return Err(Error::invalid("the child thread has an undelivered run"));
                    }
                }
                let id = RunId::new();
                let child = delegation.thread.unwrap_or_else(ThreadId::new);
                tx.execute(
                    "INSERT INTO delegated_runs (id, parent, environment, request_id, title, input, status, child, started)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                    params![
                        id,
                        parent,
                        environment,
                        request_id,
                        title,
                        store::json(&delegation)?,
                        child,
                        delegation.thread.is_some(),
                    ],
                )?;
                let task = read(tx, id)?.ok_or_else(|| Error::corrupt("task vanished"))?;
                tx.after(move || ws.child_changed(child, parent));
                Ok((task, true))
            })
            .await
    }

    pub(crate) async fn delegation(&self, id: RunId) -> Result<Option<DelegatedRun>, Error> {
        self.db.read(move |db| read(db, id)).await
    }

    pub(crate) async fn child(
        &self,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<Option<DelegatedRun>, Error> {
        self.db
            .read(move |db| match run {
                Some(run) => Ok(select(db, "child = ?1 AND run = ?2", params![id, run])?.pop()),
                None => read_child(db, id),
            })
            .await
    }

    /// The latest run delegated to each child.
    pub(crate) async fn children(
        &self,
        parent: Option<ThreadId>,
    ) -> Result<Vec<DelegatedRun>, Error> {
        self.db
            .read(move |db| {
                select(
                    db,
                    &format!("(?1 IS NULL OR parent = ?1) AND {LATEST_CHILD}"),
                    [parent],
                )
            })
            .await
    }

    /// Republishes the delegations delegated to `environment`, whose
    /// presentation (`ChildThread::reachable`) follows that environment's link.
    /// Their rows are untouched: reachability is never task state.
    pub(crate) async fn link_changed(&self, environment: String) -> Result<(), Error> {
        let ids: Vec<ThreadId> = self
            .db
            .read(move |db| {
                let mut statement = db.prepare_cached(
                    "SELECT DISTINCT child FROM delegated_runs WHERE environment = ?1",
                )?;
                let ids = statement
                    .query_map([environment], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
            .await?;
        for id in ids {
            self.emit_entity(EntityChange::ChildUpsert(id));
        }
        Ok(())
    }

    /// The delegations whose parent has yet to be told how they ended.
    pub(crate) async fn unfinished_delegations(&self) -> Result<Vec<DelegatedRun>, Error> {
        self.db
            .read(|db| select(db, "status IN ('pending', 'running')", []))
            .await
    }

    /// A stop can settle without contacting the owner only before dispatch.
    pub(crate) async fn begin_delivery(&self, id: RunId) -> Result<bool, Error> {
        self.db
            .write(move |tx| {
                Ok(tx.execute(
                    "UPDATE delegated_runs SET dispatched = 1
                 WHERE id = ?1 AND status = 'pending' AND stop = 0",
                    [id],
                )? != 0)
            })
            .await
    }

    /// Records the launched thread and the exact run the parent will wait on.
    pub(crate) async fn delegation_started(
        self: &Arc<Self>,
        id: RunId,
        launched: viz_protocol::Launched,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let Some(previous) = read(tx, id)? else {
                    return Ok(());
                };
                if !previous.legacy && previous.child != launched.thread {
                    return Err(Error::corrupt(
                        "delegated launch returned a different thread id",
                    ));
                }
                tx.execute(
                    "UPDATE delegated_runs SET child = ?2, started = 1, run = ?3,
                    status = 'running', input = NULL WHERE id = ?1 AND status = 'pending'",
                    params![id, launched.thread, launched.run],
                )?;
                tx.after(move || {
                    if previous.child != launched.thread {
                        ws.emit_entity(EntityChange::ChildRemoved(previous.child));
                    }
                    ws.child_changed(launched.thread, previous.parent);
                });
                Ok(())
            })
            .await
    }

    /// Records how a task ended, unless it already had.
    pub(crate) async fn delegation_finished(
        self: &Arc<Self>,
        id: RunId,
        outcome: Outcome,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let ended: Option<(ThreadId, ThreadId)> = tx
                    .query_row(
                        "UPDATE delegated_runs SET status = ?2, result = ?3, error = ?4, input = NULL
                         WHERE id = ?1 AND status IN ('pending', 'running') RETURNING parent, child",
                        params![id, encode(outcome.status), outcome.result, outcome.error],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((parent, child)) = ended {
                    if !store::thread_exists(tx, parent)? {
                        tx.execute("DELETE FROM delegated_runs WHERE id = ?1", [id])?;
                    }
                    tx.after(move || ws.child_changed(child, parent));
                }
                Ok(())
            })
            .await
    }

    /// Asks a task to stop; `parent`, when given, must have delegated it.
    pub(crate) async fn cancel_child(
        self: &Arc<Self>,
        id: ThreadId,
        parent: Option<ThreadId>,
    ) -> Result<DelegatedRun, Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let task = read_child(tx, id)?
                    .filter(|task| parent.is_none_or(|parent| parent == task.parent))
                    .ok_or(Error::NoChild(id))?;
                if task.status.is_settled() || task.stop {
                    return Ok(task);
                }
                tx.execute(
                    "UPDATE delegated_runs SET stop = 1
                     WHERE child = ?1 AND status IN ('pending', 'running')",
                    [id],
                )?;
                let parent = task.parent;
                tx.after(move || {
                    ws.child_changed(id, parent);
                    ws.delegations.notify_one();
                });
                Ok(DelegatedRun { stop: true, ..task })
            })
            .await
    }

    /// Forgets a task whose launch was refused outright, which its delegating
    /// call reports itself.
    pub(crate) async fn forget_delegation(self: &Arc<Self>, id: RunId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                if let Some(previous) = read(tx, id)? {
                    tx.execute("DELETE FROM delegated_runs WHERE id = ?1", [id])?;
                    tx.after(move || ws.child_changed(previous.child, previous.parent));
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
    fn child_changed(&self, task: ThreadId, parent: ThreadId) {
        self.emit_entity(EntityChange::ChildUpsert(task));
        self.relist(parent);
    }
}
