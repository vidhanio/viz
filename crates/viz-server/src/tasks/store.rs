//! SQLite persistence for tasks and stopped run families.

use std::collections::{HashMap, HashSet};

use toasty::{Embed, Executor, Model};
use viz_protocol::{TaskId, peer::Received};

use super::Job;
use crate::{
    error::Error,
    wire::{RunId, TaskStatus, ThreadId},
    workspace::{
        decisions::tasks::{
            self as decisions, Delivery, Family, Orphan, Phase, WakeEdge, WakeMode,
        },
        runs::{by_ids, read_run, steer_edges},
    },
};

#[derive(Debug, Embed)]
#[column(type = text)]
pub(crate) enum StoredPhase {
    Pending,
    Offered,
    Retracting,
    Accepted,
    Cancelling,
    Settled,
}

#[derive(Debug, Embed)]
#[column(type = text)]
pub(crate) enum StoredDelivery {
    Prompt,
    EntryOnly,
    Delivered,
}

#[derive(Debug, Embed)]
#[column(type = text)]
pub(crate) enum StoredTaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Model)]
#[table = "agent_tasks"]
pub(crate) struct StoredTask {
    /// Keeps the insertion order used by the task list.
    #[key]
    #[auto]
    seq: i64,
    #[unique]
    id: Vec<u8>,
    parent: Vec<u8>,
    parent_run: Option<Vec<u8>>,
    environment: String,
    thread: Option<Vec<u8>>,
    run: Option<Vec<u8>>,
    status: StoredTaskStatus,
    title: String,
    result: Option<String>,
    error: Option<String>,
    payload: Option<String>,
    request_id: Option<String>,
    phase: StoredPhase,
    delivery: StoredDelivery,
    wake_run: Option<Vec<u8>>,
    dismissed: bool,
}

impl StoredTask {
    fn into_record(self) -> Result<Stored, Error> {
        Ok(Stored {
            id: task_id(&self.id)?,
            parent: thread_id(&self.parent)?,
            parent_run: self.parent_run.as_deref().map(run_id).transpose()?,
            environment: self.environment,
            title: self.title,
            state: decisions::Task {
                phase: self
                    .phase
                    .into_phase(self.thread.as_deref(), self.run.as_deref())?,
                status: match self.status {
                    StoredTaskStatus::Queued => TaskStatus::Queued,
                    StoredTaskStatus::Running => TaskStatus::Running,
                    StoredTaskStatus::Completed => TaskStatus::Completed,
                    StoredTaskStatus::Failed => TaskStatus::Failed,
                    StoredTaskStatus::Cancelled => TaskStatus::Cancelled,
                },
                delivery: self.delivery.into_delivery(self.wake_run.as_deref())?,
                result: self.result,
                error: self.error,
                dismissed: self.dismissed,
            },
        })
    }
}

impl StoredDelivery {
    fn into_delivery(self, wake: Option<&[u8]>) -> Result<Delivery, Error> {
        Ok(match self {
            Self::Prompt => Delivery::Owed(WakeMode::Prompt),
            Self::EntryOnly => Delivery::Owed(WakeMode::EntryOnly),
            Self::Delivered => Delivery::Delivered(wake.map(run_id).transpose()?),
        })
    }
}

impl StoredPhase {
    fn into_phase(self, thread: Option<&[u8]>, run: Option<&[u8]>) -> Result<Phase, Error> {
        let receipt = match (thread, run) {
            (Some(thread), Some(run)) => Some(Received {
                thread: ThreadId::from_uuid(
                    uuid::Uuid::from_slice(thread).map_err(Error::corrupt)?,
                ),
                run: run_id(run)?,
            }),
            (None, None) => None,
            _ => return Err(Error::corrupt("half a task receipt")),
        };
        match (self, receipt) {
            (Self::Pending, None) => Ok(Phase::Pending),
            (Self::Offered, None) => Ok(Phase::Offered),
            (Self::Retracting, None) => Ok(Phase::Retracting),
            (Self::Accepted, Some(receipt)) => Ok(Phase::Accepted(receipt)),
            (Self::Cancelling, Some(receipt)) => Ok(Phase::Cancelling(receipt)),
            (Self::Settled, receipt) => Ok(Phase::Settled(receipt)),
            (phase, _) => Err(Error::corrupt(format_args!("task phase {phase:?}"))),
        }
    }
}

fn run_id(bytes: &[u8]) -> Result<RunId, Error> {
    uuid::Uuid::from_slice(bytes)
        .map(RunId::from_uuid)
        .map_err(Error::corrupt)
}

pub(crate) async fn read_task(
    db: &mut dyn Executor,
    id: TaskId,
    parent: Option<ThreadId>,
) -> Result<Stored, Error> {
    let mut query = StoredTask::filter_by_id(id.as_uuid().as_bytes().to_vec());
    if let Some(parent) = parent {
        query = query.filter(
            StoredTask::fields()
                .parent()
                .eq(parent.as_uuid().as_bytes().to_vec()),
        );
    }
    query
        .first()
        .exec(db)
        .await?
        .ok_or(Error::NoTask(id))?
        .into_record()
}

pub(super) async fn list_tasks(
    db: &mut dyn Executor,
    parent: Option<ThreadId>,
) -> Result<Vec<Stored>, Error> {
    let fields = StoredTask::fields();
    let mut query = StoredTask::filter(fields.dismissed().eq(false));
    if let Some(parent) = parent {
        query = query.filter(fields.parent().eq(parent.as_uuid().as_bytes().to_vec()));
    }
    query
        .order_by(fields.seq().desc())
        .exec(db)
        .await?
        .into_iter()
        .map(StoredTask::into_record)
        .collect()
}

#[derive(Debug, Model)]
#[table = "stopped_task_runs"]
#[key(thread, run)]
pub(crate) struct StoppedTaskRun {
    thread: Vec<u8>,
    run: Vec<u8>,
    handled: bool,
}

#[derive(Debug, Model)]
#[table = "task_follow_ups"]
#[key(environment, task, run)]
pub(crate) struct StoredFollowUp {
    environment: String,
    task: Vec<u8>,
    run: Vec<u8>,
    thread: Vec<u8>,
    text: String,
}

impl StoredFollowUp {
    pub(super) async fn message(
        db: &mut dyn Executor,
        environment: &str,
        task: TaskId,
        run: RunId,
    ) -> Result<Option<(ThreadId, String)>, Error> {
        Self::filter_by_environment_and_task_and_run(
            environment,
            task.as_uuid().as_bytes().to_vec(),
            run.as_uuid().as_bytes().to_vec(),
        )
        .first()
        .exec(db)
        .await?
        .map(|record| Ok((thread_id(&record.thread)?, record.text)))
        .transpose()
    }

    pub(super) async fn acknowledge(
        db: &mut dyn Executor,
        environment: &str,
        task: TaskId,
        run: RunId,
    ) -> Result<(), Error> {
        Self::delete_by_environment_and_task_and_run(
            db,
            environment,
            task.as_uuid().as_bytes().to_vec(),
            run.as_uuid().as_bytes().to_vec(),
        )
        .await?;
        Ok(())
    }
}

pub(super) async fn pending_jobs(db: &mut dyn Executor) -> Result<Vec<Job>, Error> {
    let tasks = StoredTask::fields();
    let stopped = StoppedTaskRun::fields();
    let pending_tasks = StoredTask::filter(tasks.delivery().ne(StoredDelivery::Delivered))
        .select(tasks.id())
        .exec(db)
        .await?;
    let pending_stops = StoppedTaskRun::filter(stopped.handled().eq(false))
        .select((stopped.thread(), stopped.run()))
        .exec(db)
        .await?;
    let follow_ups = first_follow_ups(db).await?;
    let mut jobs = Vec::with_capacity(pending_tasks.len() + pending_stops.len() + follow_ups.len());
    for id in pending_tasks {
        jobs.push(Job::Task(task_id(&id)?));
    }
    for (thread, run) in pending_stops {
        jobs.push(Job::Stop {
            thread: thread_id(&thread)?,
            run: run_id(&run)?,
        });
    }
    jobs.extend(follow_ups);
    Ok(jobs)
}

/// SQLite selects one continuation per outbox stream without reading the entire
/// backlog. Toasty's typed queries cannot express a grouped minimum.
async fn first_follow_ups(db: &mut dyn Executor) -> Result<Vec<Job>, Error> {
    use toasty::stmt::Value;

    toasty::sql::query(
        "SELECT environment, task, min(run) FROM task_follow_ups GROUP BY environment, task",
    )
    .exec(db)
    .await?
    .into_iter()
    .map(|row| {
        let Value::Record(row) = row else {
            return Err(Error::corrupt("expected a task outbox row"));
        };
        let [
            Value::String(environment),
            Value::Bytes(task),
            Value::Bytes(run),
        ] = <[Value; 3]>::try_from(row.fields)
            .map_err(|_| Error::corrupt("unexpected task outbox row width"))?
        else {
            return Err(Error::corrupt("unexpected task outbox row types"));
        };
        Ok(Job::FollowUp {
            environment,
            task: task_id(&task)?,
            run: run_id(&run)?,
        })
    })
    .collect()
}

fn thread_id(bytes: &[u8]) -> Result<ThreadId, Error> {
    uuid::Uuid::from_slice(bytes)
        .map(ThreadId::from_uuid)
        .map_err(Error::corrupt)
}

fn task_id(bytes: &[u8]) -> Result<TaskId, Error> {
    uuid::Uuid::from_slice(bytes)
        .map(TaskId::from_uuid)
        .map_err(Error::corrupt)
}

pub(crate) async fn is_stopping(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
) -> Result<bool, Error> {
    let fields = StoppedTaskRun::fields();
    let query = StoppedTaskRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.run().eq(run.as_uuid().as_bytes().to_vec())),
    );
    Ok(query.count().exec(db).await? != 0)
}

pub(crate) async fn find_request(
    db: &mut dyn Executor,
    parent: ThreadId,
    request: &str,
) -> Result<Option<TaskId>, Error> {
    let fields = StoredTask::fields();
    StoredTask::filter(
        fields
            .parent()
            .eq(parent.as_uuid().as_bytes().to_vec())
            .and(fields.request_id().eq(Some(request.to_owned()))),
    )
    .select(fields.id())
    .first()
    .exec(db)
    .await?
    .map(|id| task_id(&id))
    .transpose()
}

pub(super) async fn save_task(
    db: &mut dyn Executor,
    id: TaskId,
    task: decisions::Task,
) -> Result<(), Error> {
    let phase = match task.phase {
        Phase::Pending => StoredPhase::Pending,
        Phase::Offered => StoredPhase::Offered,
        Phase::Retracting => StoredPhase::Retracting,
        Phase::Accepted(_) => StoredPhase::Accepted,
        Phase::Cancelling(_) => StoredPhase::Cancelling,
        Phase::Settled(_) => StoredPhase::Settled,
    };
    let status = match task.status {
        TaskStatus::Queued => StoredTaskStatus::Queued,
        TaskStatus::Running => StoredTaskStatus::Running,
        TaskStatus::Completed => StoredTaskStatus::Completed,
        TaskStatus::Failed => StoredTaskStatus::Failed,
        TaskStatus::Cancelled => StoredTaskStatus::Cancelled,
    };
    let (delivery, wake) = match task.delivery {
        Delivery::Owed(WakeMode::Prompt) => (StoredDelivery::Prompt, None),
        Delivery::Owed(WakeMode::EntryOnly) => (StoredDelivery::EntryOnly, None),
        Delivery::Delivered(wake) => (StoredDelivery::Delivered, wake),
    };
    let receipt = task.phase.receipt();
    let update = StoredTask::filter_by_id(id.as_uuid().as_bytes().to_vec())
        .update()
        .phase(phase)
        .thread(receipt.map(|taken| taken.thread.as_uuid().as_bytes().to_vec()))
        .run(receipt.map(|taken| taken.run.as_uuid().as_bytes().to_vec()))
        .status(status)
        .delivery(delivery)
        .wake_run(wake.map(|run| run.as_uuid().as_bytes().to_vec()))
        .result(task.result)
        .error(task.error)
        .dismissed(task.dismissed);
    let update = if task.phase.offerable() {
        update
    } else {
        update.payload(None::<String>)
    };
    update.exec(db).await?;
    Ok(())
}

/// A task as stored: its identity, and the state decisions are made on.
pub(crate) struct Stored {
    pub(crate) id: TaskId,
    pub(crate) parent: ThreadId,
    pub(crate) parent_run: Option<RunId>,
    pub(crate) environment: String,
    pub(crate) title: String,
    pub(crate) state: decisions::Task,
}

/// A remote task to record before its offer leaves.
#[derive(Clone, Copy)]
pub(super) struct New<'a> {
    pub(super) id: &'a TaskId,
    pub(super) parent: ThreadId,
    pub(super) parent_run: Option<RunId>,
    pub(super) environment: &'a str,
    pub(super) title: &'a str,
    pub(super) payload: &'a str,
    pub(super) request_id: Option<&'a str>,
}

/// A local task admitted directly into [`StoredPhase::Accepted`], skipping
/// `payload`, `task_receipts`, and `task_retractions`.
#[derive(Clone, Copy)]
pub(crate) struct LocalNew<'a> {
    pub(crate) id: &'a TaskId,
    pub(crate) parent: ThreadId,
    pub(crate) parent_run: Option<RunId>,
    pub(crate) environment: &'a str,
    pub(crate) thread: ThreadId,
    pub(crate) run: RunId,
    pub(crate) title: &'a str,
    pub(crate) request_id: Option<&'a str>,
}

#[derive(Default)]
pub(crate) struct ReleasedTasks {
    pub(crate) stopped: Vec<TaskId>,
    pub(crate) removed: Vec<TaskId>,
}

/// Release what a deleted thread delegated, and its stop requests. Tasks still
/// under way are stopped first (see [`decisions::orphan`]).
pub(crate) async fn release(
    db: &mut dyn Executor,
    parent: ThreadId,
) -> Result<ReleasedTasks, Error> {
    let key = parent.as_uuid().as_bytes().to_vec();
    let tasks = StoredTask::filter(StoredTask::fields().parent().eq(key.clone()))
        .exec(db)
        .await?;
    let mut released = ReleasedTasks::default();
    for task in tasks {
        let task = task.into_record()?;
        match decisions::orphan(&task.state) {
            Orphan::Remove => {
                StoredTask::delete_by_id(db, task.id.as_uuid().as_bytes().to_vec()).await?;
                released.removed.push(task.id);
            }
            Orphan::Stop(next) => {
                save_task(db, task.id, next).await?;
                released.stopped.push(task.id);
            }
        }
    }
    StoppedTaskRun::filter(StoppedTaskRun::fields().thread().eq(key))
        .delete()
        .exec(db)
        .await?;
    Ok(released)
}

pub(super) async fn insert(db: &mut dyn Executor, new: New<'_>) -> Result<(), Error> {
    StoredTask::create()
        .id(new.id.as_uuid().as_bytes().to_vec())
        .parent(new.parent.as_uuid().as_bytes().to_vec())
        .parent_run(new.parent_run.map(|run| run.as_uuid().as_bytes().to_vec()))
        .environment(new.environment)
        .title(new.title)
        .payload(Some(new.payload.to_owned()))
        .request_id(new.request_id.map(str::to_owned))
        .phase(StoredPhase::Pending)
        .status(StoredTaskStatus::Queued)
        .delivery(StoredDelivery::Prompt)
        .dismissed(false)
        .exec(db)
        .await?;
    Ok(())
}

/// Inserts a locally admitted task directly in [`StoredPhase::Accepted`].
pub(crate) async fn insert_accepted(
    db: &mut dyn Executor,
    new: LocalNew<'_>,
) -> Result<Stored, Error> {
    StoredTask::create()
        .id(new.id.as_uuid().as_bytes().to_vec())
        .parent(new.parent.as_uuid().as_bytes().to_vec())
        .parent_run(new.parent_run.map(|run| run.as_uuid().as_bytes().to_vec()))
        .environment(new.environment)
        .thread(Some(new.thread.as_uuid().as_bytes().to_vec()))
        .run(Some(new.run.as_uuid().as_bytes().to_vec()))
        .title(new.title)
        .request_id(new.request_id.map(str::to_owned))
        .phase(StoredPhase::Accepted)
        .status(StoredTaskStatus::Queued)
        .delivery(StoredDelivery::Prompt)
        .dismissed(false)
        .exec(db)
        .await?;
    Ok(Stored {
        id: *new.id,
        parent: new.parent,
        parent_run: new.parent_run,
        environment: new.environment.to_owned(),
        title: new.title.to_owned(),
        state: decisions::Task {
            phase: Phase::Accepted(Received {
                thread: new.thread,
                run: new.run,
            }),
            status: TaskStatus::Queued,
            delivery: Delivery::Owed(WakeMode::Prompt),
            result: None,
            error: None,
            dismissed: false,
        },
    })
}

/// Local tasks whose child thread is `thread`, used to match autonomous
/// continuations without writing local rows to `task_receipts`.
pub(crate) async fn local_receipts(
    db: &mut dyn Executor,
    environment: &str,
    thread: ThreadId,
) -> Result<Vec<(TaskId, RunId)>, Error> {
    let fields = StoredTask::fields();
    StoredTask::filter(
        fields
            .environment()
            .eq(environment)
            .and(
                fields
                    .thread()
                    .eq(Some(thread.as_uuid().as_bytes().to_vec())),
            )
            .and(fields.run().is_some()),
    )
    .select((fields.id(), fields.run()))
    .exec(db)
    .await?
    .into_iter()
    .map(|(id, run)| {
        let run = run
            .as_deref()
            .ok_or_else(|| Error::corrupt("local task with thread missing run"))?;
        Ok((task_id(&id)?, run_id(run)?))
    })
    .collect()
}

/// The offer to send for a task, while it may still be sent.
pub(super) async fn payload(db: &mut dyn Executor, id: TaskId) -> Result<Option<String>, Error> {
    Ok(StoredTask::filter_by_id(id.as_uuid().as_bytes().to_vec())
        .select(StoredTask::fields().payload())
        .first()
        .exec(db)
        .await?
        .flatten())
}

impl StoppedTaskRun {
    pub(crate) async fn record(
        db: &mut dyn Executor,
        thread: ThreadId,
        run: RunId,
    ) -> Result<(), Error> {
        Self::upsert_by_thread_and_run(
            thread.as_uuid().as_bytes().to_vec(),
            run.as_uuid().as_bytes().to_vec(),
        )
        .on_create(|create| create.handled(false))
        .on_update(|update| update.handled(false))
        .exec(db)
        .await?;
        Ok(())
    }

    pub(super) async fn finish(
        db: &mut dyn Executor,
        thread: ThreadId,
        run: RunId,
    ) -> Result<(), Error> {
        Self::filter_by_thread_and_run(
            thread.as_uuid().as_bytes().to_vec(),
            run.as_uuid().as_bytes().to_vec(),
        )
        .update()
        .handled(true)
        .exec(db)
        .await?;
        Ok(())
    }
}

#[derive(Debug, Model)]
#[table = "task_wakes"]
#[key(thread, task, sequence)]
pub(crate) struct StoredWake {
    thread: Vec<u8>,
    task: Vec<u8>,
    sequence: Vec<u8>,
    run: Option<Vec<u8>>,
}

/// Keep a stopped family's undelivered results from waking anyone, and cancel
/// what is still running. Returns every `(task, parent)` whose row changed.
pub(super) async fn suppress(
    db: &mut dyn Executor,
    members: Vec<Member>,
) -> Result<Vec<(TaskId, ThreadId)>, Error> {
    let mut changed = Vec::new();
    for member in members {
        if matches!(member.delivery, Delivery::Delivered(_)) && member.settled {
            continue;
        }
        let task = read_task(db, member.id, None).await?;
        if let Some(next) = decisions::decide(&task.state, decisions::Command::Suppress) {
            save_task(db, task.id, next).await?;
            changed.push((task.id, task.parent));
        }
    }
    Ok(changed)
}

/// Effects of stopping a thread's run families inside `Workspace::stop`.
pub(crate) struct StoppedFamilies {
    /// Tasks transitioned by suppression and needing change notifications.
    pub(crate) suppressed: Vec<(TaskId, ThreadId)>,
    /// Open descendant runs (queued wakes or steers, or an active descendant)
    /// belonging to the stopped families.
    pub(crate) family_runs: Vec<RunId>,
}

/// Records `StoppedTaskRun` and suppresses descendant tasks for every family
/// touched by stopping `thread` (either the specific `requested` run, or the
/// thread's active/queued runs and any open delegated tasks when `requested` is
/// `None`).
pub(crate) async fn stop_thread_families(
    db: &mut dyn Executor,
    thread: ThreadId,
    requested: Option<RunId>,
    active: Option<RunId>,
    queued: &[RunId],
) -> Result<StoppedFamilies, Error> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut suppressed = Vec::new();
    let mut family_runs = Vec::new();

    if let Some(run) = requested {
        if seen.insert(run) {
            roots.push(run);
        }
    } else {
        for run in active.into_iter().chain(queued.iter().copied()) {
            if seen.insert(run) {
                roots.push(run);
            }
        }
        let key = thread.as_uuid().as_bytes().to_vec();
        let fields = StoredTask::fields();
        let open_tasks = StoredTask::filter(
            fields.parent().eq(key).and(
                fields
                    .delivery()
                    .ne(StoredDelivery::Delivered)
                    .or(fields.phase().ne(StoredPhase::Settled)),
            ),
        )
        .select((fields.id(), fields.parent_run()))
        .exec(db)
        .await?;
        for (id, parent_run) in open_tasks {
            if let Some(parent_run) = parent_run {
                let run = run_id(&parent_run)?;
                if seen.insert(run) {
                    roots.push(run);
                }
            } else {
                let id = task_id(&id)?;
                let task = read_task(db, id, None).await?;
                if let Some(next) = decisions::decide(&task.state, decisions::Command::Suppress) {
                    save_task(db, task.id, next).await?;
                    suppressed.push((task.id, task.parent));
                }
            }
        }
    }

    for root in roots {
        let (family, members) = snapshot(db, thread, root).await?;
        if family.pending() {
            StoppedTaskRun::record(db, thread, root).await?;
            suppressed.extend(suppress(db, members).await?);
            family_runs.extend(family.active);
        }
    }

    Ok(StoppedFamilies {
        suppressed,
        family_runs,
    })
}

pub(super) async fn snapshot(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
) -> Result<(Family, Vec<Member>), Error> {
    let root = read_run(db, thread, Some(run)).await?;
    let family = family(db, thread, run).await?;
    let pending_delivery = family
        .tasks
        .iter()
        .any(|task| matches!(task.delivery, Delivery::Owed(_)) || !task.settled);
    let wakes = by_ids(db, thread, &family.wakes).await?;
    Ok((
        Family::from_runs(root, wakes, &family.steered, pending_delivery),
        family.tasks,
    ))
}

struct FamilyRows {
    tasks: Vec<Member>,
    wakes: HashSet<RunId>,
    steered: HashSet<RunId>,
}

/// What a family needs to know of a task, which excludes its result.
pub(super) struct Member {
    id: TaskId,
    parent: RunId,
    settled: bool,
    delivery: Delivery,
}

/// Original result wakes join the family after delivery is recorded. Follow-up
/// wakes join on their receipt, which is persisted with the new run.
async fn family(db: &mut dyn Executor, thread: ThreadId, run: RunId) -> Result<FamilyRows, Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    let tasks = StoredTask::fields();
    let members = StoredTask::filter(
        tasks
            .parent()
            .eq(key.clone())
            .and(tasks.parent_run().is_some()),
    )
    .select((
        tasks.id(),
        tasks.parent_run(),
        tasks.phase(),
        tasks.delivery(),
        tasks.wake_run(),
    ))
    .exec(db)
    .await?;
    let tasks = members
        .into_iter()
        .map(|(id, parent, phase, delivery, wake)| {
            let parent = parent
                .as_deref()
                .ok_or_else(|| Error::corrupt("task has no family root"))?;
            Ok(Member {
                id: task_id(&id)?,
                parent: run_id(parent)?,
                settled: matches!(phase, StoredPhase::Settled),
                delivery: delivery.into_delivery(wake.as_deref())?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let parents: HashMap<_, _> = tasks.iter().map(|task| (task.id, task.parent)).collect();
    let wake = StoredWake::fields();
    let wakes = StoredWake::filter(
        wake.thread()
            .eq(key)
            .and(wake.sequence().ne(Vec::<u8>::new()))
            .and(wake.run().is_some()),
    )
    .select((wake.task(), wake.run()))
    .exec(db)
    .await?;
    let mut edges = Vec::new();
    for (task, wake) in wakes {
        if let Some(parent) = parents.get(&task_id(&task)?)
            && let Some(wake) = wake
        {
            edges.push(WakeEdge {
                parent: *parent,
                wake: run_id(&wake)?,
            });
        }
    }
    edges.extend(tasks.iter().filter_map(|task| {
        let Delivery::Delivered(wake) = task.delivery else {
            return None;
        };
        Some(WakeEdge {
            parent: task.parent,
            wake: wake?,
        })
    }));
    let steers = steer_edges(db, thread).await?;
    edges.extend(
        steers
            .iter()
            .map(|&(parent, wake)| WakeEdge { parent, wake }),
    );
    let mut wakes = decisions::descendants(run, edges);
    let steered = steers
        .into_iter()
        .filter(|(from, _)| wakes.contains(from))
        .map(|(from, _)| from)
        .collect();
    let tasks = tasks
        .into_iter()
        .filter(|task| wakes.contains(&task.parent))
        .collect();
    wakes.remove(&run);
    Ok(FamilyRows {
        tasks,
        wakes,
        steered,
    })
}
