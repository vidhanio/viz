//! Durable delivery and cached outcomes for a parent's delegated runs.
use std::sync::Arc;

use sqlx::SqliteConnection;
use viz_protocol::{ChildThread, Placement, RunId, RunStatus, ThreadId, WorktreeTarget};

use super::{Workspace, db::Tx, dirty::Work, threads};
use crate::{error::Error, rpc::AgentAuthority, workspace::StoredId};

/// Where a task goes.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    /// A new child in `environment`, placed so.
    Spawn {
        environment: String,
        placement: Placement,
        worktree: Option<WorktreeTarget>,
        harness: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
    },
    /// The parent's existing child, in its environment.
    FollowUp(ThreadId),
}

/// Where a recorded task's child is.
struct Destination {
    environment: String,
    child: ThreadId,
    /// The child already exists.
    started: bool,
}

impl Target {
    /// Where the task goes: a new child, or the one `parent`'s latest task
    /// for it reached.
    async fn destination(
        &self,
        db: &mut SqliteConnection,
        parent: ThreadId,
    ) -> Result<Destination, Error> {
        Ok(match self {
            Self::Spawn { environment, .. } => Destination {
                environment: environment.clone(),
                child: ThreadId::new(),
                started: false,
            },
            Self::FollowUp(child) => Destination {
                environment: delivered_child(db, parent, *child).await?.environment,
                child: *child,
                started: true,
            },
        })
    }
}

/// What a task asks of its child.
#[derive(Debug, Clone)]
pub(crate) struct Delegation {
    pub(crate) text: String,
    pub(crate) target: Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    Unsent,
    PossiblyReceived,
}

/// Where a task stands.
#[derive(Debug, Clone)]
pub(crate) enum TaskState {
    /// Waiting for its child's owner to acknowledge `input`.
    Pending {
        input: Delegation,
        dispatch: Dispatch,
    },
    /// Its child is working on it.
    Running,
    /// It ended, whether or not it reached its child.
    Ended(Outcome),
}

impl TaskState {
    pub(crate) const fn status(&self) -> RunStatus {
        match self {
            Self::Pending { .. } => RunStatus::Queued,
            Self::Running => RunStatus::Running,
            Self::Ended(outcome) => outcome.status(),
        }
    }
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
    /// The child thread exists for the parent to open.
    pub(crate) started: bool,
    /// Someone asked for the task to stop.
    pub(crate) stop: bool,
    pub(crate) state: TaskState,
}

/// How a task ended.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum Outcome {
    Completed { result: Option<String> },
    Failed { error: Option<String> },
    Cancelled,
    Interrupted { error: Option<String> },
}

impl Outcome {
    /// The run status a parent sees.
    const fn status(&self) -> RunStatus {
        match self {
            Self::Completed { .. } => RunStatus::Completed,
            Self::Failed { .. } => RunStatus::Failed,
            Self::Cancelled => RunStatus::Cancelled,
            Self::Interrupted { .. } => RunStatus::Interrupted,
        }
    }

    /// The status text `delegated_runs.status` stores.
    pub(super) const fn status_name(&self) -> &'static str {
        match self {
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted { .. } => "interrupted",
        }
    }

    fn result(&self) -> Option<&str> {
        match self {
            Self::Completed { result } => result.as_deref(),
            Self::Failed { .. } | Self::Cancelled | Self::Interrupted { .. } => None,
        }
    }

    fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { error } | Self::Interrupted { error } => error.as_deref(),
            Self::Completed { .. } | Self::Cancelled => None,
        }
    }

    /// Encodes the outcome for `delegated_runs.outcome_json`.
    pub(super) fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    fn decode(status: &str, json: &str) -> Result<Self, Error> {
        let outcome: Self = serde_json::from_str(json).map_err(|error| {
            Error::corrupt(format_args!(
                "a stored delegation outcome is malformed: {error}"
            ))
        })?;
        if outcome.status_name() != status {
            return Err(Error::corrupt(
                "a stored delegation outcome does not match its status",
            ));
        }
        Ok(outcome)
    }
}

impl DelegatedRun {
    /// The wire task: the durable row plus its environment's live
    /// `reachable`, which never changes how the row is read.
    pub(crate) fn wire(&self, reachable: bool) -> ChildThread {
        let (result, error) = match &self.state {
            TaskState::Ended(outcome) => (
                outcome.result().map(str::to_owned),
                outcome.error().map(str::to_owned),
            ),
            TaskState::Pending { .. } | TaskState::Running => (None, None),
        };
        ChildThread {
            id: self.child,
            parent: self.parent,
            environment: self.environment.clone(),
            started: self.started,
            run: self.run,
            status: self.state.status(),
            reachable,
            title: self.title.clone(),
            result,
            error,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct DelegatedRow {
    id: Vec<u8>,
    parent: Vec<u8>,
    environment: String,
    title: String,
    request_json: Option<String>,
    outcome_json: Option<String>,
    started: i64,
    status: String,
    stop: i64,
    child: Vec<u8>,
    run: Option<Vec<u8>>,
    dispatched: i64,
}

/// How a stored spawn admits its new child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredPlacement {
    Existing,
    Register,
    Unattached,
}

/// The pending task's input a `delegated_runs` row holds in `request_json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StoredRequest {
    Spawn {
        text: String,
        placement: StoredPlacement,
        project: Option<String>,
        worktree: Option<WorktreeTarget>,
        harness: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
    },
    FollowUp {
        text: String,
    },
}

impl StoredRequest {
    fn of(delegation: &Delegation) -> Self {
        match &delegation.target {
            Target::Spawn {
                placement,
                worktree,
                harness,
                model,
                thinking,
                ..
            } => {
                let (placement, project) = match placement {
                    Placement::Existing(project) => {
                        (StoredPlacement::Existing, Some(project.clone()))
                    }
                    Placement::Register(project) => {
                        (StoredPlacement::Register, Some(project.clone()))
                    }
                    Placement::Unattached => (StoredPlacement::Unattached, None),
                };
                Self::Spawn {
                    text: delegation.text.clone(),
                    placement,
                    project,
                    worktree: worktree.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    thinking: thinking.clone(),
                }
            }
            Target::FollowUp(_) => Self::FollowUp {
                text: delegation.text.clone(),
            },
        }
    }

    fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    fn decode(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|error| {
            Error::corrupt(format_args!(
                "a stored delegation request is malformed: {error}"
            ))
        })
    }

    fn into_delegation(self, environment: &str, child: ThreadId) -> Result<Delegation, Error> {
        match self {
            Self::FollowUp { text } => Ok(Delegation {
                text,
                target: Target::FollowUp(child),
            }),
            Self::Spawn {
                text,
                placement,
                project,
                worktree,
                harness,
                model,
                thinking,
            } => {
                let placement = match (placement, project) {
                    (StoredPlacement::Existing, Some(project)) => Placement::Existing(project),
                    (StoredPlacement::Register, Some(project)) => Placement::Register(project),
                    (StoredPlacement::Unattached, None) => Placement::Unattached,
                    (StoredPlacement::Existing | StoredPlacement::Register, None)
                    | (StoredPlacement::Unattached, Some(_)) => {
                        return Err(Error::corrupt(
                            "a stored spawn placement does not match its project",
                        ));
                    }
                };
                Ok(Delegation {
                    text,
                    target: Target::Spawn {
                        environment: environment.to_owned(),
                        placement,
                        worktree,
                        harness,
                        model,
                        thinking,
                    },
                })
            }
        }
    }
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

impl DelegatedRow {
    fn decode(self) -> Result<DelegatedRun, Error> {
        let child = ThreadId::from_stored(&self.child)?;
        let started = self.started != 0;
        let state = match self.status.as_str() {
            "pending" => {
                let request_json = self
                    .request_json
                    .as_deref()
                    .ok_or_else(|| Error::corrupt("a pending task has no request"))?;
                let stored = StoredRequest::decode(request_json)?;
                if matches!(stored, StoredRequest::FollowUp { .. }) != started {
                    return Err(Error::corrupt(
                        "a stored delegation request does not match whether its child started",
                    ));
                }
                let input = stored.into_delegation(&self.environment, child)?;
                TaskState::Pending {
                    input,
                    dispatch: if self.dispatched != 0 {
                        Dispatch::PossiblyReceived
                    } else {
                        Dispatch::Unsent
                    },
                }
            }
            "running" => TaskState::Running,
            status => {
                let outcome_json = self
                    .outcome_json
                    .as_deref()
                    .ok_or_else(|| Error::corrupt("a settled task has no outcome"))?;
                TaskState::Ended(Outcome::decode(status, outcome_json)?)
            }
        };
        Ok(DelegatedRun {
            id: RunId::from_stored(&self.id)?,
            child,
            run: self.run.as_deref().map(RunId::from_stored).transpose()?,
            parent: ThreadId::from_stored(&self.parent)?,
            environment: self.environment,
            title: self.title,
            started,
            stop: self.stop != 0,
            state,
        })
    }
}

impl Selection {
    #[expect(
        clippy::too_many_lines,
        reason = "selection folds dispatched tasks and waiting parents in one transaction"
    )]
    async fn select(self, db: &mut SqliteConnection) -> Result<Vec<DelegatedRun>, Error> {
        let rows = match self {
            Self::Id(id) => {
                let id_key = id.stored();
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
                 FROM delegated_runs WHERE id = ?1 ORDER BY seq",
                    id_key,
                )
                .fetch_all(&mut *db)
                .await?
            }
            Self::Latest => {
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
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
            Self::ChildLatest(child) => {
                let child_key = child.stored();
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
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
            Self::ParentLatest(parent) => {
                let parent_key = parent.map(StoredId::stored);
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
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
            Self::ParentRequest(parent, request) => {
                let parent_key = parent.stored();
                let request_value = request;
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
                 FROM delegated_runs WHERE parent = ?1 AND request_id = ?2 ORDER BY seq",
                    parent_key,
                    request_value,
                )
                .fetch_all(&mut *db)
                .await?
            }
            Self::ChildRun(child, run) => {
                let child_key = child.stored();
                let run_key = run.stored();
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
                 FROM delegated_runs WHERE child = ?1 AND run = ?2 ORDER BY seq",
                    child_key,
                    run_key,
                )
                .fetch_all(&mut *db)
                .await?
            }
            Self::Unfinished => {
                sqlx::query_as!(
                    DelegatedRow,
                    "SELECT id, parent, environment, title, request_json, outcome_json, started, status,
                        stop, child, run, dispatched
                 FROM delegated_runs WHERE status IN ('pending', 'running') ORDER BY seq",
                )
                .fetch_all(&mut *db)
                .await?
            }
        };
        rows.into_iter().map(DelegatedRow::decode).collect()
    }
}

async fn read(db: &mut SqliteConnection, id: RunId) -> Result<Option<DelegatedRun>, Error> {
    Ok(Selection::Id(id).select(db).await?.pop())
}

/// Records a running delegation from `parent` to `child` in this environment.
#[cfg(feature = "test-util")]
pub(in crate::workspace) async fn record_running(
    tx: &mut Tx,
    parent: ThreadId,
    child: ThreadId,
) -> Result<RunId, Error> {
    let id = RunId::new();
    sqlx::query!(
        "INSERT INTO delegated_runs
         (id, parent, environment, title, child, started, status)
         VALUES (?1, ?2, 'test', 'sim', ?3, 1, 'running')",
        id.stored(),
        parent.stored(),
        child.stored(),
    )
    .execute(&mut **tx)
    .await?;
    tx.dirty.child(child);
    tx.dirty.thread_summary(parent);
    tx.dirty.work(Work::Delegation(id));
    Ok(id)
}

/// Finishes every running delegation of `parent` as completed.
#[cfg(feature = "test-util")]
pub(in crate::workspace) async fn finish_running(
    tx: &mut Tx,
    parent: ThreadId,
) -> Result<(), Error> {
    let outcome = Outcome::Completed {
        result: Some("done".to_owned()),
    };
    let outcome_status = outcome.status_name();
    let outcome_json = outcome.encode()?;
    let children: Vec<Vec<u8>> = sqlx::query_scalar!(
        "UPDATE delegated_runs SET status = ?2, outcome_json = ?3
         WHERE parent = ?1 AND status = 'running'
         RETURNING child",
        parent.stored(),
        outcome_status,
        outcome_json,
    )
    .fetch_all(&mut **tx)
    .await?;
    for child in &children {
        tx.dirty.child(ThreadId::from_stored(child)?);
    }
    if !children.is_empty() {
        tx.dirty.thread_summary(parent);
    }
    Ok(())
}

pub(super) async fn read_child(
    db: &mut SqliteConnection,
    child: ThreadId,
) -> Result<Option<DelegatedRun>, Error> {
    Ok(Selection::ChildLatest(child).select(db).await?.pop())
}

pub(super) async fn all_children(db: &mut SqliteConnection) -> Result<Vec<DelegatedRun>, Error> {
    Selection::Latest.select(db).await
}

/// Asks every unfinished task `thread` delegated to stop, waking each
/// task's driver to pass the stop on. The stop is internal to the driver:
/// no projection shows it.
pub(super) async fn stop_delegations_of(tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
    let thread_key = thread.stored();
    let stopped = sqlx::query_scalar!(
        "UPDATE delegated_runs SET stop = 1
         WHERE parent = ?1 AND status IN ('pending', 'running') AND stop = 0
         RETURNING id",
        thread_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    for id in stopped {
        tx.dirty.work(Work::Delegation(RunId::from_stored(&id)?));
    }
    Ok(())
}

/// Releases the delegations of a thread being deleted: settled ones go, and
/// the rest stay, stopped, until their children have been told. Each child
/// it delegated to leaves the directory with it.
pub(super) async fn release_delegations_of(tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
    stop_delegations_of(tx, thread).await?;
    let thread_key = thread.stored();
    let children = sqlx::query_scalar!(
        "SELECT DISTINCT child FROM delegated_runs WHERE parent = ?1",
        thread_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    for child in children {
        tx.dirty.child(ThreadId::from_stored(&child)?);
    }
    sqlx::query!(
        "DELETE FROM delegated_runs
         WHERE parent = ?1 AND status NOT IN ('pending', 'running')",
        thread_key,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Outcome of recording a delegated run.
pub(crate) enum RecordedDelegation {
    /// Newly recorded delegation that needs dispatch, with its input.
    New {
        task: DelegatedRun,
        input: Delegation,
    },
    /// Earlier delegation matched by idempotency key.
    Existing(DelegatedRun),
}

/// The latest task of `parent`'s child `child`, which must have reached it:
/// a follow-up goes where that task went.
async fn delivered_child(
    db: &mut SqliteConnection,
    parent: ThreadId,
    child: ThreadId,
) -> Result<DelegatedRun, Error> {
    let prior = read_child(db, child)
        .await?
        .filter(|prior| prior.parent == parent)
        .ok_or(Error::NoChild(child))?;
    if !prior.started || matches!(prior.state, TaskState::Pending { .. }) {
        return Err(Error::invalid("the child thread has an undelivered task"));
    }
    Ok(prior)
}

impl Workspace {
    /// Records a task `parent` delegates, or returns the one an earlier
    /// request with the same id recorded.
    #[expect(
        clippy::too_many_arguments,
        reason = "recording a delegation needs its parent, request identity, title, task, and authority"
    )]
    pub(crate) async fn record_delegation(
        self: &Arc<Self>,
        parent: ThreadId,
        request_id: Option<String>,
        title: String,
        delegation: Delegation,
        authority: Option<AgentAuthority>,
    ) -> Result<RecordedDelegation, Error> {
        self.db
            .write(move |mut tx| async move {
                if let Some(authority) = authority {
                    authority.authorize(&mut tx).await?;
                }
                threads::require_thread(&mut tx, parent).await?;
                if let Some(request) = &request_id
                    && let Some(task) = Selection::ParentRequest(parent, request.clone())
                        .select(&mut tx)
                        .await?
                        .pop()
                {
                    return tx.commit(RecordedDelegation::Existing(task));
                }
                let Destination {
                    environment,
                    child,
                    started,
                } = delegation.target.destination(&mut tx, parent).await?;
                let request_json = StoredRequest::of(&delegation).encode()?;
                let id = RunId::new();
                let id_key = id.stored();
                let parent_key = parent.stored();
                let child_key = child.stored();
                sqlx::query!(
                    "INSERT INTO delegated_runs
                     (id, parent, environment, request_id, title, request_json,
                      status, child, started)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                    id_key,
                    parent_key,
                    environment,
                    request_id,
                    title,
                    request_json,
                    child_key,
                    started,
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.child(child);
                tx.dirty.thread_summary(parent);
                tx.dirty.work(Work::Delegation(id));
                let task = read(&mut tx, id)
                    .await?
                    .ok_or_else(|| Error::corrupt("task vanished"))?;
                tx.commit(RecordedDelegation::New {
                    task,
                    input: delegation,
                })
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
                Some(run) => Ok(Selection::ChildRun(id, run).select(db).await?.pop()),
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
            .read(async move |db| Selection::ParentLatest(parent).select(db).await)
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
            .write(move |mut tx| async move {
                let peers = Arc::make_mut(&mut tx.live.peers);
                let changed = if reachable {
                    peers.insert(environment.clone())
                } else {
                    peers.remove(&environment)
                };
                if changed {
                    let children = all_children(&mut tx).await?;
                    for task in children
                        .iter()
                        .filter(|task| task.environment == environment)
                    {
                        tx.dirty.child(task.child);
                    }
                }
                tx.commit(())
            })
            .await
    }

    /// The delegations whose parent has yet to be told how they ended.
    pub(crate) async fn unfinished_delegations(&self) -> Result<Vec<DelegatedRun>, Error> {
        self.db
            .read(async |db| Selection::Unfinished.select(db).await)
            .await
    }

    /// A stop can settle without contacting the owner only before dispatch.
    /// Only the task's own driver reads `dispatched`, so it marks nothing.
    pub(crate) async fn begin_delivery(&self, id: RunId) -> Result<bool, Error> {
        self.db
            .write(move |mut tx| async move {
                let id_key = id.stored();
                let dispatched = sqlx::query!(
                    "UPDATE delegated_runs SET dispatched = 1
                     WHERE id = ?1 AND status = 'pending' AND stop = 0",
                    id_key,
                )
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit(dispatched != 0)
            })
            .await
    }

    /// Records the launched thread and the exact run the parent will wait on.
    pub(crate) async fn delegation_started(
        self: &Arc<Self>,
        id: RunId,
        launched: viz_protocol::Launched,
    ) -> Result<(), Error> {
        self.db
            .write(move |mut tx| async move {
                let Some(previous) = read(&mut tx, id).await? else {
                    return tx.commit(());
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
                     status = 'running', request_json = NULL
                     WHERE id = ?1 AND status = 'pending'",
                    id_key,
                    launched_thread_key,
                    launched_run_key,
                )
                .execute(&mut *tx)
                .await?;
                // A task whose parent was deleted while it launched left the
                // directory with its parent.
                if threads::thread_exists(&mut tx, previous.parent).await? {
                    tx.dirty.child(previous.child);
                }
                tx.dirty.work(Work::Delegation(id));
                tx.commit(())
            })
            .await
    }

    /// Records how a task ended, unless it already had. A task whose parent
    /// is gone left the directory with it and is forgotten.
    pub(crate) async fn delegation_finished(
        self: &Arc<Self>,
        id: RunId,
        outcome: Outcome,
    ) -> Result<(), Error> {
        self.db
            .write(move |mut tx| async move {
                let id_key = id.stored();
                let outcome_status = outcome.status_name();
                let outcome_json = outcome.encode()?;
                let ended = sqlx::query!(
                    "UPDATE delegated_runs
                     SET status = ?2, request_json = NULL, outcome_json = ?3
                     WHERE id = ?1 AND status IN ('pending', 'running')
                     RETURNING parent, child",
                    id_key,
                    outcome_status,
                    outcome_json,
                )
                .fetch_optional(&mut *tx)
                .await?;
                let Some(ended) = ended else {
                    return tx.commit(());
                };
                let parent = ThreadId::from_stored(&ended.parent)?;
                if threads::thread_exists(&mut tx, parent).await? {
                    tx.dirty.child(ThreadId::from_stored(&ended.child)?);
                    tx.dirty.thread_summary(parent);
                } else {
                    let id_key = id.stored();
                    sqlx::query!("DELETE FROM delegated_runs WHERE id = ?1", id_key,)
                        .execute(&mut *tx)
                        .await?;
                }
                // Whoever waits on the task wakes either way.
                tx.dirty.work(Work::Delegation(id));
                tx.commit(())
            })
            .await
    }

    /// Asks a task to stop; `parent`, when given, must have delegated it.
    pub(crate) async fn cancel_child(
        self: &Arc<Self>,
        id: ThreadId,
        parent: Option<ThreadId>,
        authority: Option<AgentAuthority>,
    ) -> Result<DelegatedRun, Error> {
        self.db
            .write(move |mut tx| async move {
                if let Some(authority) = authority {
                    authority.authorize(&mut tx).await?;
                }
                let task = read_child(&mut tx, id)
                    .await?
                    .filter(|task| parent.is_none_or(|parent| parent == task.parent))
                    .ok_or(Error::NoChild(id))?;
                if task.state.status().is_settled() || task.stop {
                    return tx.commit(task);
                }
                let id_key = id.stored();
                let stopped = sqlx::query_scalar!(
                    "UPDATE delegated_runs SET stop = 1
                     WHERE child = ?1 AND status IN ('pending', 'running') AND stop = 0
                     RETURNING id",
                    id_key,
                )
                .fetch_all(&mut *tx)
                .await?;
                for stopped in stopped {
                    tx.dirty
                        .work(Work::Delegation(RunId::from_stored(&stopped)?));
                }
                tx.commit(DelegatedRun { stop: true, ..task })
            })
            .await
    }

    /// Forgets a task whose launch was refused outright, which its delegating
    /// call reports itself.
    pub(crate) async fn forget_delegation(self: &Arc<Self>, id: RunId) -> Result<(), Error> {
        self.db
            .write(move |mut tx| async move {
                let id_key = id.stored();
                let forgotten = sqlx::query!(
                    "DELETE FROM delegated_runs WHERE id = ?1 RETURNING parent, child",
                    id_key,
                )
                .fetch_optional(&mut *tx)
                .await?;
                let Some(forgotten) = forgotten else {
                    return tx.commit(());
                };
                let parent = ThreadId::from_stored(&forgotten.parent)?;
                if threads::thread_exists(&mut tx, parent).await? {
                    tx.dirty.child(ThreadId::from_stored(&forgotten.child)?);
                    tx.dirty.thread_summary(parent);
                }
                tx.dirty.work(Work::Delegation(id));
                tx.commit(())
            })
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
