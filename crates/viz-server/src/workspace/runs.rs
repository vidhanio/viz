//! Durable runs: a thread's queue, its single running slot, and how runs end.
//!
//! A run's kind says who queued it. User inputs run before the server's own
//! runs (task results and resumes), each group in the order queued.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{
    Prompt, QueuePage, QueuedInput, QueuedInputSummary, RunEnd, RunFailure, RunFailureCertainty,
    RunFailureReason, RunId, RunState, StopScope, ThreadId, ThreadStatus, limits,
};

use super::{
    Workspace,
    attachments::ExtractedMedia,
    sessions::persist_snapshot,
    store::{self, PreparedEntry, Publication, StoredThread},
};
use crate::{
    acp::SessionSnapshot,
    error::Error,
    wire::{EntryId, NewEntry, Run, RunKind, RunStatus},
    workspace::decisions::{
        lifecycle,
        runs::{self as decisions, Claim, Settlement},
        titles,
    },
};

/// Who queued a run, as stored in `runs.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// A user's input.
    Prompt,
    /// The server asking the agent to continue after a stop.
    Resume,
    /// A delegated task's result, from when results were pushed to the
    /// parent; only read from older databases.
    Wake,
    /// The agent continuing on its own after its turn ended.
    Unprompted,
}

impl Workspace {
    /// One page of queued inputs, oldest first. `next` is the cursor for the
    /// following page; the state notification only carries the first page.
    pub(crate) async fn queue(
        &self,
        thread: ThreadId,
        after: Option<RunId>,
        limit: usize,
    ) -> Result<QueuePage, Error> {
        let inputs = self
            .db
            .read(move |db| queued_inputs(db, thread, after, limit))
            .await?;
        let inputs: Vec<QueuedInputSummary> = inputs.into_iter().map(Into::into).collect();
        let (inputs, next) = super::state_wire::queue_page(inputs, limit, limits::PAGE_WIRE_BYTES);
        Ok(QueuePage { inputs, next })
    }
}

impl Origin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Resume => "resume",
            Self::Wake => "wake",
            Self::Unprompted => "unprompted",
        }
    }

    fn parse(value: &str) -> Result<Self, Error> {
        Ok(match value {
            "prompt" => Self::Prompt,
            "resume" => Self::Resume,
            "wake" => Self::Wake,
            "unprompted" => Self::Unprompted,
            _ => return Err(Error::corrupt(format_args!("unknown run kind {value}"))),
        })
    }

    const fn wire(self) -> RunKind {
        match self {
            Self::Prompt | Self::Resume | Self::Wake => RunKind::Prompt,
            Self::Unprompted => RunKind::Unprompted,
        }
    }
}

pub(super) const fn encode_status(status: RunStatus) -> &'static str {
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

/// The queue's order: user inputs first, then the server's, each by age.
const QUEUE_ORDER: &str = "r.kind <> 'prompt', r.id";

/// Whether run `r` of thread `t` is work the thread has under way: running,
/// or queued and not a user input held by an interrupt.
pub(super) const PENDING_RUN: &str = "(r.status = 'running' OR (r.status = 'queued'
    AND NOT (r.kind = 'prompt' AND t.queue_held)))";

/// Whether the thread's queued user inputs are held by an interrupt.
pub(super) fn is_held(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached("SELECT queue_held FROM threads WHERE id = ?1")?
        .query_row([thread], |row| row.get(0))
        .optional()?
        .unwrap_or(false))
}

fn set_held(db: &Connection, thread: ThreadId, held: bool) -> Result<(), Error> {
    db.prepare_cached("UPDATE threads SET queue_held = ?2 WHERE id = ?1")?
        .execute(params![thread, held])?;
    Ok(())
}

/// Releases a held queue so its inputs run as they are. Idempotent: releasing
/// a queue that is not held does nothing.
pub(super) fn release(db: &Connection, thread: ThreadId) -> Result<(), Error> {
    store::require_thread(db, thread)?;
    set_held(db, thread, false)
}

/// Takes the held user inputs out of the queue, oldest first, and releases
/// the hold. The caller sends them on merged with the new input.
pub(super) fn take_held(db: &Connection, thread: ThreadId) -> Result<Vec<Prompt>, Error> {
    if !is_held(db, thread)? {
        return Ok(Vec::new());
    }
    set_held(db, thread, false)?;
    let held: Vec<(RunId, String)> = db
        .prepare_cached(
            "SELECT id, prompt FROM runs
             WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt' ORDER BY id",
        )?
        .query_map([thread], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let runs: Vec<RunId> = held.iter().map(|(run, _)| *run).collect();
    cancel_queued(db, &runs, "merged into a later input")?;
    held.into_iter()
        .map(|(_, prompt)| store::from_json(&prompt))
        .collect()
}

pub(super) fn read_status(
    db: &Connection,
    thread: ThreadId,
    setup_failed: bool,
) -> Result<ThreadStatus, Error> {
    let working = is_working(db, thread)?;
    let last = if working || setup_failed {
        None
    } else {
        db.prepare_cached(
            "SELECT status FROM runs WHERE thread = ?1 AND end_entry IS NOT NULL
             ORDER BY end_entry DESC LIMIT 1",
        )?
        .query_row([thread], |row| row.get::<_, String>(0))
        .optional()?
        .as_deref()
        .map(decode_status)
        .transpose()?
    };
    Ok(crate::workspace::decisions::threads::status(
        working,
        setup_failed,
        last,
    ))
}

/// Whether a run is queued or running.
pub(super) fn is_working(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT EXISTS (SELECT 1 FROM runs AS r JOIN threads AS t ON t.id = r.thread
             WHERE r.thread = ?1 AND {PENDING_RUN})"
        ))?
        .query_row([thread], |row| row.get(0))?)
}

/// Queued user inputs, in run order. The server's own continuation runs
/// are omitted.
pub(super) fn read_queue(db: &Connection, thread: ThreadId) -> Result<Vec<QueuedInput>, Error> {
    queue_rows(db, thread, None, None)
}

/// Reads at most `limit` queued inputs after `after`, plus one lookahead row.
/// The caller applies its byte budget and keeps the lookahead as the
/// continuation signal.
pub(super) fn queued_inputs(
    db: &Connection,
    thread: ThreadId,
    after: Option<RunId>,
    limit: usize,
) -> Result<Vec<QueuedInput>, Error> {
    queue_rows(db, thread, after, Some(limit))
}

fn queue_rows(
    db: &Connection,
    thread: ThreadId,
    after: Option<RunId>,
    limit: Option<usize>,
) -> Result<Vec<QueuedInput>, Error> {
    let limit = limit.map_or(i64::MAX, |limit| {
        i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX)
    });
    db.prepare_cached(
        "SELECT id, prompt FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
    )?
    .query_map(params![thread, after, limit], |row| {
        Ok((row.get::<_, RunId>(0)?, row.get::<_, String>(1)?))
    })?
    .map(|row| {
        let (run, prompt) = row?;
        Ok(QueuedInput {
            run,
            prompt: store::from_json(&prompt)?,
        })
    })
    .collect()
}

const RUN_COLUMNS: &str =
    "id, kind, status, answer, error, usage, failure_reason, failure_certainty, retry_at";

fn project_run(thread: ThreadId, row: &Row<'_>) -> rusqlite::Result<Result<Run, Error>> {
    let id: RunId = row.get(0)?;
    let kind: String = row.get(1)?;
    let status: String = row.get(2)?;
    let answer: Option<String> = row.get(3)?;
    let error: Option<String> = row.get(4)?;
    let usage: Option<String> = row.get(5)?;
    let failure_reason: Option<String> = row.get(6)?;
    let failure_certainty: Option<String> = row.get(7)?;
    let retry_at: Option<i64> = row.get(8)?;
    Ok((|| {
        Ok(Run {
            id,
            thread,
            kind: Origin::parse(&kind)?.wire(),
            state: run_state(decode_status(&status)?, answer, error),
            // Usage is shown, not relied on: one this version cannot read is
            // left out.
            usage: usage.and_then(|usage| serde_json::from_str(&usage).ok()),
            failure: decode_failure(failure_reason, failure_certainty, retry_at)?,
        })
    })())
}

/// Reads run `run` of `thread`, or its latest.
pub(crate) fn read_run(
    db: &Connection,
    thread: ThreadId,
    run: Option<RunId>,
) -> Result<Option<Run>, Error> {
    if run.is_none() {
        store::require_thread(db, thread)?;
    }
    db.prepare_cached(&format!(
        "SELECT {RUN_COLUMNS} FROM runs WHERE thread = ?1 AND (?2 IS NULL OR id = ?2)
         ORDER BY id DESC LIMIT 1"
    ))?
    .query_row(params![thread, run], |row| project_run(thread, row))
    .optional()?
    .transpose()
}

/// A run to queue.
#[derive(Clone, Copy)]
pub(super) struct NewRun<'a> {
    pub(super) prompt: &'a Prompt,
    pub(super) origin: Origin,
    pub(super) steers: Option<RunId>,
    /// An entry already appended that stands in for the prompt, such as a
    /// task's result.
    pub(super) existing_entry: Option<EntryId>,
}

impl<'a> NewRun<'a> {
    pub(super) const fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            origin: Origin::Prompt,
            existing_entry: None,
            steers: None,
        }
    }
}

pub(super) fn enqueue(db: &Connection, thread: ThreadId, new: NewRun<'_>) -> Result<RunId, Error> {
    let id = RunId::new();
    db.prepare_cached(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry, steers)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
    )?
    .execute(params![
        id,
        thread,
        new.origin.as_str(),
        store::json(new.prompt)?,
        new.existing_entry,
        new.steers,
    ])?;
    let record = StoredThread::require(db, thread)?;
    let title = titles::enqueue(record.title, &new.prompt.display_text());
    store::set_title(db, thread, &title)?;
    if new.origin == Origin::Prompt {
        store::touch(db, thread, lifecycle::on_input)?;
        db.execute(
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            [thread],
        )?;
    } else {
        store::touch(db, thread, lifecycle::on_agent_activity)?;
    }
    Ok(id)
}

pub(crate) fn active_run_from(db: &Connection, thread: ThreadId) -> Result<Option<RunId>, Error> {
    store::require_thread(db, thread)?;
    active_run(db, thread)
}

fn active_run(db: &Connection, thread: ThreadId) -> Result<Option<RunId>, Error> {
    Ok(db
        .prepare_cached("SELECT id FROM runs WHERE thread = ?1 AND status = 'running'")?
        .query_row([thread], |row| row.get(0))
        .optional()?)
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

pub(super) fn status(
    db: &Connection,
    thread: ThreadId,
    run: RunId,
) -> Result<Option<RunStatus>, Error> {
    db.prepare_cached("SELECT status FROM runs WHERE id = ?1 AND thread = ?2")?
        .query_row(params![run, thread], |row| row.get::<_, String>(0))
        .optional()?
        .as_deref()
        .map(decode_status)
        .transpose()
}

pub(super) struct ReplayPrompt {
    pub(super) prompt: String,
    pub(super) answer: String,
}

/// The user's prompts and their answers, newest first: every finished one, or
/// just the latest. Resumes and task results are the server's and left out.
pub(super) fn replay_prompts(
    db: &Connection,
    thread: ThreadId,
    finished: bool,
) -> Result<Vec<ReplayPrompt>, Error> {
    let filter = if finished {
        "AND status IN ('completed', 'failed', 'cancelled', 'interrupted')"
    } else {
        ""
    };
    let limit = if finished { -1 } else { 1 };
    db.prepare_cached(&format!(
        "SELECT prompt, answer FROM runs WHERE thread = ?1 AND kind = 'prompt' {filter}
         ORDER BY id DESC LIMIT ?2"
    ))?
    .query_map(params![thread, limit], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?
    .map(|row| {
        let (prompt, answer) = row?;
        Ok(ReplayPrompt {
            prompt: store::from_json::<Prompt>(&prompt)?.display_text(),
            answer: answer.unwrap_or_default(),
        })
    })
    .collect()
}

pub(super) struct Claimed {
    pub(super) id: RunId,
    pub(super) entry: EntryId,
    pub(super) prompt: Prompt,
}

/// The run at the head of a thread's queue, and the entry it starts with.
pub(super) struct Head {
    id: RunId,
    prompt: Prompt,
    /// The entry to append when it starts, if it has none yet.
    start: Option<NewEntry>,
}

/// What an idle worker should do: the run at the head of its queue, or an
/// orphaned running run to settle.
pub(super) fn next(db: &Connection, thread: ThreadId) -> Result<(Claim, Option<Head>), Error> {
    let active = active_run(db, thread)?;
    let head = db
        .prepare_cached(&format!(
            "SELECT r.id, r.kind, r.prompt, r.prompt_entry
             FROM runs AS r JOIN threads AS t ON t.id = r.thread
             WHERE r.thread = ?1 AND r.status = 'queued' AND {PENDING_RUN}
             ORDER BY {QUEUE_ORDER} LIMIT 1"
        ))?
        .query_row([thread], |row| {
            Ok((
                row.get::<_, RunId>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<EntryId>>(3)?,
            ))
        })
        .optional()?;
    let claim = decisions::claim(active, head.as_ref().map(|(id, ..)| *id));
    let head = head
        .map(|(id, kind, prompt, entry)| {
            let prompt: Prompt = store::from_json(&prompt)?;
            let start = match (entry, Origin::parse(&kind)?) {
                (Some(_), _) => None,
                (None, Origin::Resume) => Some(NewEntry::Resumed),
                (None, _) => Some(NewEntry::Prompt {
                    prompt: prompt.clone(),
                }),
            };
            Ok::<_, Error>(Head { id, prompt, start })
        })
        .transpose()?;
    Ok((claim, head))
}

impl Head {
    pub(super) const fn start_entry(&self) -> Option<&NewEntry> {
        self.start.as_ref()
    }

    /// Starts this run, if it still heads an idle thread's queue, with its
    /// staged start entry.
    pub(super) fn start(
        self,
        db: &Connection,
        thread: ThreadId,
        staged: Option<&PreparedEntry>,
        workspace: &Workspace,
    ) -> Result<Option<(Claimed, super::admission::Grant)>, Error> {
        let (claim, head) = next(db, thread)?;
        if claim != Claim::Start(self.id)
            || head.is_none()
            || super::git::thread_checkout_removing(db, thread)?
        {
            return Ok(None);
        }
        let Some(grant) = workspace.admit_run(db, thread)? else {
            return Ok(None);
        };
        let entry = match (&self.start, staged) {
            (Some(data), Some(staged)) => store::append_entry(db, thread, data, staged)?,
            (None, _) => db
                .prepare_cached("SELECT prompt_entry FROM runs WHERE id = ?1")?
                .query_row([self.id], |row| row.get::<_, Option<EntryId>>(0))?
                .ok_or_else(|| Error::corrupt("queued run lost its entry"))?,
            (Some(_), None) => return Err(Error::corrupt("start entry was not staged")),
        };
        db.prepare_cached(
            "UPDATE runs SET status = 'running', prompt_entry = ?2, quota_group = ?3
             WHERE id = ?1",
        )?
        .execute(params![self.id, entry, grant.group()])?;
        super::admission::clear_wait(db, thread)?;
        Ok(Some((
            Claimed {
                id: self.id,
                entry,
                prompt: self.prompt,
            },
            grant,
        )))
    }
}

/// Opens a continuation run and its synthetic entry atomically.
pub(super) fn begin_unprompted(
    db: &Connection,
    thread: ThreadId,
) -> Result<(RunId, EntryId), Error> {
    let data = NewEntry::Continued;
    let entry = store::append_entry(db, thread, &data, &PreparedEntry::inline(&data)?)?;
    let run = RunId::new();
    db.execute(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'unprompted', 'running', ?3, ?4)",
        params![run, thread, store::json(&Prompt::default())?, entry],
    )?;
    store::touch(db, thread, lifecycle::on_agent_activity)?;
    Ok((run, entry))
}

/// Records a run that already finished elsewhere, such as a turn imported
/// from a harness's saved history, through the same settlement as a live run.
/// It counts as seen: nobody was waiting for it.
pub(super) fn record_finished(
    db: &Connection,
    thread: ThreadId,
    prompt: &Prompt,
    prompt_entry: EntryId,
    settlement: Settlement,
    prepared: &PreparedEntry,
) -> Result<RunId, Error> {
    let run = RunId::new();
    db.execute(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'prompt', 'running', ?3, ?4)",
        params![run, thread, store::json(prompt)?, prompt_entry],
    )?;
    settle(db, thread, run, settlement, prepared, true)?;
    Ok(run)
}

pub(super) fn has_queue(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1 AND status = 'queued')",
        )?
        .query_row([thread], |row| row.get(0))?)
}

const fn failure_name(reason: RunFailureReason) -> &'static str {
    match reason {
        RunFailureReason::Transient => "transient",
        RunFailureReason::RateLimited => "rate_limited",
        RunFailureReason::QuotaExhausted => "quota_exhausted",
        RunFailureReason::Auth => "auth",
        RunFailureReason::Policy => "policy",
        RunFailureReason::ContextExhausted => "context_exhausted",
        RunFailureReason::Refused => "refused",
        RunFailureReason::Invalid => "invalid",
        RunFailureReason::HarnessLost => "harness_lost",
    }
}

const fn certainty_name(certainty: RunFailureCertainty) -> &'static str {
    match certainty {
        RunFailureCertainty::NotDelivered => "not_delivered",
        RunFailureCertainty::RejectedBeforeExecution => "rejected_before_execution",
        RunFailureCertainty::PossiblyExecuted => "possibly_executed",
        RunFailureCertainty::Completed => "completed",
    }
}

fn decode_failure(
    reason: Option<String>,
    certainty: Option<String>,
    retry_at: Option<i64>,
) -> Result<Option<RunFailure>, Error> {
    let (reason, certainty) = match (reason, certainty) {
        (None, None) => return Ok(None),
        (Some(reason), Some(certainty)) => (reason, certainty),
        _ => return Err(Error::corrupt("run failure lacks its reason or certainty")),
    };
    let reason = match reason.as_str() {
        "transient" => RunFailureReason::Transient,
        "rate_limited" => RunFailureReason::RateLimited,
        "quota_exhausted" => RunFailureReason::QuotaExhausted,
        "auth" => RunFailureReason::Auth,
        "policy" => RunFailureReason::Policy,
        "context_exhausted" => RunFailureReason::ContextExhausted,
        "refused" => RunFailureReason::Refused,
        "invalid" => RunFailureReason::Invalid,
        "harness_lost" => RunFailureReason::HarnessLost,
        other => return Err(Error::corrupt(format!("unknown failure reason {other}"))),
    };
    let certainty = match certainty.as_str() {
        "not_delivered" => RunFailureCertainty::NotDelivered,
        "rejected_before_execution" => RunFailureCertainty::RejectedBeforeExecution,
        "possibly_executed" => RunFailureCertainty::PossiblyExecuted,
        "completed" => RunFailureCertainty::Completed,
        other => return Err(Error::corrupt(format!("unknown failure certainty {other}"))),
    };
    Ok(Some(RunFailure {
        reason,
        certainty,
        retry_at,
    }))
}

/// Records the stop intent for a running run. It is written in the same
/// transaction that withdraws the run's requests and signals its worker.
pub(super) fn request_stop(db: &Connection, run: RunId) -> Result<(), Error> {
    db.prepare_cached(
        "UPDATE runs SET stop_requested_at = ?2
         WHERE id = ?1 AND status = 'running'",
    )?
    .execute(params![run, store::now()])?;
    Ok(())
}

/// Whether a stop intent committed before this transaction.
pub(super) fn stop_requested(db: &Connection, run: RunId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached("SELECT stop_requested_at IS NOT NULL FROM runs WHERE id = ?1")?
        .query_row([run], |row| row.get(0))?)
}

pub(super) fn steer_requested(db: &Connection, run: RunId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM runs WHERE steers = ?1)")?
        .query_row([run], |row| row.get(0))?)
}

/// The final transcript batch that settles with a turn.
pub(super) struct SettlementBatch<'a> {
    pub(super) session: &'a str,
    pub(super) publications: &'a [Publication],
    pub(super) media: &'a [ExtractedMedia],
    pub(super) snapshot: Option<SessionSnapshot>,
    /// The settlement implied by the harness response and the shell signals.
    pub(super) natural: Settlement,
    /// The end entry staged from `natural`.
    pub(super) natural_end: &'a PreparedEntry,
    pub(super) watched: bool,
}

/// Commits a turn's final transcript, session snapshot, and settlement in one
/// writer transaction.
///
/// A response that lost to a stop is still published: its transcript entries
/// are the evidence of what the harness said. Returns whether the thread's
/// summary needs relisting from the snapshot.
pub(super) fn settle_turn(
    db: &Connection,
    thread: ThreadId,
    run: RunId,
    batch: SettlementBatch<'_>,
) -> Result<bool, Error> {
    super::attachments::link_media_blobs(db, thread, batch.media)?;
    let relist = match batch.snapshot {
        Some(snapshot) => persist_snapshot(db, thread, snapshot, None)?,
        None => false,
    };
    for publication in batch.publications {
        publication.publish(db, thread, batch.session)?;
    }
    let late_outcome = Some(batch.natural.end.clone());
    settle_run(
        db,
        thread,
        run,
        batch.natural,
        batch.natural_end,
        batch.watched,
        late_outcome,
    )?;
    Ok(relist)
}

/// The stop intent that committed before this transaction, as the settlement
/// it dictates.
///
/// This is the one place first-commit-wins is decided. Stop intents and
/// settlements are serialized by the single SQLite writer, so reading the
/// column inside the settlement transaction orders them; every path that ends
/// a running run goes through here.
fn committed_stop(
    db: &Connection,
    run: RunId,
    late_outcome: Option<RunEnd>,
) -> Result<Option<Settlement>, Error> {
    Ok(stop_requested(db, run)?.then(|| Settlement::stopped_by_user(late_outcome)))
}

/// Settles a run, choosing between the turn's natural outcome and a stop
/// intent that committed first.
///
/// If the stop won, the run ends cancelled even when the harness had answered;
/// that outcome is retained in `runs.late_outcome` and its final transcript
/// entries still commit as evidence. If this transaction commits first, the
/// response decides the outcome, and a later stop finds no running row and
/// changes nothing.
fn settle_run(
    db: &Connection,
    thread: ThreadId,
    run: RunId,
    natural: Settlement,
    natural_end: &PreparedEntry,
    watched: bool,
    late_outcome: Option<RunEnd>,
) -> Result<(), Error> {
    if let Some(settlement) = committed_stop(db, run, late_outcome)? {
        let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
        settle(db, thread, run, settlement, &prepared, watched)
    } else {
        settle(db, thread, run, natural, natural_end, watched)
    }
}

/// Settles a run outside a turn, creating its end entry in the transaction.
pub(super) fn settle_simple(
    db: &Connection,
    thread: ThreadId,
    run: RunId,
    natural: Settlement,
    watched: bool,
) -> Result<(), Error> {
    let prepared = PreparedEntry::inline(&NewEntry::Run(natural.end.clone()))?;
    settle_run(db, thread, run, natural, &prepared, watched, None)
}

fn settle(
    db: &Connection,
    thread: ThreadId,
    run: RunId,
    settlement: Settlement,
    prepared: &PreparedEntry,
    watched: bool,
) -> Result<(), Error> {
    let Settlement {
        status,
        end,
        late_outcome,
    } = settlement;
    let ended: RunStatus = status.into();
    let data = NewEntry::Run(end);
    let entry = store::append_entry(db, thread, &data, prepared)?;
    let NewEntry::Run(end) = data else {
        unreachable!()
    };
    let failure = end.failure.as_ref();
    db.prepare_cached(
        "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5, usage = ?6,
         failure_reason = ?7, failure_certainty = ?8, retry_at = ?9, late_outcome = ?10
         WHERE id = ?1",
    )?
    .execute(params![
        run,
        encode_status(ended),
        end.answer,
        end.error,
        entry,
        end.usage.as_ref().map(store::json).transpose()?,
        failure.map(|failure| failure_name(failure.reason)),
        failure.map(|failure| certainty_name(failure.certainty)),
        failure.and_then(|failure| failure.retry_at),
        late_outcome.as_ref().map(store::json).transpose()?,
    ])?;
    store::withdraw_pending(
        db,
        Some(run),
        crate::workspace::decisions::requests::on_settle(ended),
    )?;
    store::touch(db, thread, |current| {
        lifecycle::on_run_end(current, watched)
    })
}

/// Ends a running run whose settlement could not write an end entry, after
/// the same stop verdict every other settlement path reads.
pub(super) fn mark_unsettled(db: &Connection, run: RunId, message: &str) -> Result<(), Error> {
    let settlement = committed_stop(db, run, None)?
        .unwrap_or_else(|| Settlement::unrecorded(message.to_owned()));
    release_without_entry(db, run, settlement)
}

/// Writes a terminal state without an end entry. The caller has already
/// applied the stop verdict.
fn release_without_entry(db: &Connection, run: RunId, settlement: Settlement) -> Result<(), Error> {
    let Settlement { status, end, .. } = settlement;
    let RunEnd { error, failure, .. } = end;
    let ended: RunStatus = status.into();
    let failure = failure.as_ref();
    let changed = db
        .prepare_cached(
            "UPDATE runs SET status = ?2, answer = NULL, error = ?3, end_entry = NULL,
             usage = NULL, failure_reason = ?4, failure_certainty = ?5, retry_at = ?6,
             late_outcome = NULL
             WHERE id = ?1 AND status = 'running'",
        )?
        .execute(params![
            run,
            encode_status(ended),
            error,
            failure.map(|failure| failure_name(failure.reason)),
            failure.map(|failure| certainty_name(failure.certainty)),
            failure.and_then(|failure| failure.retry_at),
        ])?;
    if changed != 0 {
        store::withdraw_pending(
            db,
            Some(run),
            crate::workspace::decisions::requests::on_settle(ended),
        )?;
    }
    Ok(())
}

/// Settles the runs a stopped daemon left running and queues a continuation
/// for each one the user had not stopped, so work in progress resumes on its
/// own once the daemon is back. The harness reloads its saved session and is
/// asked to continue; questions it was waiting on are withdrawn, and it asks
/// again if it still needs them.
pub(super) fn recover(db: &Connection) -> Result<(), Error> {
    store::withdraw_pending(db, None, viz_protocol::Withdrawal::Restarted)?;
    let running = db
        .prepare(
            "SELECT id, thread, stop_requested_at IS NOT NULL FROM runs WHERE status = 'running'",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(RunId, ThreadId, bool)>>>()?;
    let resume = Prompt::new(RESUME_PROMPT);
    for (run, thread, stopped) in running {
        settle_simple(db, thread, run, Settlement::interrupted(), false)?;
        if !stopped {
            enqueue(
                db,
                thread,
                NewRun {
                    origin: Origin::Resume,
                    ..NewRun::new(&resume)
                },
            )?;
        }
    }
    Ok(())
}

/// The hidden instruction a resumed run sends the agent.
pub(super) const RESUME_PROMPT: &str = "Continue from where you left off.";

pub(super) fn queued_threads(db: &Connection) -> Result<HashSet<ThreadId>, Error> {
    Ok(db
        .prepare("SELECT DISTINCT thread FROM runs WHERE status = 'queued'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn queue(db: &Connection, thread: ThreadId) -> Result<Vec<RunId>, Error> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT r.id FROM runs AS r WHERE r.thread = ?1 AND r.status = 'queued' ORDER BY {QUEUE_ORDER}"
        ))?
        .query_map([thread], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn cancel_queued(db: &Connection, runs: &[RunId], reason: &str) -> Result<(), Error> {
    let mut update = db.prepare_cached(
        "UPDATE runs SET status = 'cancelled', error = ?2 WHERE id = ?1 AND status = 'queued'",
    )?;
    for run in runs {
        update.execute(params![run, reason])?;
    }
    Ok(())
}

/// Cancels a queued user input before it runs and returns it.
///
/// # Errors
/// The run must be a user input that is still queued: one that has started,
/// ended, or belongs to the server (a task result or resume) is rejected.
pub(super) fn remove(db: &Connection, thread: ThreadId, run: RunId) -> Result<QueuedInput, Error> {
    let prompt: String = db
        .prepare_cached(
            "SELECT prompt FROM runs
             WHERE id = ?1 AND thread = ?2 AND status = 'queued' AND kind = 'prompt'",
        )?
        .query_row(params![run, thread], |row| row.get(0))
        .optional()?
        .ok_or(decisions::NotQueued)?;
    cancel_queued(db, &[run], "removed from queue")?;
    prune_wait(db, thread)?;
    if read_queue(db, thread)?.is_empty() {
        set_held(db, thread, false)?;
    }
    Ok(QueuedInput {
        run,
        prompt: store::from_json(&prompt)?,
    })
}

/// Cancels what `scope` covers and returns the runs to stop. Interrupting
/// the turn holds any queued user inputs; stopping everything releases them
/// by cancelling them.
pub(super) fn cancel(
    db: &Connection,
    thread: ThreadId,
    scope: StopScope,
) -> Result<decisions::Cancellation, Error> {
    let cancellation = decisions::cancel(queue(db, thread)?, active_run_from(db, thread)?, scope);
    cancel_queued(db, &cancellation.queued, "cancelled before dispatch")?;
    if let Some(active) = cancellation.active {
        request_stop(db, active)?;
    }
    match scope {
        StopScope::Turn => {
            let waiting = !read_queue(db, thread)?.is_empty();
            set_held(db, thread, waiting)?;
        }
        StopScope::All => set_held(db, thread, false)?,
        StopScope::Run { .. } => {}
    }
    prune_wait(db, thread)?;
    Ok(cancellation)
}

/// The wait belongs to the thread while it has runnable queued work.
fn prune_wait(db: &Connection, thread: ThreadId) -> Result<(), Error> {
    db.prepare_cached(&format!(
        "UPDATE threads AS t SET capacity_group = NULL, capacity_position = NULL
         WHERE t.id = ?1 AND t.capacity_group IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM runs AS r WHERE r.thread = t.id AND r.status = 'queued'
               AND {PENDING_RUN}
         )"
    ))?
    .execute([thread])?;
    Ok(())
}

pub(super) fn require_idle(db: &Connection, thread: ThreadId) -> Result<(), Error> {
    if is_working(db, thread)? {
        return Err(decisions::Busy.into());
    }
    Ok(())
}

pub(super) fn has_history(db: &Connection, thread: ThreadId) -> Result<bool, Error> {
    Ok(db
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1)")?
        .query_row([thread], |row| row.get(0))?)
}
