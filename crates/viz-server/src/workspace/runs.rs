//! Durable run persistence and the continuation outbox.

use std::collections::HashSet;

use toasty::{Embed, Executor, Json, Model};
use viz_protocol::{Prompt, QueuedInput, RunState, ThreadStatus, TurnUsage};

use super::{
    sql::{Conn, Row, exec, id_array, row, rows},
    store::{self, StoredThread},
};
use crate::{
    error::Error,
    wire::{EntryId, NewEntry, Run, RunId, RunKind, RunStatus, ThreadId},
    workspace::decisions::{
        lifecycle,
        runs::{self as decisions, Claim, Move, Place, Settlement},
        threads::Patch,
        titles,
    },
};

#[derive(Debug, Embed)]
#[column(type = text)]
pub(super) enum StoredRunKind {
    Prompt,
    Unprompted,
}

#[derive(Debug, Embed)]
#[column(type = text)]
pub(super) enum StoredRunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl From<StoredRunStatus> for RunStatus {
    fn from(status: StoredRunStatus) -> Self {
        match status {
            StoredRunStatus::Queued => Self::Queued,
            StoredRunStatus::Running => Self::Running,
            StoredRunStatus::Completed => Self::Completed,
            StoredRunStatus::Failed => Self::Failed,
            StoredRunStatus::Cancelled => Self::Cancelled,
            StoredRunStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Model)]
#[table = "runs"]
pub(super) struct StoredRun {
    #[key]
    id: Vec<u8>,
    thread: Vec<u8>,
    kind: StoredRunKind,
    status: StoredRunStatus,
    position: i64,
    request_id: Option<String>,
    #[column(type = text)]
    prompt: Json<Prompt>,
    prompt_entry: Option<Vec<u8>>,
    end_entry: Option<Vec<u8>>,
    answer: Option<String>,
    error: Option<String>,
    #[column(type = text)]
    usage: Option<Json<TurnUsage>>,
}

pub(super) async fn read_queue(
    db: &mut dyn Executor,
    thread: ThreadId,
    setup_failed: bool,
) -> Result<(Vec<QueuedInput>, ThreadStatus), Error> {
    let fields = StoredRun::fields();
    let runs = StoredRun::filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()));
    let queue = runs
        .clone()
        .filter(fields.status().eq(StoredRunStatus::Queued))
        .order_by((fields.position().asc(), fields.id().asc()))
        .select((fields.id(), fields.prompt()))
        .exec(db)
        .await?
        .into_iter()
        .map(|(id, prompt)| {
            Ok(QueuedInput {
                run: RunId::from_uuid(uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?),
                prompt: prompt.0,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let working = !queue.is_empty()
        || runs
            .clone()
            .filter(fields.status().eq(StoredRunStatus::Running))
            .select(fields.id())
            .first()
            .exec(db)
            .await?
            .is_some();
    let last = if working || setup_failed {
        None
    } else {
        runs.filter(fields.end_entry().ne(None::<Vec<u8>>))
            .order_by(fields.end_entry().desc())
            .select(fields.status())
            .first()
            .exec(db)
            .await?
            .map(Into::into)
    };
    Ok((
        queue,
        crate::workspace::decisions::threads::status(working, setup_failed, last),
    ))
}

pub(crate) async fn read_run(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: Option<RunId>,
) -> Result<Option<Run>, Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    let fields = StoredRun::fields();
    let mut query = StoredRun::filter(fields.thread().eq(key.clone()));
    if let Some(run) = run {
        query = query.filter(fields.id().eq(run.as_uuid().as_bytes().to_vec()));
    } else {
        if StoredThread::filter_by_id(key).count().exec(db).await? == 0 {
            return Err(Error::NoThread(thread));
        }
        query = query.order_by(fields.id().desc());
    }
    let record = query
        .select((
            fields.id(),
            fields.kind(),
            fields.status(),
            fields.answer(),
            fields.error(),
            fields.usage(),
        ))
        .first()
        .exec(db)
        .await?;
    record.map(|record| project_run(thread, record)).transpose()
}

type RunProjection = (
    Vec<u8>,
    StoredRunKind,
    StoredRunStatus,
    Option<String>,
    Option<String>,
    Option<Json<TurnUsage>>,
);

fn project_run(
    thread: ThreadId,
    (id, kind, status, answer, error, usage): RunProjection,
) -> Result<Run, Error> {
    Ok(Run {
        id: RunId::from_uuid(uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?),
        thread,
        kind: match kind {
            StoredRunKind::Prompt => RunKind::Prompt,
            StoredRunKind::Unprompted => RunKind::Unprompted,
        },
        state: run_state(status.into(), answer, error),
        usage: usage.map(|value| value.0),
    })
}

#[derive(Clone, Copy)]
pub(super) struct NewRun<'a> {
    pub(super) prompt: &'a Prompt,
    pub(super) request_id: Option<&'a str>,
    /// An entry already appended that stands in for the prompt, such as a
    /// task's result or a resume marker.
    pub(super) existing_entry: Option<EntryId>,
    /// The input is the agent's, not the user's, so it does not count as the
    /// user's activity.
    pub(super) by_agent: bool,
    pub(super) place: Place,
}

impl<'a> NewRun<'a> {
    pub(super) const fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            request_id: None,
            existing_entry: None,
            by_agent: false,
            place: Place::End,
        }
    }
}

pub(super) async fn enqueue_record(
    db: &mut dyn Executor,
    thread: ThreadId,
    new: NewRun<'_>,
) -> Result<RunId, Error> {
    let fields = StoredRun::fields();
    let order = match new.place {
        Place::Front => fields.position().asc(),
        Place::End => fields.position().desc(),
    };
    let boundary = StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.status().eq(StoredRunStatus::Queued)),
    )
    .order_by(order)
    .select(fields.position())
    .first()
    .exec(db)
    .await?;
    let position = new
        .place
        .position(boundary.map(|pos| (pos, pos)))
        .ok_or_else(|| Error::corrupt("run queue position overflow"))?;
    let id = RunId::new();
    StoredRun::create()
        .id(id.as_uuid().as_bytes().to_vec())
        .thread(thread.as_uuid().as_bytes().to_vec())
        .kind(StoredRunKind::Prompt)
        .status(StoredRunStatus::Queued)
        .position(position)
        .prompt(Json(new.prompt.clone()))
        .request_id(new.request_id.map(str::to_owned))
        .prompt_entry(
            new.existing_entry
                .map(|entry| entry.as_uuid().as_bytes().to_vec()),
        )
        .exec(db)
        .await?;
    let mut record = StoredThread::require(db, thread).await?;
    let title = titles::enqueue(record.title.clone(), &new.prompt.display_text());
    record.update().title(title).exec(db).await?;
    if new.by_agent {
        record.touch(db, lifecycle::on_agent_activity).await?;
    } else {
        record.touch(db, lifecycle::on_input).await?;
        let at = record.updated_at;
        record.update().last_input_at(Some(at)).exec(db).await?;
    }
    Ok(id)
}

pub(super) fn enqueue(db: &Conn, thread: ThreadId, new: NewRun<'_>) -> Result<RunId, Error> {
    let position = queue_position(db, thread, new.place)?;
    let run = row(
        db,
        "INSERT INTO runs (id, thread, status, position, prompt, request_id, prompt_entry)
        VALUES (?6, ?1, 'queued', ?2, ?3, ?4, ?5) RETURNING id",
        [
            thread.into(),
            position.into(),
            store::json(new.prompt)?.into(),
            new.request_id.into(),
            new.existing_entry.into(),
            RunId::new().into(),
        ],
    )?
    .expect("run INSERT RETURNING yielded one row")
    .id(0)?;
    let mut thread_row = row(
        db,
        "SELECT title FROM threads WHERE id = ?1",
        [thread.into()],
    )?
    .ok_or_else(|| Error::NoThread(thread))?;
    let title = titles::enqueue(thread_row.str(0)?, &new.prompt.display_text());
    exec(
        db,
        "UPDATE threads SET title = ?2 WHERE id = ?1",
        [thread.into(), title.into()],
    )?;
    if new.by_agent {
        store::touch(db, thread, lifecycle::on_agent_activity)?;
    } else {
        store::touch(db, thread, lifecycle::on_input)?;
        exec(
            db,
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            [thread.into()],
        )?;
    }
    Ok(run)
}

pub(super) fn by_request(
    db: &Conn,
    thread: ThreadId,
    request_id: &str,
) -> Result<Option<RunId>, Error> {
    row(
        db,
        "SELECT id FROM runs WHERE thread = ?1 AND request_id = ?2",
        [thread.into(), request_id.into()],
    )?
    .map(|row| row.id(0))
    .transpose()
}

pub(crate) fn run_from(db: &Conn, thread: ThreadId, run: RunId) -> Result<Option<Run>, Error> {
    row(
        db,
        "SELECT id, status, answer, error, kind, usage FROM runs WHERE thread = ?1 AND id = ?2",
        [thread.into(), run.into()],
    )?
    .map(|row| decode_run(thread, row))
    .transpose()
}

pub(crate) async fn by_ids(
    db: &mut dyn Executor,
    thread: ThreadId,
    runs: &HashSet<RunId>,
) -> Result<Vec<Run>, Error> {
    let fields = StoredRun::fields();
    let keys: Vec<_> = runs
        .iter()
        .map(|id| id.as_uuid().as_bytes().to_vec())
        .collect();
    let mut result = Vec::with_capacity(keys.len());
    for batch in keys.chunks(512) {
        let records = StoredRun::filter(
            fields
                .thread()
                .eq(thread.as_uuid().as_bytes().to_vec())
                .and(fields.id().in_list(batch.to_vec())),
        )
        .select((
            fields.id(),
            fields.kind(),
            fields.status(),
            fields.answer(),
            fields.error(),
            fields.usage(),
        ))
        .exec(db)
        .await?;
        for record in records {
            result.push(project_run(thread, record)?);
        }
    }
    Ok(result)
}

pub(crate) async fn active_run_from(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<Option<RunId>, Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    if StoredThread::filter_by_id(&key).count().exec(db).await? == 0 {
        return Err(Error::NoThread(thread));
    }
    let fields = StoredRun::fields();
    StoredRun::filter(
        fields
            .thread()
            .eq(key)
            .and(fields.status().eq(StoredRunStatus::Running)),
    )
    .select(fields.id())
    .first()
    .exec(db)
    .await?
    .map(|id| {
        uuid::Uuid::from_slice(&id)
            .map(RunId::from_uuid)
            .map_err(Error::corrupt)
    })
    .transpose()
}

pub(super) fn active(db: &Conn, thread: ThreadId) -> Result<Option<RunId>, Error> {
    row(
        db,
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'running'",
        [thread.into()],
    )?
    .map(|row| row.id(0))
    .transpose()
}

fn decode_run(thread: ThreadId, mut row: Row) -> Result<Run, Error> {
    let id = row.id(0)?;
    let status = decode_status(&row.str(1)?)?;
    let state = run_state(status, row.opt_str(2)?, row.opt_str(3)?);
    Ok(Run {
        id,
        thread,
        kind: if row.str(4)? == "unprompted" {
            RunKind::Unprompted
        } else {
            RunKind::Prompt
        },
        state,
        usage: row
            .opt_str(5)?
            .as_deref()
            .map(store::from_json)
            .transpose()?,
    })
}

fn run_state(status: RunStatus, answer: Option<String>, error: Option<String>) -> RunState {
    match status {
        RunStatus::Queued => RunState::Queued,
        RunStatus::Running => RunState::Running,
        RunStatus::Completed => RunState::Completed { answer },
        RunStatus::Failed => RunState::Failed { error },
        RunStatus::Cancelled => RunState::Cancelled,
        RunStatus::Interrupted => RunState::Interrupted { error },
    }
}

pub(super) fn status(db: &Conn, thread: ThreadId, run: RunId) -> Result<Option<RunStatus>, Error> {
    row(
        db,
        "SELECT status FROM runs WHERE thread = ?1 AND id = ?2",
        [thread.into(), run.into()],
    )?
    .map(|mut row| decode_status(&row.str(0)?))
    .transpose()
}

/// The name stored in `runs.status`.
const fn status_name(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Interrupted => "interrupted",
    }
}

pub(super) fn decode_status(value: &str) -> Result<RunStatus, Error> {
    Ok(match value {
        "queued" => RunStatus::Queued,
        "running" => RunStatus::Running,
        "completed" => RunStatus::Completed,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        "interrupted" => RunStatus::Interrupted,
        _ => {
            return Err(Error::corrupt(format_args!(
                "unknown persisted run status {value}"
            )));
        }
    })
}

pub(super) struct Claimed {
    pub(super) id: RunId,
    pub(super) entry: EntryId,
    pub(super) prompt: Prompt,
}

/// What a worker found to do.
#[derive(Default)]
pub(super) struct Found {
    pub(super) claimed: Option<Claimed>,
    /// A run nobody was on was settled.
    pub(super) recovered: bool,
}

/// Commit the claim and corresponding prompt together before starting any
/// external operation.
pub(super) fn claim(db: &Conn, thread: ThreadId) -> Result<Found, Error> {
    let active = active(db, thread)?;
    let next = row(
        db,
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'queued' ORDER BY position, id LIMIT 1",
        [thread.into()],
    )?
    .map(|row| row.id(0))
    .transpose()?;
    let (id, recovered) = match decisions::claim(active, next) {
        Claim::Nothing => (None, false),
        Claim::Start(id) => (Some(id), false),
        Claim::Orphan(run) => {
            settle(db, thread, run, Settlement::orphaned(), false)?;
            (next, true)
        }
    };
    let claimed = match id {
        Some(id) => Some(start(db, thread, id)?),
        None => None,
    };
    Ok(Found { claimed, recovered })
}

fn start(db: &Conn, thread: ThreadId, id: RunId) -> Result<Claimed, Error> {
    let mut row = row(
        db,
        "UPDATE runs SET status = 'running' WHERE id = ?1
        RETURNING prompt, prompt_entry",
        [id.into()],
    )?
    .expect("claimed run exists under the write transaction");
    let prompt: Prompt = store::from_json(&row.str(0)?)?;
    let entry = if let Some(entry) = row.opt_id(1)? {
        entry
    } else {
        let entry = store::append(
            db,
            thread,
            &NewEntry::Prompt {
                prompt: prompt.clone(),
            },
        )?;
        exec(
            db,
            "UPDATE runs SET prompt_entry = ?2 WHERE id = ?1",
            [id.into(), entry.into()],
        )?;
        entry
    };
    Ok(Claimed { id, entry, prompt })
}

/// Starts an unprompted run: the agent sent transcript content with no turn
/// open. It is created `running`, with a `continued` entry in place of a
/// prompt, and returns the run and that entry. Its caller holds the worker's
/// slot, so the `runs_active` index cannot conflict.
pub(super) fn begin_unprompted(db: &Conn, thread: ThreadId) -> Result<(RunId, EntryId), Error> {
    let entry = store::append(db, thread, &NewEntry::Continued)?;
    let run = row(
        db,
        "INSERT INTO runs (id, thread, kind, status, position, prompt_entry, prompt)
        VALUES (?4, ?1, 'unprompted', 'running', 0, ?2, ?3) RETURNING id",
        [
            thread.into(),
            entry.into(),
            store::json(&Prompt::default())?.into(),
            RunId::new().into(),
        ],
    )?
    .expect("run INSERT RETURNING yielded one row")
    .id(0)?;
    store::touch(db, thread, lifecycle::on_agent_activity)?;
    Ok((run, entry))
}

/// Whether inputs are waiting on the thread.
pub(super) fn queued(db: &Conn, thread: ThreadId) -> Result<bool, Error> {
    Ok(row(
        db,
        "SELECT 1 FROM runs WHERE thread = ?1 AND status = 'queued' LIMIT 1",
        [thread.into()],
    )?
    .is_some())
}

pub(super) fn settle(
    db: &Conn,
    thread: ThreadId,
    run: RunId,
    settlement: Settlement,
    watched: bool,
) -> Result<(), Error> {
    let ended = settlement.status.into();
    let status = status_name(ended);
    let data = NewEntry::Run(settlement.end);
    let entry = store::append(db, thread, &data)?;
    let NewEntry::Run(end) = data else {
        unreachable!()
    };
    exec(
        db,
        "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5, usage = ?6 WHERE id = ?1",
        [
            run.into(),
            status.into(),
            end.answer.into(),
            end.error.into(),
            entry.into(),
            end.usage.as_ref().map(store::json).transpose()?.into(),
        ],
    )?;
    store::withdraw_requests(
        db,
        Some(run),
        crate::workspace::decisions::requests::on_settle(ended),
    )?;
    store::touch(db, thread, |current| {
        lifecycle::on_run_end(current, ended, watched)
    })?;
    exec(
        db,
        "UPDATE threads SET setup_failed = 0 WHERE id = ?1",
        [thread.into()],
    )?;
    super::follow_ups::record(db, thread, run)
}

pub(super) fn recover(db: &Conn) -> Result<(), Error> {
    store::withdraw_requests(db, None, viz_protocol::Withdrawal::Restarted)?;
    for row in rows(
        db,
        "SELECT id, thread FROM runs WHERE status = 'running'",
        [],
    )? {
        settle(db, row.id(1)?, row.id(0)?, Settlement::interrupted(), false)?;
    }
    Ok(())
}

fn queue_position(db: &Conn, thread: ThreadId, place: Place) -> Result<i64, Error> {
    let bounds = row(
        db,
        "SELECT min(position), max(position) FROM runs
        WHERE thread = ?1 AND status = 'queued'",
        [thread.into()],
    )?
    .expect("aggregate query returns a row");
    let bounds = bounds.opt_i64(0)?.zip(bounds.opt_i64(1)?);
    place
        .position(bounds)
        .ok_or_else(|| Error::corrupt("run queue position overflow"))
}

/// The queued runs in dispatch order.
fn queue(db: &Conn, thread: ThreadId) -> Result<Vec<RunId>, Error> {
    rows(
        db,
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'queued' ORDER BY position, id",
        [thread.into()],
    )?
    .map(|row| row.id(0))
    .collect()
}

fn save_order(db: &Conn, queue: &[RunId]) -> Result<(), Error> {
    exec(
        db,
        "UPDATE runs AS r SET position = j.key FROM json_each(?1) AS j
         WHERE r.id = unhex(j.value) AND r.position <> j.key",
        [id_array(queue)],
    )?;
    Ok(())
}

fn cancel_queued(db: &Conn, runs: &[RunId], reason: &str) -> Result<(), Error> {
    exec(
        db,
        "UPDATE runs SET status = 'cancelled', error = ?2
         WHERE id IN (SELECT unhex(value) FROM json_each(?1))",
        [id_array(runs), reason.into()],
    )?;
    Ok(())
}

/// Move a queued run to the front, keeping its identity and payload.
pub(super) fn promote(db: &Conn, thread: ThreadId, run: RunId) -> Result<(), Error> {
    let order = decisions::promote(&queue(db, thread)?, run)?;
    save_order(db, &order)
}

pub(super) fn remove(db: &Conn, thread: ThreadId, run: RunId) -> Result<(), Error> {
    let run = decisions::remove(&queue(db, thread)?, run)?;
    cancel_queued(db, &[run], "removed from queue")
}

/// Cancel the queued runs a stop covers, and return the running one for the
/// worker to stop.
pub(super) fn cancel(
    db: &Conn,
    thread: ThreadId,
    wanted: Option<RunId>,
) -> Result<Option<RunId>, Error> {
    let cancellation = decisions::cancel(queue(db, thread)?, active(db, thread)?, wanted);
    cancel_queued(db, &cancellation.queued, "cancelled before dispatch")?;
    Ok(cancellation.active)
}

pub(super) async fn require_idle(db: &mut dyn Executor, thread: ThreadId) -> Result<(), Error> {
    let fields = StoredRun::fields();
    let status = StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(
                fields
                    .status()
                    .in_list([StoredRunStatus::Queued, StoredRunStatus::Running]),
            ),
    )
    .select(fields.status())
    .first()
    .exec(db)
    .await?;
    if status.is_some() {
        return Err(decisions::Busy.into());
    }
    Ok(())
}

pub(super) fn idle(db: &Conn, thread: ThreadId) -> Result<(), Error> {
    let queued = queued(db, thread)?;
    Ok(decisions::idle(queued, active(db, thread)?)?)
}

pub(super) fn update_queue(
    db: &Conn,
    thread: ThreadId,
    run: RunId,
    prompt: Option<&Prompt>,
    before: Patch<RunId>,
) -> Result<(), Error> {
    let placement = match before {
        Patch::Set(target) => Move::Before(target),
        Patch::Clear => Move::End,
        Patch::Keep => Move::Keep,
    };
    if let Some(order) = decisions::reorder(queue(db, thread)?, run, placement)? {
        save_order(db, &order)?;
    }
    if let Some(prompt) = prompt {
        exec(
            db,
            "UPDATE runs SET prompt = ?2 WHERE id = ?1",
            [run.into(), store::json(prompt)?.into()],
        )?;
    }
    Ok(())
}
