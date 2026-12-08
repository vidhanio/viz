//! Durable delivery and cached outcomes for a parent's delegated runs.
use std::sync::Arc;

use sqlx::SqliteConnection;
use viz_protocol::{BlobDigest, ChildThread, Placement, RunId, RunStatus, ThreadId};

use super::{Workspace, columns::PlacementColumns, threads};
use crate::{error::Error, workspace::StoredId};

/// What a task asks of its child, kept until the child exists.
#[derive(Debug, Clone)]
pub(crate) struct Delegation {
    pub(crate) text: String,
    pub(crate) placement: Placement,
    /// An earlier child of the same thread to give the task to.
    pub(crate) thread: Option<ThreadId>,
    /// Attachments of the delegating thread the child receives, named as
    /// the parent's prompt names them.
    pub(crate) attachments: Vec<viz_protocol::BlobRef>,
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
    input_text: Option<String>,
    input_project: Option<String>,
    input_worktree: Option<String>,
    input_worktree_base: Option<String>,
    input_worktree_branch: Option<String>,
    input_worktree_path: Option<String>,
    input_harness: Option<String>,
    input_model: Option<String>,
    input_thinking: Option<String>,
    input_thread: Option<Vec<u8>>,
    started: i64,
    status: String,
    stop: i64,
    result: Option<String>,
    error: Option<String>,
    child: Vec<u8>,
    run: Option<Vec<u8>>,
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

async fn decode(db: &mut SqliteConnection, row: DelegatedRow) -> Result<DelegatedRun, Error> {
    let id = RunId::from_stored(&row.id)?;
    let input = match row.input_text {
        Some(text) => Some(Delegation {
            text,
            placement: PlacementColumns {
                project: row.input_project,
                worktree: row.input_worktree,
                worktree_base: row.input_worktree_base,
                worktree_branch: row.input_worktree_branch,
                worktree_path: row.input_worktree_path,
                harness: row.input_harness,
                model: row.input_model,
                thinking: row.input_thinking,
            }
            .into_placement()?,
            thread: row
                .input_thread
                .as_deref()
                .map(ThreadId::from_stored)
                .transpose()?,
            attachments: attachments(db, id).await?,
        }),
        None => None,
    };
    let task = DelegatedRun {
        id,
        child: ThreadId::from_stored(&row.child)?,
        run: row.run.as_deref().map(RunId::from_stored).transpose()?,
        parent: ThreadId::from_stored(&row.parent)?,
        environment: row.environment,
        title: row.title,
        input,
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
            let id_key = id.stored();
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs WHERE id = ?1 ORDER BY seq",
                id_key,
            )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::Latest => {
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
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
            let child_key = child.stored();
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs
             WHERE child = ?1 AND seq = (
                 SELECT max(latest.seq) FROM delegated_runs AS latest
                 WHERE latest.child = delegated_runs.child
             ) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)
             ORDER BY seq",
                child_key,
            )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ParentLatest(parent) => {
            let parent_key = parent.map(StoredId::stored);
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs
             WHERE (?1 IS NULL OR parent = ?1) AND seq = (
                 SELECT max(latest.seq) FROM delegated_runs AS latest
                 WHERE latest.child = delegated_runs.child
             ) AND EXISTS (SELECT 1 FROM threads WHERE threads.id = delegated_runs.parent)
             ORDER BY seq",
                parent_key,
            )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ParentRequest(parent, request) => {
            let parent_key = parent.stored();
            let request_value = request;
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs WHERE parent = ?1 AND request_id = ?2 ORDER BY seq",
                parent_key,
                request_value,
            )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::ChildRun(child, run) => {
            let child_key = child.stored();
            let run_key = run.stored();
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs WHERE child = ?1 AND run = ?2 ORDER BY seq",
                child_key,
                run_key,
            )
            .fetch_all(&mut *db)
            .await?
        }
        Selection::Unfinished => {
            sqlx::query_as!(
                DelegatedRow,
                "SELECT id, parent, environment, title, input_text, input_project, input_worktree,
                    input_worktree_base, input_worktree_branch, input_worktree_path,
                    input_harness, input_model, input_thinking, input_thread, started, status,
                    stop, result, error, child, run, dispatched
             FROM delegated_runs WHERE status IN ('pending', 'running') ORDER BY seq",
            )
            .fetch_all(&mut *db)
            .await?
        }
    };
    let mut tasks = Vec::with_capacity(rows.len());
    for row in rows {
        tasks.push(decode(db, row).await?);
    }
    Ok(tasks)
}

/// The attachments delegated run `run` gives its child, in order.
async fn attachments(
    db: &mut SqliteConnection,
    run: RunId,
) -> Result<Vec<viz_protocol::BlobRef>, Error> {
    let run_key = run.stored();
    sqlx::query!(
        "SELECT blob, name, mime FROM delegated_run_attachments WHERE run = ?1 ORDER BY position",
        run_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(viz_protocol::BlobRef {
            blob: BlobDigest::try_from(row.blob).map_err(Error::corrupt)?,
            name: row.name,
            mime: row.mime,
        })
    })
    .collect()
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
    let thread_key = thread.stored();
    Ok(sqlx::query!(
        "UPDATE delegated_runs SET stop = 1
         WHERE parent = ?1 AND status IN ('pending', 'running')",
        thread_key,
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
    let thread_key = thread.stored();
    sqlx::query!(
        "DELETE FROM delegated_runs
         WHERE parent = ?1 AND status NOT IN ('pending', 'running')",
        thread_key,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Outcome of recording a delegated run.
pub(crate) enum RecordedDelegation {
    /// Newly recorded delegation that needs dispatch.
    New(DelegatedRun),
    /// Earlier delegation matched by idempotency key.
    Existing(DelegatedRun),
}

/// Writes the attachments of newly recorded delegated run `run`.
async fn save_attachments(
    db: &mut SqliteConnection,
    run: RunId,
    attachments: &[viz_protocol::BlobRef],
) -> Result<(), Error> {
    let run_key = run.stored();
    for (index, attachment) in attachments.iter().enumerate() {
        let position = i64::try_from(index).map_err(Error::corrupt)?;
        let blob = attachment.blob.as_str();
        sqlx::query!(
            "INSERT INTO delegated_run_attachments (run, position, blob, name, mime)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            run_key,
            position,
            blob,
            attachment.name,
            attachment.mime,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Checks that `child` is an earlier child `parent` delegated to
/// `environment` and that its last task reached it.
async fn require_idle_child(
    db: &mut SqliteConnection,
    parent: ThreadId,
    environment: &str,
    child: ThreadId,
) -> Result<(), Error> {
    let prior = read_child(db, child)
        .await?
        .filter(|prior| prior.parent == parent && prior.environment == environment)
        .ok_or(Error::NoChild(child))?;
    if !prior.started || prior.status == RunStatus::Queued {
        return Err(Error::invalid("the child thread has an undelivered run"));
    }
    Ok(())
}

impl Workspace {
    /// Records a task `parent` delegates, or returns the one an earlier
    /// request with the same id recorded.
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
    ) -> Result<RecordedDelegation, Error> {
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
                    return Ok(RecordedDelegation::Existing(task));
                }
                if let Some(child) = delegation.thread {
                    require_idle_child(tx, parent, &environment, child).await?;
                }
                let id = RunId::new();
                let child = delegation.thread.unwrap_or_else(ThreadId::new);
                let id_key = id.stored();
                let parent_key = parent.stored();
                let child_key = child.stored();
                let placement = PlacementColumns::of(&delegation.placement);
                let input_thread = delegation.thread.map(StoredId::stored);
                sqlx::query!(
                    "INSERT INTO delegated_runs
                     (id, parent, environment, request_id, title, input_text, input_project,
                      input_worktree, input_worktree_base, input_worktree_branch,
                      input_worktree_path, input_harness, input_model, input_thinking,
                      input_thread, status, child, started)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                             'pending', ?16, ?17)",
                    id_key,
                    parent_key,
                    environment,
                    request_id,
                    title,
                    delegation.text,
                    placement.project,
                    placement.worktree,
                    placement.worktree_base,
                    placement.worktree_branch,
                    placement.worktree_path,
                    placement.harness,
                    placement.model,
                    placement.thinking,
                    input_thread,
                    child_key,
                    input_thread.is_some(),
                )
                .execute(&mut **tx)
                .await?;
                save_attachments(tx, id, &delegation.attachments).await?;
                let task = read(tx, id)
                    .await?
                    .ok_or_else(|| Error::corrupt("task vanished"))?;
                tx.after(move || ws.relist(parent));
                Ok(RecordedDelegation::New(task))
            })
            .await
    }

    pub(crate) async fn delegation(&self, id: RunId) -> Result<Option<DelegatedRun>, Error> {
        self.db.read(async move |db| read(db, id).await).await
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
                let peers = Arc::make_mut(&mut tx.peers);
                let changed = if reachable {
                    peers.insert(environment.clone())
                } else {
                    peers.remove(&environment)
                };
                if changed {
                    let children = sqlx::query_scalar!(
                        "SELECT DISTINCT child FROM delegated_runs WHERE environment = ?1",
                        environment
                    )
                    .fetch_all(&mut **tx)
                    .await?;
                    for child in children {
                        tx.effects
                            .insert(super::broadcast::Effect::Child(ThreadId::from_stored(
                                &child,
                            )?));
                    }
                }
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
                let id_key = id.stored();
                Ok(sqlx::query!(
                    "UPDATE delegated_runs SET dispatched = 1
                     WHERE id = ?1 AND status = 'pending' AND stop = 0",
                    id_key,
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
                if previous.child != launched.thread {
                    return Err(Error::corrupt(
                        "delegated launch returned a different thread id",
                    ));
                }
                let id_key = id.stored();
                let launched_thread_key = launched.thread.stored();
                let launched_run_key = launched.run.map(StoredId::stored);
                sqlx::query!(
                    "UPDATE delegated_runs SET child = ?2, started = 1, run = ?3,
                     status = 'running', input_text = NULL, input_project = NULL,
                     input_worktree = NULL, input_worktree_base = NULL,
                     input_worktree_branch = NULL, input_worktree_path = NULL,
                     input_harness = NULL, input_model = NULL, input_thinking = NULL,
                     input_thread = NULL
                     WHERE id = ?1 AND status = 'pending'",
                    id_key,
                    launched_thread_key,
                    launched_run_key,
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
                let id_key = id.stored();
                let outcome_status = encode(outcome.status);
                let outcome_result = outcome.result;
                let outcome_error = outcome.error;
                let ended = sqlx::query!(
                    "UPDATE delegated_runs
                     SET status = ?2, result = ?3, error = ?4, input_text = NULL,
                     input_project = NULL, input_worktree = NULL, input_worktree_base = NULL,
                     input_worktree_branch = NULL, input_worktree_path = NULL,
                     input_harness = NULL, input_model = NULL, input_thinking = NULL,
                     input_thread = NULL
                     WHERE id = ?1 AND status IN ('pending', 'running')
                     RETURNING parent, child",
                    id_key,
                    outcome_status,
                    outcome_result,
                    outcome_error,
                )
                .fetch_optional(&mut **tx)
                .await?;
                if let Some(ended) = ended {
                    let parent = ThreadId::from_stored(&ended.parent)?;
                    if !threads::thread_exists(tx, parent).await? {
                        let id_key = id.stored();
                        sqlx::query!("DELETE FROM delegated_runs WHERE id = ?1", id_key,)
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
                let id_key = id.stored();
                sqlx::query!(
                    "UPDATE delegated_runs SET stop = 1
                     WHERE child = ?1 AND status IN ('pending', 'running')",
                    id_key,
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
                    let id_key = id.stored();
                    sqlx::query!("DELETE FROM delegated_runs WHERE id = ?1", id_key,)
                        .execute(&mut **tx)
                        .await?;
                    tx.after(move || ws.relist(previous.parent));
                }
                Ok(())
            })
            .await
    }

    /// The stored size of each attachment of a delegated task, keeping the
    /// name and media type its reference gives.
    pub(crate) async fn attachment_infos(
        &self,
        references: Vec<viz_protocol::BlobRef>,
    ) -> Result<Vec<viz_protocol::BlobInfo>, Error> {
        if references.is_empty() {
            return Ok(Vec::new());
        }
        self.db
            .read(async move |db| super::blobs::infos(db, references).await)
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
