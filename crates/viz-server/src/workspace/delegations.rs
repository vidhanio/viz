//! Durable delivery and cached outcomes for a parent's delegated runs.
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use viz_protocol::{ChildThread, Placement, RunId, RunStatus, ThreadId};

use super::{Workspace, threads};
use crate::{error::Error, workspace::StoredId};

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
#[expect(
    clippy::struct_excessive_bools,
    reason = "legacy, started, and stop are independent columns of a delegated run"
)]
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

#[derive(Debug, sqlx::FromRow)]
struct DelegatedRow {
    id: Vec<u8>,
    parent: Vec<u8>,
    environment: String,
    title: String,
    input: Option<String>,
    started: i64,
    status: String,
    stop: i64,
    result: Option<String>,
    error: Option<String>,
    child: Vec<u8>,
    run: Option<Vec<u8>>,
    legacy: i64,
    legacy_tasks: String,
    dispatched: i64,
}

/// Which rows to read. Every query is static so sqlx checks its columns.
enum Selection {
    Id(RunId),
    Latest,
    ChildLatest(ThreadId),
    ParentLatest(Option<ThreadId>),
    ParentRequest(ThreadId, String),
    ChildRun(ThreadId, RunId),
    Unfinished,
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

fn decode(row: DelegatedRow) -> Result<DelegatedRun, Error> {
    let mut task = DelegatedRun {
        id: RunId::from_stored(&row.id)?,
        child: ThreadId::from_stored(&row.child)?,
        run: row.run.as_deref().map(RunId::from_stored).transpose()?,
        legacy: row.legacy != 0,
        legacy_task_ids: Vec::new(),
        parent: ThreadId::from_stored(&row.parent)?,
        environment: row.environment,
        title: row.title,
        input: row.input.as_deref().map(super::from_json).transpose()?,
        started: row.started != 0,
        dispatch: if row.dispatched != 0 {
            Dispatch::PossiblyReceived
        } else {
            Dispatch::Unsent
        },
        status: match row.status.as_str() {
            "pending" => RunStatus::Queued,
            "running" => RunStatus::Running,
            "completed" => RunStatus::Completed,
            "failed" => RunStatus::Failed,
            "cancelled" => RunStatus::Cancelled,
            "interrupted" => RunStatus::Interrupted,
            other => {
                return Err(Error::corrupt(format_args!("unknown task status {other}")));
            }
        },
        stop: row.stop != 0,
        result: row.result,
        error: row.error,
    };
    if !row.legacy_tasks.is_empty() {
        task.legacy_task_ids = row
            .legacy_tasks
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

#[expect(
    clippy::too_many_lines,
    reason = "selection folds dispatched tasks and waiting parents in one transaction"
)]
async fn select(
    db: &mut SqliteConnection,
    selection: Selection,
) -> Result<Vec<DelegatedRun>, Error> {
    let rows = match selection {
        Selection::Id(id) => {
            let __sqlx_arg29_0 = id.stored();
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs WHERE id = ?1 ORDER BY seq", __sqlx_arg29_0,)
            .fetch_all(&mut *db)
            .await?
        }
        Selection::Latest => {
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs
             WHERE seq = (
                 SELECT max(latest.seq) FROM delegated_runs AS latest
                 WHERE latest.child = delegated_runs.child
             ) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)
             ORDER BY seq",
        )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ChildLatest(child) => {
            let __sqlx_arg30_0 = child.stored();
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs
             WHERE child = ?1 AND seq = (
                 SELECT max(latest.seq) FROM delegated_runs AS latest
                 WHERE latest.child = delegated_runs.child
             ) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)
             ORDER BY seq", __sqlx_arg30_0,)
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ParentLatest(parent) => {
            let __sqlx_arg31_0 = parent.map(StoredId::stored);
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs
             WHERE (?1 IS NULL OR parent = ?1) AND seq = (
                 SELECT max(latest.seq) FROM delegated_runs AS latest
                 WHERE latest.child = delegated_runs.child
             ) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)
             ORDER BY seq", __sqlx_arg31_0,)
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ParentRequest(parent, request) => {
            let __sqlx_arg32_0 = parent.stored();
            let __sqlx_arg32_1 = request;
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs WHERE parent = ?1 AND request_id = ?2 ORDER BY seq", __sqlx_arg32_0, __sqlx_arg32_1,)
        .fetch_all(&mut *db)
        .await?
        }
        Selection::ChildRun(child, run) => {
            let __sqlx_arg33_0 = child.stored();
            let __sqlx_arg33_1 = run.stored();
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs WHERE child = ?1 AND run = ?2 ORDER BY seq", __sqlx_arg33_0, __sqlx_arg33_1,)
        .fetch_all(&mut *db)
        .await?
        }
        Selection::Unfinished => {
            sqlx::query_as!(
            DelegatedRow,
            "SELECT id, parent, environment, title, input, started, status, stop, result, error,
                    child, run, legacy,
                    COALESCE((SELECT group_concat(hex(previous.id)) FROM delegated_runs AS previous
                     WHERE previous.child = delegated_runs.child
                       AND previous.legacy = 1), '') AS \"legacy_tasks!: String\",
                    dispatched
             FROM delegated_runs WHERE status IN ('pending', 'running') ORDER BY seq",
        )
            .fetch_all(&mut *db)
            .await?
        }
    };
    rows.into_iter().map(decode).collect()
}

async fn read(db: &mut SqliteConnection, id: RunId) -> Result<Option<DelegatedRun>, Error> {
    Ok(select(db, Selection::Id(id)).await?.pop())
}

pub(super) async fn read_child(
    db: &mut SqliteConnection,
    child: ThreadId,
) -> Result<Option<DelegatedRun>, Error> {
    Ok(select(db, Selection::ChildLatest(child)).await?.pop())
}

pub(super) async fn all_children(db: &mut SqliteConnection) -> Result<Vec<DelegatedRun>, Error> {
    select(db, Selection::Latest).await
}

/// Asks every unfinished task `thread` delegated to stop, returning whether
/// there were any.
pub(super) async fn stop_delegations_of(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let __sqlx_arg34_0 = thread.stored();
    Ok(sqlx::query!(
        "UPDATE delegated_runs SET stop = 1
         WHERE parent = ?1 AND status IN ('pending', 'running')",
        __sqlx_arg34_0,
    )
    .execute(&mut *db)
    .await?
    .rows_affected()
        > 0)
}

/// Releases the delegations of a thread being deleted: settled ones go, and the
/// rest stay, stopped, until their children have been told.
pub(super) async fn release_delegations_of(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(), Error> {
    stop_delegations_of(db, thread).await?;
    let __sqlx_arg35_0 = thread.stored();
    sqlx::query!(
        "DELETE FROM delegated_runs
         WHERE parent = ?1 AND status NOT IN ('pending', 'running')",
        __sqlx_arg35_0,
    )
    .execute(db)
    .await?;
    Ok(())
}

impl Workspace {
    /// Records a task `parent` delegates, or returns the one an earlier
    /// request with the same id recorded (with `false`).
    #[expect(
        clippy::too_many_arguments,
        reason = "the delegated run fields are the request payload"
    )]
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
            .write(async move |tx| {
                threads::require_thread(tx, parent).await?;
                if let Some(request) = &request_id
                    && let Some(task) =
                        select(tx, Selection::ParentRequest(parent, request.clone()))
                            .await?
                            .pop()
                {
                    return Ok((task, false));
                }
                if let Some(child) = delegation.thread {
                    let prior = read_child(tx, child)
                        .await?
                        .filter(|prior| prior.parent == parent && prior.environment == environment)
                        .ok_or(Error::NoChild(child))?;
                    if !prior.started || prior.status == RunStatus::Queued {
                        return Err(Error::invalid("the child thread has an undelivered run"));
                    }
                }
                let id = RunId::new();
                let child = delegation.thread.unwrap_or_else(ThreadId::new);
                let __sqlx_arg36_0 = id.stored();
                let __sqlx_arg36_1 = parent.stored();
                let __sqlx_arg36_2 = environment;
                let __sqlx_arg36_3 = request_id;
                let __sqlx_arg36_4 = title;
                let __sqlx_arg36_5 = super::json(&delegation)?;
                let __sqlx_arg36_6 = child.stored();
                let __sqlx_arg36_7 = delegation.thread.is_some();
                sqlx::query!(
                    "INSERT INTO delegated_runs
                     (id, parent, environment, request_id, title, input, status, child, started)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                    __sqlx_arg36_0,
                    __sqlx_arg36_1,
                    __sqlx_arg36_2,
                    __sqlx_arg36_3,
                    __sqlx_arg36_4,
                    __sqlx_arg36_5,
                    __sqlx_arg36_6,
                    __sqlx_arg36_7,
                )
                .execute(&mut **tx)
                .await?;
                let task = read(tx, id)
                    .await?
                    .ok_or_else(|| Error::corrupt("task vanished"))?;
                tx.after(move || ws.relist(parent));
                Ok((task, true))
            })
            .await
    }

    pub(crate) async fn delegation(&self, id: RunId) -> Result<Option<DelegatedRun>, Error> {
        self.db.read(async move |db| read(db, id).await).await
    }

    /// The environment a child thread runs in, when this workspace delegated
    /// it. Used to proxy request-body reads for remote children.
    pub(crate) async fn child_environment(&self, child: ThreadId) -> Result<Option<String>, Error> {
        self.db
            .read(async move |db| Ok(read_child(db, child).await?.map(|task| task.environment)))
            .await
    }

    pub(crate) async fn child(
        &self,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<Option<DelegatedRun>, Error> {
        self.db
            .read(async move |db| match run {
                Some(run) => Ok(select(db, Selection::ChildRun(id, run)).await?.pop()),
                None => read_child(db, id).await,
            })
            .await
    }

    /// The latest run delegated to each child.
    pub(crate) async fn children(
        &self,
        parent: Option<ThreadId>,
    ) -> Result<Vec<DelegatedRun>, Error> {
        self.db
            .read(async move |db| select(db, Selection::ParentLatest(parent)).await)
            .await
    }

    /// Republishes the delegations delegated to `environment`, whose
    /// presentation (`ChildThread::reachable`) follows that environment's link.
    /// Their rows are untouched: reachability is never task state.
    pub(crate) async fn link_changed(
        &self,
        environment: String,
        reachable: bool,
    ) -> Result<(), Error> {
        self.db
            .write(async move |tx| {
                if reachable {
                    let __sqlx_arg37_0 = environment.clone();
                    sqlx::query!(
                        "INSERT OR IGNORE INTO change_links VALUES (?1)",
                        __sqlx_arg37_0,
                    )
                    .execute(&mut **tx)
                    .await?;
                } else {
                    let __sqlx_arg38_0 = environment.clone();
                    sqlx::query!(
                        "DELETE FROM change_links WHERE environment = ?1",
                        __sqlx_arg38_0,
                    )
                    .execute(&mut **tx)
                    .await?;
                }
                let __sqlx_arg39_0 = environment.clone();
                sqlx::query!(
                    "INSERT OR IGNORE INTO change_keys
                     SELECT 'child', child FROM delegated_runs WHERE environment = ?1",
                    __sqlx_arg39_0,
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
    }

    /// The delegations whose parent has yet to be told how they ended.
    pub(crate) async fn unfinished_delegations(&self) -> Result<Vec<DelegatedRun>, Error> {
        self.db
            .read(async |db| select(db, Selection::Unfinished).await)
            .await
    }

    /// A stop can settle without contacting the owner only before dispatch.
    pub(crate) async fn begin_delivery(&self, id: RunId) -> Result<bool, Error> {
        self.db
            .write(async move |tx| {
                let __sqlx_arg40_0 = id.stored();
                Ok(sqlx::query!(
                    "UPDATE delegated_runs SET dispatched = 1
                     WHERE id = ?1 AND status = 'pending' AND stop = 0",
                    __sqlx_arg40_0,
                )
                .execute(&mut **tx)
                .await?
                .rows_affected()
                    != 0)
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
            .write(async move |tx| {
                let Some(previous) = read(tx, id).await? else {
                    return Ok(());
                };
                if !previous.legacy && previous.child != launched.thread {
                    return Err(Error::corrupt(
                        "delegated launch returned a different thread id",
                    ));
                }
                let __sqlx_arg41_0 = id.stored();
                let __sqlx_arg41_1 = launched.thread.stored();
                let __sqlx_arg41_2 = launched.run.map(StoredId::stored);
                sqlx::query!(
                    "UPDATE delegated_runs SET child = ?2, started = 1, run = ?3,
                     status = 'running', input = NULL
                     WHERE id = ?1 AND status = 'pending'",
                    __sqlx_arg41_0,
                    __sqlx_arg41_1,
                    __sqlx_arg41_2,
                )
                .execute(&mut **tx)
                .await?;
                tx.after(move || {
                    ws.relist(previous.parent);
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
            .write(async move |tx| {
                let __sqlx_arg42_0 = id.stored();
                let __sqlx_arg42_1 = encode(outcome.status);
                let __sqlx_arg42_2 = outcome.result;
                let __sqlx_arg42_3 = outcome.error;
                let ended = sqlx::query!(
                    "UPDATE delegated_runs
                     SET status = ?2, result = ?3, error = ?4, input = NULL
                     WHERE id = ?1 AND status IN ('pending', 'running')
                     RETURNING parent, child",
                    __sqlx_arg42_0,
                    __sqlx_arg42_1,
                    __sqlx_arg42_2,
                    __sqlx_arg42_3,
                )
                .fetch_optional(&mut **tx)
                .await?;
                if let Some(ended) = ended {
                    let parent = ThreadId::from_stored(&ended.parent)?;
                    if !threads::thread_exists(tx, parent).await? {
                        let __sqlx_arg43_0 = id.stored();
                        sqlx::query!("DELETE FROM delegated_runs WHERE id = ?1", __sqlx_arg43_0,)
                            .execute(&mut **tx)
                            .await?;
                    }
                    tx.after(move || ws.relist(parent));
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
            .write(async move |tx| {
                let task = read_child(tx, id)
                    .await?
                    .filter(|task| parent.is_none_or(|parent| parent == task.parent))
                    .ok_or(Error::NoChild(id))?;
                if task.status.is_settled() || task.stop {
                    return Ok(task);
                }
                let __sqlx_arg44_0 = id.stored();
                sqlx::query!(
                    "UPDATE delegated_runs SET stop = 1
                     WHERE child = ?1 AND status IN ('pending', 'running')",
                    __sqlx_arg44_0,
                )
                .execute(&mut **tx)
                .await?;
                let parent = task.parent;
                tx.after(move || {
                    ws.relist(parent);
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
            .write(async move |tx| {
                if let Some(previous) = read(tx, id).await? {
                    let __sqlx_arg45_0 = id.stored();
                    sqlx::query!("DELETE FROM delegated_runs WHERE id = ?1", __sqlx_arg45_0,)
                        .execute(&mut **tx)
                        .await?;
                    tx.after(move || ws.relist(previous.parent));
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
            .read(async move |db| super::blobs::attachment_infos(db, thread, &ids).await)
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
            .read(async move |db| {
                Ok(threads::StoredThread::require(db, child)
                    .await?
                    .into_binding())
            })
            .await?;
        if binding.parent != Some(parent) || binding.parent_environment.is_some() {
            return Err(Error::invalid(format!(
                "thread {child} is not a child of thread {parent}"
            )));
        }
        Ok(())
    }
}
