//! Durable run persistence and the continuation outbox.

use std::collections::HashSet;

use toasty::{
    Embed, Executor, Json, Model,
    stmt::{Expr, IntoExpr as _},
};
use viz_protocol::{Patch, Prompt, QueuedInput, RunState, ThreadStatus, TurnUsage};

use super::{
    attachments,
    blobs::BlobStore,
    sql,
    store::{self, PreparedEntry, StoredThread},
};
use crate::{
    error::Error,
    tasks::store::StoredWake,
    wire::{EntryId, NewEntry, Run, RunId, RunKind, RunStatus, ThreadId},
    workspace::decisions::{
        lifecycle,
        runs::{self as decisions, Claim, Move, Place, Settlement},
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

impl From<RunStatus> for StoredRunStatus {
    fn from(status: RunStatus) -> Self {
        match status {
            RunStatus::Queued => Self::Queued,
            RunStatus::Running => Self::Running,
            RunStatus::Completed => Self::Completed,
            RunStatus::Failed => Self::Failed,
            RunStatus::Cancelled => Self::Cancelled,
            RunStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Model)]
#[table = "runs"]
pub(super) struct StoredRun {
    #[key]
    id: Vec<u8>,
    thread: Vec<u8>,
    pub(super) kind: StoredRunKind,
    pub(super) status: StoredRunStatus,
    position: i64,
    request_id: Option<String>,
    resume: bool,
    #[column(type = text)]
    pub(super) prompt: Json<Prompt>,
    pub(super) prompt_entry: Option<Vec<u8>>,
    pub(super) end_entry: Option<Vec<u8>>,
    pub(super) answer: Option<String>,
    pub(super) error: Option<String>,
    #[column(type = text)]
    pub(super) usage: Option<Json<TurnUsage>>,
    /// The active run that this run steered, preserving task family lineage
    /// across steering handoffs.
    pub(super) steered_from: Option<Vec<u8>>,
}

pub(super) async fn read_queue(
    db: &mut dyn Executor,
    thread: ThreadId,
    setup_failed: bool,
) -> Result<(Vec<QueuedInput>, ThreadStatus), Error> {
    let fields = StoredRun::fields();
    let runs = StoredRun::filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()));
    let wake = StoredWake::fields();
    let key = thread.as_uuid().as_bytes().to_vec();
    let run: Expr<Option<Vec<u8>>> = wake.run().into_expr();
    let wakes = StoredWake::filter(wake.thread().eq(key).and(wake.run().is_some()))
        .select(run.cast::<Vec<u8>>());
    let queue = runs
        .clone()
        .filter(fields.status().eq(StoredRunStatus::Queued))
        .filter(fields.id().in_query(wakes).not())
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
            .filter(
                fields
                    .status()
                    .in_list([StoredRunStatus::Queued, StoredRunStatus::Running]),
            )
            .select(fields.id())
            .first()
            .exec(db)
            .await?
            .is_some();
    let last = if working || setup_failed {
        None
    } else {
        runs.filter(fields.end_entry().is_some())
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
    /// task's result.
    pub(super) existing_entry: Option<EntryId>,
    pub(super) resume: bool,
    /// The input is the agent's, not the user's, so it does not count as the
    /// user's activity.
    pub(super) by_agent: bool,
    pub(super) place: Place,
    /// Active run being steered by this new prompt.
    pub(super) steered_from: Option<RunId>,
}

impl<'a> NewRun<'a> {
    pub(super) const fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            request_id: None,
            existing_entry: None,
            resume: false,
            by_agent: false,
            place: Place::End,
            steered_from: None,
        }
    }
}

pub(super) async fn enqueue(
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
        .resume(new.resume)
        .prompt_entry(
            new.existing_entry
                .map(|entry| entry.as_uuid().as_bytes().to_vec()),
        )
        .steered_from(
            new.steered_from
                .map(|run| run.as_uuid().as_bytes().to_vec()),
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

pub(super) async fn by_request(
    db: &mut dyn Executor,
    thread: ThreadId,
    request_id: &str,
) -> Result<Option<RunId>, Error> {
    let fields = StoredRun::fields();
    StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.request_id().eq(Some(request_id.to_owned()))),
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

pub(super) async fn status(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
) -> Result<Option<RunStatus>, Error> {
    let fields = StoredRun::fields();
    Ok(StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
        .filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()))
        .select(fields.status())
        .first()
        .exec(db)
        .await?
        .map(Into::into))
}

pub(super) struct ReplayPrompt {
    pub(super) prompt: String,
    pub(super) answer: String,
}

/// Legacy runs can have a null prompt entry. Those still carry prompts.
pub(super) async fn replay_prompts(
    db: &mut dyn Executor,
    thread: ThreadId,
    finished: bool,
) -> Result<Vec<ReplayPrompt>, Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    let entry = store::StoredEntry::fields();
    let entry_id: Expr<Vec<u8>> = entry.id().into_expr();
    let resumed = store::StoredEntry::filter(
        entry
            .thread()
            .eq(key.clone())
            .and(entry.kind().eq(store::StoredEntryKind::Resumed)),
    )
    .select(entry_id.cast::<Option<Vec<u8>>>());
    let fields = StoredRun::fields();
    let query = StoredRun::filter(fields.thread().eq(key))
        .filter(
            fields
                .kind()
                .eq(StoredRunKind::Prompt)
                .and(fields.resume().eq(false)),
        )
        .filter(
            fields
                .prompt_entry()
                .is_none()
                .or(fields.prompt_entry().in_query(resumed).not()),
        )
        .order_by(fields.id().desc());
    let query = if finished {
        query.filter(fields.status().in_list(Expr::list([
            StoredRunStatus::Completed,
            StoredRunStatus::Failed,
            StoredRunStatus::Cancelled,
            StoredRunStatus::Interrupted,
        ])))
    } else {
        query.limit(1)
    };
    Ok(query
        .select((fields.prompt(), fields.answer()))
        .exec(db)
        .await?
        .into_iter()
        .map(|(prompt, answer)| ReplayPrompt {
            prompt: prompt.0.display_text(),
            answer: answer.unwrap_or_default(),
        })
        .collect())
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
pub(super) async fn claim(
    db: &mut toasty::Db,
    blobs: &BlobStore,
    environment: &str,
    thread: ThreadId,
) -> Result<Found, Error> {
    let active = active_run_from(db, thread).await?;
    let fields = StoredRun::fields();
    let next = StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.status().eq(StoredRunStatus::Queued)),
    )
    .order_by((fields.position().asc(), fields.id().asc()))
    .select(fields.id())
    .first()
    .exec(db)
    .await?
    .map(|id| run_id(&id))
    .transpose()?;
    let orphan = match decisions::claim(active, next) {
        Claim::Nothing => return Ok(Found::default()),
        Claim::Start(_) => None,
        Claim::Orphan(run) => Some(run),
    };
    let mut queued = if let Some(id) = next {
        let record = StoredRun::filter_by_id(id.as_uuid().as_bytes().to_vec())
            .first()
            .exec(db)
            .await?
            .ok_or(Error::NoRun { thread, run: id })?;
        let prepared = if record.prompt_entry.is_none() {
            let data = queued_entry(&record);
            Some(PreparedEntry::stage(blobs, &data).await?)
        } else {
            None
        };
        Some((id, record, prepared))
    } else {
        None
    };
    let result = sql::orm_transaction(db, async |tx| {
        if let Some(run) = orphan {
            let settlement = Settlement::orphaned();
            let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
            settle(tx, environment, thread, run, settlement, &prepared, false).await?;
        }
        let claimed = if let Some((id, record, prepared)) = queued.as_mut() {
            Some(start(tx, thread, *id, record, prepared.as_ref()).await?)
        } else {
            None
        };
        Ok(Found {
            claimed,
            recovered: orphan.is_some(),
        })
    })
    .await;
    let payload = queued
        .as_ref()
        .and_then(|(_, _, entry)| entry.as_ref())
        .and_then(PreparedEntry::blob_id);
    attachments::release_failed_adoption(db, payload.as_slice(), result).await
}

fn run_id(id: &[u8]) -> Result<RunId, Error> {
    uuid::Uuid::from_slice(id)
        .map(RunId::from_uuid)
        .map_err(Error::corrupt)
}

fn entry_id(id: &[u8]) -> Result<EntryId, Error> {
    uuid::Uuid::from_slice(id)
        .map(EntryId::from_uuid)
        .map_err(Error::corrupt)
}

fn queued_entry(run: &StoredRun) -> NewEntry {
    if run.resume {
        NewEntry::Resumed
    } else {
        NewEntry::Prompt {
            prompt: run.prompt.0.clone(),
        }
    }
}

async fn start(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: RunId,
    run: &mut StoredRun,
    prepared: Option<&PreparedEntry>,
) -> Result<Claimed, Error> {
    let prompt = run.prompt.0.clone();
    let entry = if let Some(entry) = run.prompt_entry.as_deref() {
        entry_id(entry)?
    } else {
        store::append_entry(
            db,
            thread,
            &queued_entry(run),
            prepared.expect("queued prompt without an entry was staged"),
        )
        .await?
    };
    run.update()
        .status(StoredRunStatus::Running)
        .prompt_entry(Some(entry.as_uuid().as_bytes().to_vec()))
        .exec(db)
        .await?;
    Ok(Claimed { id, entry, prompt })
}

/// Opens a continuation run and its synthetic entry atomically.
pub(super) async fn begin_unprompted(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<(RunId, EntryId), Error> {
    let data = NewEntry::Continued;
    let entry = store::append_entry(db, thread, &data, &PreparedEntry::inline(&data)?).await?;
    let run = RunId::new();
    StoredRun::create()
        .id(run.as_uuid().as_bytes().to_vec())
        .thread(thread.as_uuid().as_bytes().to_vec())
        .kind(StoredRunKind::Unprompted)
        .status(StoredRunStatus::Running)
        .position(0)
        .resume(false)
        .prompt(Json(Prompt::default()))
        .prompt_entry(Some(entry.as_uuid().as_bytes().to_vec()))
        .exec(db)
        .await?;
    StoredThread::require(db, thread)
        .await?
        .touch(db, lifecycle::on_agent_activity)
        .await?;
    Ok((run, entry))
}

pub(super) async fn has_queue(db: &mut dyn Executor, thread: ThreadId) -> Result<bool, Error> {
    let fields = StoredRun::fields();
    Ok(StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.status().eq(StoredRunStatus::Queued)),
    )
    .select(fields.id())
    .first()
    .exec(db)
    .await?
    .is_some())
}

pub(super) async fn settle(
    db: &mut dyn Executor,
    environment: &str,
    thread: ThreadId,
    run: RunId,
    settlement: Settlement,
    prepared: &PreparedEntry,
    watched: bool,
) -> Result<(), Error> {
    let ended: RunStatus = settlement.status.into();
    let data = NewEntry::Run(settlement.end);
    let entry = store::append_entry(db, thread, &data, prepared).await?;
    let NewEntry::Run(end) = data else {
        unreachable!()
    };
    StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
        .update()
        .status(StoredRunStatus::from(ended))
        .answer(end.answer)
        .error(end.error)
        .end_entry(Some(entry.as_uuid().as_bytes().to_vec()))
        .usage(end.usage.map(Json))
        .exec(db)
        .await?;
    store::withdraw_pending(
        db,
        Some(run),
        crate::workspace::decisions::requests::on_settle(ended),
    )
    .await?;
    let mut record = StoredThread::require(db, thread).await?;
    record
        .touch(db, |current| lifecycle::on_run_end(current, ended, watched))
        .await?;
    record.update().setup_failed(false).exec(db).await?;
    super::follow_ups::record(db, environment, thread, run).await
}

pub(super) async fn mark_failed(
    db: &mut dyn Executor,
    run: RunId,
    message: String,
) -> Result<(), Error> {
    let fields = StoredRun::fields();
    StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
        .filter(fields.status().eq(StoredRunStatus::Running))
        .update()
        .status(StoredRunStatus::Failed)
        .error(Some(message))
        .exec(db)
        .await?;
    store::withdraw_pending(db, Some(run), viz_protocol::Withdrawal::TurnEnded).await?;
    Ok(())
}

pub(super) async fn recover(db: &mut dyn Executor, environment: &str) -> Result<(), Error> {
    store::withdraw_pending(db, None, viz_protocol::Withdrawal::Restarted).await?;
    let fields = StoredRun::fields();
    let running = StoredRun::filter(fields.status().eq(StoredRunStatus::Running))
        .select((fields.id(), fields.thread()))
        .exec(db)
        .await?;
    for (id, thread) in running {
        let thread = ThreadId::from_uuid(uuid::Uuid::from_slice(&thread).map_err(Error::corrupt)?);
        let settlement = Settlement::interrupted();
        let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
        settle(
            db,
            environment,
            thread,
            run_id(&id)?,
            settlement,
            &prepared,
            false,
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn queued_threads(db: &mut dyn Executor) -> Result<HashSet<ThreadId>, Error> {
    let fields = StoredRun::fields();
    let seen: HashSet<Vec<u8>> = StoredRun::filter(fields.status().eq(StoredRunStatus::Queued))
        .select(fields.thread())
        .exec(db)
        .await?
        .into_iter()
        .collect();
    seen.into_iter()
        .map(|id| {
            uuid::Uuid::from_slice(&id)
                .map(ThreadId::from_uuid)
                .map_err(Error::corrupt)
        })
        .collect()
}

async fn queue(db: &mut dyn Executor, thread: ThreadId) -> Result<Vec<RunId>, Error> {
    let fields = StoredRun::fields();
    StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.status().eq(StoredRunStatus::Queued)),
    )
    .order_by((fields.position().asc(), fields.id().asc()))
    .select(fields.id())
    .exec(db)
    .await?
    .into_iter()
    .map(|key| {
        uuid::Uuid::from_slice(&key)
            .map(RunId::from_uuid)
            .map_err(Error::corrupt)
    })
    .collect()
}

/// Updates a variable-length queue permutation in one SQLite statement.
async fn save_order(db: &mut dyn Executor, queue: &[RunId]) -> Result<(), Error> {
    let keys: Vec<_> = queue
        .iter()
        .map(|id| id.as_uuid().simple().to_string())
        .collect();
    toasty::sql::statement(
        "UPDATE runs AS r SET position = j.key FROM json_each(?1) AS j
         WHERE r.id = unhex(j.value) AND r.position <> j.key",
    )
    .bind(store::json(&keys)?)
    .exec(db)
    .await?;
    Ok(())
}

async fn cancel_queued(db: &mut dyn Executor, runs: &[RunId], reason: &str) -> Result<(), Error> {
    let fields = StoredRun::fields();
    for batch in runs.chunks(512) {
        let keys: Vec<_> = batch
            .iter()
            .map(|id| id.as_uuid().as_bytes().to_vec())
            .collect();
        StoredRun::filter(fields.id().in_list(keys))
            .update()
            .status(StoredRunStatus::Cancelled)
            .error(Some(reason.to_owned()))
            .exec(db)
            .await?;
    }
    Ok(())
}

async fn require_user_input(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
) -> Result<(), Error> {
    let wake = StoredWake::fields();
    if StoredWake::filter(
        wake.thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(wake.run().eq(Some(run.as_uuid().as_bytes().to_vec()))),
    )
    .count()
    .exec(db)
    .await?
        != 0
    {
        return Err(Error::invalid(
            "task wake cannot be edited, removed, or steered",
        ));
    }
    Ok(())
}

pub(super) async fn promote(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
    steered_from: Option<RunId>,
) -> Result<(), Error> {
    require_user_input(db, thread, run).await?;
    let order = decisions::promote(&queue(db, thread).await?, run)?;
    save_order(db, &order).await?;
    if let Some(active) = steered_from {
        StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
            .update()
            .steered_from(Some(active.as_uuid().as_bytes().to_vec()))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// Returns `(steered_from, replacement)` edges for all steered runs on
/// `thread`.
pub(crate) async fn steer_edges(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<Vec<(RunId, RunId)>, Error> {
    let fields = StoredRun::fields();
    StoredRun::filter(
        fields
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec())
            .and(fields.steered_from().is_some()),
    )
    .select((fields.steered_from(), fields.id()))
    .exec(db)
    .await?
    .into_iter()
    .map(|(from, to)| {
        let from = from
            .as_deref()
            .ok_or_else(|| Error::corrupt("steered run missing steered_from"))?;
        Ok((run_id(from)?, run_id(&to)?))
    })
    .collect()
}

pub(super) async fn remove(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
) -> Result<(), Error> {
    require_user_input(db, thread, run).await?;
    let run = decisions::remove(&queue(db, thread).await?, run)?;
    cancel_queued(db, &[run], "removed from queue").await
}

/// Cancels the queued runs the stop covers and returns the cancellation
/// summary.
pub(super) async fn cancel(
    db: &mut dyn Executor,
    thread: ThreadId,
    wanted: Option<RunId>,
) -> Result<decisions::Cancellation, Error> {
    let cancellation = decisions::cancel(
        queue(db, thread).await?,
        active_run_from(db, thread).await?,
        wanted,
    );
    cancel_queued(db, &cancellation.queued, "cancelled before dispatch").await?;
    Ok(cancellation)
}

/// Cancels queued targets and reports the status transition and active target.
pub(super) async fn cancel_subset(
    db: &mut dyn Executor,
    thread: ThreadId,
    targets: &[RunId],
) -> Result<(Option<RunId>, bool), Error> {
    if targets.is_empty() {
        return Ok((None, false));
    }
    let wanted: HashSet<RunId> = targets.iter().copied().collect();
    let queued: Vec<RunId> = queue(db, thread)
        .await?
        .into_iter()
        .filter(|run| wanted.contains(run))
        .collect();
    cancel_queued(db, &queued, "cancelled before dispatch").await?;
    let active = active_run_from(db, thread)
        .await?
        .filter(|run| wanted.contains(run));
    Ok((active, !queued.is_empty()))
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

pub(super) async fn has_history(db: &mut dyn Executor, thread: ThreadId) -> Result<bool, Error> {
    let fields = StoredRun::fields();
    Ok(
        StoredRun::filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()))
            .select(fields.id())
            .first()
            .exec(db)
            .await?
            .is_some(),
    )
}

pub(super) async fn update_queue(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
    prompt: Option<&Prompt>,
    before: Patch<RunId>,
) -> Result<(), Error> {
    require_user_input(db, thread, run).await?;
    let placement = match before {
        Patch::Set(target) => Move::Before(target),
        Patch::Clear => Move::End,
        Patch::Keep => Move::Keep,
    };
    if let Some(order) = decisions::reorder(queue(db, thread).await?, run, placement)? {
        save_order(db, &order).await?;
    }
    if let Some(prompt) = prompt {
        StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
            .update()
            .prompt(Json(prompt.clone()))
            .resume(false)
            .exec(db)
            .await?;
    }
    Ok(())
}
