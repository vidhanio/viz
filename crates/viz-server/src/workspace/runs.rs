//! Durable runs: queueing, quota admission, the single running slot, and how
//! runs end.
//!
//! A run's kind says who queued it. User inputs run before the server's own
//! runs (task results and resumes), each group in the order queued. A quota
//! group admits at most its configured number of concurrent attempts; SQLite
//! is the authority, and a refused claim records its wait on the thread row.

use std::collections::HashSet;

use sqlx::SqliteConnection;
use viz_protocol::{
    Prompt, QueuePage, QueuedInput, QueuedInputSummary, RunEnd, RunFailure, RunFailureCertainty,
    RunFailureReason, RunId, RunState, RunStatus, StopScope, ThreadId, ThreadStatus, limits,
};

use super::{
    Workspace,
    blobs::ExtractedMedia,
    db::Tx,
    harnesses::Catalogue,
    requests,
    sessions::persist_snapshot,
    threads::{self, StoredThread},
    transcript,
    transcript::{PreparedEntry, Publication},
};
use crate::{
    acp::SessionSnapshot,
    error::Error,
    wire::{EntryId, NewEntry, Run, RunKind},
    workspace::StoredId,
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
            .read(async move |db| queued_inputs(db, thread, after, limit).await)
            .await?;
        let inputs: Vec<QueuedInputSummary> = inputs.into_iter().map(Into::into).collect();
        let (inputs, next) = threads::queue_page(inputs, limit, limits::PAGE_WIRE_BYTES);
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

/// Whether the thread's queued user inputs are held by an interrupt.
pub(super) async fn is_held(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key = thread.stored();
    let held: Option<i64> =
        sqlx::query_scalar!("SELECT queue_held FROM threads WHERE id = ?1", thread_key,)
            .fetch_optional(db)
            .await?;
    Ok(held.is_some_and(|held| held != 0))
}

async fn set_held(db: &mut SqliteConnection, thread: ThreadId, held: bool) -> Result<(), Error> {
    let thread_key = thread.stored();
    let held_value = held;
    sqlx::query!(
        "UPDATE threads SET queue_held = ?2 WHERE id = ?1",
        thread_key,
        held_value,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Releases a held queue so its inputs run as they are. Idempotent: releasing
/// a queue that is not held does nothing.
pub(super) async fn release(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    threads::require_thread(db, thread).await?;
    set_held(db, thread, false).await
}

/// Takes the held user inputs out of the queue, oldest first, and releases
/// the hold. The caller sends them on merged with the new input.
pub(super) async fn take_held(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<Prompt>, Error> {
    if !is_held(db, thread).await? {
        return Ok(Vec::new());
    }
    set_held(db, thread, false).await?;
    let thread_key_2 = thread.stored();
    let held = sqlx::query!(
        "SELECT id, prompt FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt' ORDER BY id",
        thread_key_2,
    )
    .fetch_all(&mut *db)
    .await?;
    let mut runs = Vec::with_capacity(held.len());
    let mut prompts = Vec::with_capacity(held.len());
    for row in held {
        runs.push(RunId::from_stored(&row.id)?);
        prompts.push(row.prompt);
    }
    cancel_queued(db, &runs, "merged into a later input").await?;
    prompts
        .into_iter()
        .map(|prompt| super::from_json(&prompt))
        .collect()
}

pub(super) async fn read_status(
    db: &mut SqliteConnection,
    thread: ThreadId,
    setup_failed: bool,
) -> Result<ThreadStatus, Error> {
    let working = is_working(db, thread).await?;
    let last = if working || setup_failed {
        None
    } else {
        let thread_key = thread.stored();
        let status: Option<String> = sqlx::query_scalar!(
            "SELECT status FROM runs WHERE thread = ?1 AND end_entry IS NOT NULL
             ORDER BY end_entry DESC LIMIT 1",
            thread_key,
        )
        .fetch_optional(db)
        .await?;
        status.as_deref().map(decode_status).transpose()?
    };
    Ok(threads::status(working, setup_failed, last))
}

/// Whether a run is queued or running.
pub(super) async fn is_working(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key_3 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM pending_runs WHERE thread = ?1) != 0",
        thread_key_3,
    )
    .fetch_one(db)
    .await?
        != 0)
}

/// Queued user inputs, in run order. The server's own continuation runs
/// are omitted.
pub(super) async fn read_queue(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<QueuedInput>, Error> {
    queue_rows(db, thread, None, None).await
}

/// Reads at most `limit` queued inputs after `after`, plus one lookahead row.
/// The caller applies its byte budget and keeps the lookahead as the
/// continuation signal.
pub(super) async fn queued_inputs(
    db: &mut SqliteConnection,
    thread: ThreadId,
    after: Option<RunId>,
    limit: usize,
) -> Result<Vec<QueuedInput>, Error> {
    queue_rows(db, thread, after, Some(limit)).await
}

async fn queue_rows(
    db: &mut SqliteConnection,
    thread: ThreadId,
    after: Option<RunId>,
    limit: Option<usize>,
) -> Result<Vec<QueuedInput>, Error> {
    let limit = limit.map_or(i64::MAX, |limit| {
        i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX)
    });
    let thread_key_4 = thread.stored();
    let after_key = after.map(StoredId::stored);
    let limit_value = limit;
    let rows = sqlx::query!(
        "SELECT id, prompt FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
        thread_key_4,
        after_key,
        limit_value,
    )
    .fetch_all(db)
    .await?;
    let mut inputs = Vec::with_capacity(rows.len());
    for row in rows {
        inputs.push(QueuedInput {
            run: RunId::from_stored(&row.id)?,
            prompt: super::from_json(&row.prompt)?,
        });
    }
    Ok(inputs)
}

#[derive(Debug, sqlx::FromRow)]
struct RunRow {
    id: Vec<u8>,
    kind: String,
    status: String,
    answer: Option<String>,
    error: Option<String>,
    usage: Option<String>,
    failure_reason: Option<String>,
    failure_certainty: Option<String>,
    retry_at: Option<i64>,
}

impl RunRow {
    fn into_run(self, thread: ThreadId) -> Result<Run, Error> {
        Ok(Run {
            id: RunId::from_stored(&self.id)?,
            thread,
            kind: Origin::parse(&self.kind)?.wire(),
            state: run_state(decode_status(&self.status)?, self.answer, self.error),
            // Usage is shown, not relied on: one this version cannot read is
            // left out.
            usage: self
                .usage
                .and_then(|usage| serde_json::from_str(&usage).ok()),
            failure: decode_failure(self.failure_reason, self.failure_certainty, self.retry_at)?,
        })
    }
}

/// Reads run `run` of `thread`, or its latest.
pub(crate) async fn read_run(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: Option<RunId>,
) -> Result<Option<Run>, Error> {
    if run.is_none() {
        threads::require_thread(db, thread).await?;
    }
    let thread_key_5 = thread.stored();
    let run_key = run.map(StoredId::stored);
    let row = sqlx::query_as!(
        RunRow,
        "SELECT id, kind, status, answer, error, usage, failure_reason, failure_certainty,
                retry_at
         FROM runs WHERE thread = ?1 AND (?2 IS NULL OR id = ?2)
         ORDER BY id DESC LIMIT 1",
        thread_key_5,
        run_key,
    )
    .fetch_optional(db)
    .await?;
    row.map(|row| row.into_run(thread)).transpose()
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

pub(super) async fn enqueue(
    db: &mut SqliteConnection,
    thread: ThreadId,
    new: NewRun<'_>,
) -> Result<RunId, Error> {
    let id = RunId::new();
    let id_key = id.stored();
    let thread_key_6 = thread.stored();
    let origin_text = new.origin.as_str();
    let prompt_json = super::json(new.prompt)?;
    let prompt_entry_key = new.existing_entry.map(StoredId::stored);
    let steers_key = new.steers.map(StoredId::stored);
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry, steers)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
        id_key,
        thread_key_6,
        origin_text,
        prompt_json,
        prompt_entry_key,
        steers_key,
    )
    .execute(&mut *db)
    .await?;
    let record = StoredThread::require(db, thread).await?;
    let title = threads::enqueue(record.title, &new.prompt.display_text());
    threads::set_title(db, thread, &title).await?;
    if new.origin == Origin::Prompt {
        threads::touch(db, thread, threads::on_input).await?;
        let thread_key_7 = thread.stored();
        sqlx::query!(
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            thread_key_7,
        )
        .execute(&mut *db)
        .await?;
    } else {
        threads::touch(db, thread, threads::on_agent_activity).await?;
    }
    Ok(id)
}

pub(crate) async fn active_run_from(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<RunId>, Error> {
    threads::require_thread(db, thread).await?;
    active_run(db, thread).await
}

async fn active_run(db: &mut SqliteConnection, thread: ThreadId) -> Result<Option<RunId>, Error> {
    let thread_key = thread.stored();
    let id: Option<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'running'",
        thread_key,
    )
    .fetch_optional(db)
    .await?;
    match id {
        Some(id) => Ok(Some(RunId::from_stored(&id)?)),
        None => Ok(None),
    }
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
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
) -> Result<Option<RunStatus>, Error> {
    let run_key = run.stored();
    let thread_key = thread.stored();
    let status: Option<String> = sqlx::query_scalar!(
        "SELECT status FROM runs WHERE id = ?1 AND thread = ?2",
        run_key,
        thread_key
    )
    .fetch_optional(db)
    .await?;
    status.as_deref().map(decode_status).transpose()
}

pub(super) struct ReplayPrompt {
    pub(super) prompt: String,
    pub(super) answer: String,
}

/// The user's prompts and their answers, newest first: every finished one, or
/// just the latest. Resumes and task results are the server's and left out.
pub(super) async fn replay_prompts(
    db: &mut SqliteConnection,
    thread: ThreadId,
    finished: bool,
) -> Result<Vec<ReplayPrompt>, Error> {
    let rows = if finished {
        let thread_key_8 = thread.stored();
        sqlx::query_as!(
            ReplayRow,
            "SELECT prompt, answer FROM runs
             WHERE thread = ?1 AND kind = 'prompt'
               AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
             ORDER BY id DESC",
            thread_key_8,
        )
        .fetch_all(&mut *db)
        .await?
    } else {
        let thread_key_9 = thread.stored();
        sqlx::query_as!(
            ReplayRow,
            "SELECT prompt, answer FROM runs WHERE thread = ?1 AND kind = 'prompt'
             ORDER BY id DESC LIMIT 1",
            thread_key_9,
        )
        .fetch_all(&mut *db)
        .await?
    };
    rows.into_iter()
        .map(|row| {
            Ok(ReplayPrompt {
                prompt: super::from_json::<Prompt>(&row.prompt)?.display_text(),
                answer: row.answer.unwrap_or_default(),
            })
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct ReplayRow {
    prompt: String,
    answer: Option<String>,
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
pub(super) async fn next(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(Claim, Option<Head>), Error> {
    let active = active_run(db, thread).await?;
    let thread_key_10 = thread.stored();
    let head = sqlx::query!(
        "SELECT r.id, r.kind, r.prompt, r.prompt_entry
         FROM runs AS r
         WHERE r.thread = ?1 AND r.status = 'queued'
           AND r.id IN (SELECT id FROM pending_runs)
         ORDER BY r.kind <> 'prompt', r.id LIMIT 1",
        thread_key_10,
    )
    .fetch_optional(&mut *db)
    .await?;
    let head_id = head
        .as_ref()
        .map(|row| RunId::from_stored(&row.id))
        .transpose()?;
    let claim = claim(active, head_id);
    let head = match head {
        None => None,
        Some(row) => {
            let prompt: Prompt = super::from_json(&row.prompt)?;
            let entry = row
                .prompt_entry
                .as_deref()
                .map(EntryId::from_stored)
                .transpose()?;
            let start = match (entry, Origin::parse(&row.kind)?) {
                (Some(_), _) => None,
                (None, Origin::Resume) => Some(NewEntry::Resumed),
                (None, _) => Some(NewEntry::Prompt {
                    prompt: prompt.clone(),
                }),
            };
            Some(Head {
                id: RunId::from_stored(&row.id)?,
                prompt,
                start,
            })
        }
    };
    Ok((claim, head))
}

impl Head {
    pub(super) const fn start_entry(&self) -> Option<&NewEntry> {
        self.start.as_ref()
    }

    /// Starts this run, if it still heads an idle thread's queue, with its
    /// staged start entry.
    pub(super) async fn start(
        self,
        db: &mut SqliteConnection,
        thread: ThreadId,
        staged: Option<&PreparedEntry>,
        workspace: &Workspace,
    ) -> Result<Option<(Claimed, Grant)>, Error> {
        let (claim, head) = next(db, thread).await?;
        if claim != Claim::Start(self.id) || head.is_none() {
            return Ok(None);
        }
        let Some(grant) = workspace.admit_run(db, thread).await? else {
            return Ok(None);
        };
        let entry = match (&self.start, staged) {
            (Some(data), Some(staged)) => {
                transcript::append_entry(db, thread, data, staged).await?
            }
            (None, _) => {
                let run_key = self.id.stored();
                let entry: Option<Vec<u8>> =
                    sqlx::query_scalar!("SELECT prompt_entry FROM runs WHERE id = ?1", run_key,)
                        .fetch_one(&mut *db)
                        .await?;
                entry
                    .as_deref()
                    .map(EntryId::from_stored)
                    .transpose()?
                    .ok_or_else(|| Error::corrupt("queued run lost its entry"))?
            }
            (Some(_), None) => return Err(Error::corrupt("start entry was not staged")),
        };
        let id_key_2 = self.id.stored();
        let entry_key = entry.stored();
        let quota_group_2 = grant.group();
        sqlx::query!(
            "UPDATE runs SET status = 'running', prompt_entry = ?2, quota_group = ?3
             WHERE id = ?1",
            id_key_2,
            entry_key,
            quota_group_2,
        )
        .execute(&mut *db)
        .await?;
        clear_wait(db, thread).await?;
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
pub(super) async fn begin_unprompted(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(RunId, EntryId), Error> {
    let data = NewEntry::Continued;
    let entry = transcript::append_entry(db, thread, &data, &PreparedEntry::inline(&data)?).await?;
    let run = RunId::new();
    let run_key_2 = run.stored();
    let thread_key_11 = thread.stored();
    let default_prompt_json = super::json(&Prompt::default())?;
    let entry_key_2 = entry.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'unprompted', 'running', ?3, ?4)",
        run_key_2,
        thread_key_11,
        default_prompt_json,
        entry_key_2,
    )
    .execute(&mut *db)
    .await?;
    threads::touch(db, thread, threads::on_agent_activity).await?;
    Ok((run, entry))
}

/// Records a run that already finished elsewhere, such as a turn imported
/// from a harness's saved history, through the same settlement as a live run.
/// It counts as seen: nobody was waiting for it.
#[expect(
    clippy::too_many_arguments,
    reason = "the finished run prompt, entry, settlement, and staging are one insert"
)]
pub(super) async fn record_finished(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
    prompt_entry: EntryId,
    settlement: Settlement,
    prepared: &PreparedEntry,
) -> Result<RunId, Error> {
    let run = RunId::new();
    let run_key_3 = run.stored();
    let thread_key_12 = thread.stored();
    let prompt_json_2 = super::json(prompt)?;
    let prompt_entry_key_2 = prompt_entry.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'prompt', 'running', ?3, ?4)",
        run_key_3,
        thread_key_12,
        prompt_json_2,
        prompt_entry_key_2,
    )
    .execute(&mut *db)
    .await?;
    settle(db, thread, run, settlement, prepared, true).await?;
    Ok(run)
}

pub(super) async fn has_queue(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key_13 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1 AND status = 'queued') != 0",
        thread_key_13,
    )
    .fetch_one(db)
    .await?
        != 0)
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
pub(super) async fn request_stop(db: &mut SqliteConnection, run: RunId) -> Result<(), Error> {
    let run_key_4 = run.stored();
    let now_value = super::now();
    sqlx::query!(
        "UPDATE runs SET stop_requested_at = ?2 WHERE id = ?1 AND status = 'running'",
        run_key_4,
        now_value,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Whether a stop intent committed before this transaction.
pub(super) async fn stop_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let run_key_5 = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
             SELECT 1 FROM runs WHERE id = ?1 AND stop_requested_at IS NOT NULL
         )",
        run_key_5,
    )
    .fetch_one(&mut *db)
    .await?
        != 0)
}

pub(super) async fn steer_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let run_key_6 = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE steers = ?1) != 0",
        run_key_6,
    )
    .fetch_one(db)
    .await?
        != 0)
}

/// The final transcript batch that settles with a turn.
pub(super) struct SettlementBatch<'a> {
    pub(super) session: &'a str,
    pub(super) publications: &'a [Publication],
    pub(super) media: &'a [ExtractedMedia],
    pub(super) snapshot: Option<SessionSnapshot>,
    /// What pending configuration in the snapshot projects against.
    pub(super) catalogue: &'a Catalogue,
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
pub(super) async fn settle_turn(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    batch: SettlementBatch<'_>,
) -> Result<bool, Error> {
    super::blobs::link_media_blobs(db, thread, batch.media).await?;
    let relist = match batch.snapshot {
        Some(snapshot) => persist_snapshot(db, thread, snapshot, None, batch.catalogue).await?,
        None => false,
    };
    for publication in batch.publications {
        publication.publish(db, thread, batch.session).await?;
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
    )
    .await?;
    Ok(relist)
}

/// The stop intent that committed before this transaction, as the settlement
/// it dictates.
///
/// This is the one place first-commit-wins is decided. Stop intents and
/// settlements are serialized by the single SQLite writer, so reading the
/// column inside the settlement transaction orders them; every path that ends
/// a running run goes through here.
async fn committed_stop(
    db: &mut SqliteConnection,
    run: RunId,
    late_outcome: Option<RunEnd>,
) -> Result<Option<Settlement>, Error> {
    Ok(stop_requested(db, run)
        .await?
        .then(|| Settlement::stopped_by_user(late_outcome)))
}

/// Settles a run, choosing between the turn's natural outcome and a stop
/// intent that committed first.
///
/// If the stop won, the run ends cancelled even when the harness had answered;
/// that outcome is retained in `runs.late_outcome` and its final transcript
/// entries still commit as evidence. If this transaction commits first, the
/// response decides the outcome, and a later stop finds no running row and
/// changes nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "settlement chooses between stop intent and natural outcome"
)]
async fn settle_run(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    natural: Settlement,
    natural_end: &PreparedEntry,
    watched: bool,
    late_outcome: Option<RunEnd>,
) -> Result<(), Error> {
    if let Some(settlement) = committed_stop(db, run, late_outcome).await? {
        let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
        settle(db, thread, run, settlement, &prepared, watched).await
    } else {
        settle(db, thread, run, natural, natural_end, watched).await
    }
}

/// Settles a run outside a turn, creating its end entry in the transaction.
pub(super) async fn settle_simple(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    natural: Settlement,
    watched: bool,
) -> Result<(), Error> {
    let prepared = PreparedEntry::inline(&NewEntry::Run(natural.end.clone()))?;
    settle_run(db, thread, run, natural, &prepared, watched, None).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "the end transaction writes the run row, entry, and hooks together"
)]
async fn settle(
    db: &mut SqliteConnection,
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
    let entry = transcript::append_entry(db, thread, &NewEntry::Run(end.clone()), prepared).await?;
    let failure = end.failure.as_ref();
    let run_key = run.stored();
    let ended_status = encode_status(ended);
    let answer_value = end.answer;
    let error_value = end.error;
    let entry_key = entry.stored();
    let usage_json = end.usage.as_ref().map(super::json).transpose()?;
    let failure_reason = failure.map(|failure| failure_name(failure.reason));
    let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
    let retry_at = failure.and_then(|failure| failure.retry_at);
    let late_outcome_json = late_outcome.as_ref().map(super::json).transpose()?;
    sqlx::query!(
        "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5, usage = ?6,
         failure_reason = ?7, failure_certainty = ?8, retry_at = ?9, late_outcome = ?10
         WHERE id = ?1",
        run_key,
        ended_status,
        answer_value,
        error_value,
        entry_key,
        usage_json,
        failure_reason,
        failure_certainty,
        retry_at,
        late_outcome_json,
    )
    .execute(&mut *db)
    .await?;
    requests::withdraw_pending(db, Some(run), requests::on_settle(ended)).await?;
    threads::touch(db, thread, |current| threads::on_run_end(current, watched)).await
}

/// Ends a running run whose settlement could not write an end entry, after
/// the same stop verdict every other settlement path reads.
pub(super) async fn mark_unsettled(
    db: &mut SqliteConnection,
    run: RunId,
    message: &str,
) -> Result<(), Error> {
    let settlement = committed_stop(db, run, None)
        .await?
        .unwrap_or_else(|| Settlement::unrecorded(message.to_owned()));
    release_without_entry(db, run, settlement).await
}

/// Writes a terminal state without an end entry. The caller has already
/// applied the stop verdict.
async fn release_without_entry(
    db: &mut SqliteConnection,
    run: RunId,
    settlement: Settlement,
) -> Result<(), Error> {
    let Settlement { status, end, .. } = settlement;
    let RunEnd { error, failure, .. } = end;
    let ended: RunStatus = status.into();
    let failure = failure.as_ref();
    let run_key_8 = run.stored();
    let ended_status_2 = encode_status(ended);
    let error_value_2 = error;
    let failure_reason = failure.map(|failure| failure_name(failure.reason));
    let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
    let retry_at = failure.and_then(|failure| failure.retry_at);
    let changed = sqlx::query!(
        "UPDATE runs SET status = ?2, answer = NULL, error = ?3, end_entry = NULL,
         usage = NULL, failure_reason = ?4, failure_certainty = ?5, retry_at = ?6,
         late_outcome = NULL
         WHERE id = ?1 AND status = 'running'",
        run_key_8,
        ended_status_2,
        error_value_2,
        failure_reason,
        failure_certainty,
        retry_at,
    )
    .execute(&mut *db)
    .await?
    .rows_affected();
    if changed != 0 {
        requests::withdraw_pending(db, Some(run), requests::on_settle(ended)).await?;
    }
    Ok(())
}

/// Settles the runs a stopped daemon left running and queues a continuation
/// for each one the user had not stopped, so work in progress resumes on its
/// own once the daemon is back. The harness reloads its saved session and is
/// asked to continue; questions it was waiting on are withdrawn, and it asks
/// again if it still needs them.
pub(super) async fn recover(db: &mut SqliteConnection) -> Result<(), Error> {
    requests::withdraw_pending(db, None, viz_protocol::Withdrawal::Restarted).await?;
    let running = sqlx::query!(
        "SELECT id, thread, stop_requested_at IS NOT NULL AS stopped
         FROM runs WHERE status = 'running'",
    )
    .fetch_all(&mut *db)
    .await?;
    let resume = Prompt::new(RESUME_PROMPT);
    for row in running {
        let run = RunId::from_stored(&row.id)?;
        let thread = ThreadId::from_stored(&row.thread)?;
        settle_simple(db, thread, run, Settlement::interrupted(), false).await?;
        if row.stopped == 0 {
            enqueue(
                db,
                thread,
                NewRun {
                    origin: Origin::Resume,
                    ..NewRun::new(&resume)
                },
            )
            .await?;
        }
    }
    Ok(())
}

/// The hidden instruction a resumed run sends the agent.
pub(super) const RESUME_PROMPT: &str = "Continue from where you left off.";

pub(super) async fn queued_threads(db: &mut SqliteConnection) -> Result<HashSet<ThreadId>, Error> {
    let threads: Vec<Vec<u8>> =
        sqlx::query_scalar!("SELECT DISTINCT thread FROM runs WHERE status = 'queued'")
            .fetch_all(db)
            .await?;
    threads
        .iter()
        .map(|thread| ThreadId::from_stored(thread))
        .collect()
}

async fn queue(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<RunId>, Error> {
    let thread_key = thread.stored();
    let runs: Vec<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'queued'
         ORDER BY kind <> 'prompt', id",
        thread_key,
    )
    .fetch_all(db)
    .await?;
    runs.iter().map(|run| RunId::from_stored(run)).collect()
}

async fn cancel_queued(
    db: &mut SqliteConnection,
    runs: &[RunId],
    reason: &str,
) -> Result<(), Error> {
    for run in runs {
        let run_key_9 = run.stored();
        let reason_value = reason;
        sqlx::query!(
            "UPDATE runs SET status = 'cancelled', error = ?2
             WHERE id = ?1 AND status = 'queued'",
            run_key_9,
            reason_value,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Cancels a queued user input before it runs and returns it.
///
/// # Errors
/// The run must be a user input that is still queued: one that has started,
/// ended, or belongs to the server (a task result or resume) is rejected.
pub(crate) async fn remove(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
) -> Result<QueuedInput, Error> {
    let run_key = run.stored();
    let thread_key = thread.stored();
    let prompt: String = sqlx::query_scalar!(
        "SELECT prompt FROM runs
         WHERE id = ?1 AND thread = ?2 AND status = 'queued' AND kind = 'prompt'",
        run_key,
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?
    .ok_or(NotQueued)?;
    cancel_queued(db, &[run], "removed from queue").await?;
    prune_wait(db, thread).await?;
    if read_queue(db, thread).await?.is_empty() {
        set_held(db, thread, false).await?;
    }
    Ok(QueuedInput {
        run,
        prompt: super::from_json(&prompt)?,
    })
}

/// Cancels what `scope` covers and returns the runs to stop. Interrupting
/// the turn holds any queued user inputs; stopping everything releases them
/// by cancelling them.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    thread: ThreadId,
    scope: StopScope,
) -> Result<Cancellation, Error> {
    let cancellation = decide_cancel(
        queue(db, thread).await?,
        active_run_from(db, thread).await?,
        scope,
    );
    cancel_queued(db, &cancellation.queued, "cancelled before dispatch").await?;
    if let Some(active) = cancellation.active {
        request_stop(db, active).await?;
    }
    match scope {
        StopScope::Turn => {
            let waiting = !read_queue(db, thread).await?.is_empty();
            set_held(db, thread, waiting).await?;
        }
        StopScope::All => set_held(db, thread, false).await?,
        StopScope::Run { .. } => {}
    }
    prune_wait(db, thread).await?;
    Ok(cancellation)
}

/// The wait belongs to the thread while it has runnable queued work.
async fn prune_wait(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    let thread_key_14 = thread.stored();
    sqlx::query!(
        "UPDATE threads AS t SET capacity_group = NULL, capacity_position = NULL
         WHERE t.id = ?1 AND t.capacity_group IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM pending_runs WHERE thread = t.id
         )",
        thread_key_14,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn require_idle(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    if is_working(db, thread).await? {
        return Err(Busy.into());
    }
    Ok(())
}

pub(super) async fn has_history(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let thread_key_15 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1) != 0",
        thread_key_15,
    )
    .fetch_one(db)
    .await?
        != 0)
}

/// The group a queued run may occupy.
pub(super) enum Grant {
    Ungrouped,
    Grouped(String),
}

impl Grant {
    pub(super) fn group(&self) -> Option<&str> {
        match self {
            Self::Ungrouped => None,
            Self::Grouped(group) => Some(group),
        }
    }
}

impl Workspace {
    /// Resolve and record admission in the transaction that starts the run.
    /// Only the claimant's session is decoded.
    pub(super) async fn admit_run(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Option<Grant>, Error> {
        if self.quota_groups.is_empty() {
            return Ok(Some(Grant::Ungrouped));
        }
        let thread_key_16 = thread.stored();
        let row = sqlx::query!(
            "SELECT harness, session FROM threads WHERE id = ?1",
            thread_key_16,
        )
        .fetch_one(&mut *db)
        .await?;
        let (harness, session) = (row.harness, row.session);
        let Some(harness) = self.harnesses.get(&harness) else {
            return Ok(Some(Grant::Ungrouped));
        };
        let model = threads::session_model(thread, &session);
        let group = model
            .as_deref()
            .or(harness.model.as_deref())
            .and_then(|model| harness.quota_models.get(model))
            .or(harness.quota_group.as_ref());
        let Some(group) = group else {
            return Ok(Some(Grant::Ungrouped));
        };
        if self.quota_has_room(db, group).await?
            && next_waiter(db, group)
                .await?
                .is_none_or(|first| first == thread)
        {
            return Ok(Some(Grant::Grouped(group.clone())));
        }
        let thread_key_17 = thread.stored();
        let group_value = group;
        sqlx::query!(
            "UPDATE threads
             SET capacity_position = (
                 SELECT COALESCE(MAX(capacity_position), 0) + 1
                 FROM threads WHERE capacity_group = ?2
             ), capacity_group = ?2
             WHERE id = ?1 AND capacity_group IS NOT ?2",
            thread_key_17,
            group_value,
        )
        .execute(&mut *db)
        .await?;
        Ok(None)
    }

    /// Passes available capacity to the oldest remaining waiter after commit.
    pub(crate) async fn wake_quota(&self, tx: &mut Tx<'_>, group: &str) -> Result<(), Error> {
        if self.quota_groups.contains_key(group)
            && self.quota_has_room(tx, group).await?
            && let Some(next) = next_waiter(tx, group).await?
        {
            let supervisor = self.supervisor.clone();
            tx.after(move || super::supervisor::wake(&supervisor, next));
        }
        Ok(())
    }

    async fn quota_has_room(&self, db: &mut SqliteConnection, group: &str) -> Result<bool, Error> {
        let active: i64 = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM runs WHERE quota_group = ?1 AND status = 'running'",
            group,
        )
        .fetch_one(db)
        .await?;
        Ok(active < self.quota_groups[group])
    }
}

async fn next_waiter(db: &mut SqliteConnection, group: &str) -> Result<Option<ThreadId>, Error> {
    let id: Option<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM threads WHERE capacity_group = ?1
         ORDER BY capacity_position LIMIT 1",
        group,
    )
    .fetch_optional(db)
    .await?;
    match id {
        Some(id) => Ok(Some(ThreadId::from_stored(&id)?)),
        None => Ok(None),
    }
}

pub(crate) async fn waiting_group(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<String>, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT capacity_group FROM threads WHERE id = ?1",
        thread_key,
    )
    .fetch_optional(db)
    .await?
    .flatten())
}

/// The current waiters to wake after a slot release commits.
pub(super) async fn released(
    db: &mut SqliteConnection,
    run: RunId,
) -> Result<Vec<ThreadId>, Error> {
    let run_key = run.stored();
    let ids: Vec<Vec<u8>> = sqlx::query_scalar!(
        "SELECT t.id FROM runs AS r JOIN threads AS t ON t.capacity_group = r.quota_group
         WHERE r.id = ?1",
        run_key,
    )
    .fetch_all(db)
    .await?;
    ids.iter().map(|id| ThreadId::from_stored(id)).collect()
}

/// Ends a thread's wait after it started or lost its pending queue.
pub(super) async fn clear_wait(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    let thread_key_18 = thread.stored();
    sqlx::query!(
        "UPDATE threads SET capacity_group = NULL, capacity_position = NULL
         WHERE id = ?1 AND capacity_group IS NOT NULL",
        thread_key_18,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// What an idle worker does with its thread's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    Nothing,
    /// Take the queue's head.
    Start(RunId),
    /// End a run no worker is on: settling it failed. It holds the slot until
    /// then.
    Orphan(RunId),
}

/// Decide for a worker that is on no run itself.
#[must_use]
pub(super) const fn claim(active: Option<RunId>, next: Option<RunId>) -> Claim {
    match (active, next) {
        (Some(run), _) => Claim::Orphan(run),
        (None, Some(run)) => Claim::Start(run),
        (None, None) => Claim::Nothing,
    }
}

/// What stopping a thread, or one of its runs, does.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Cancellation {
    /// Queued inputs to cancel where they are.
    pub(super) queued: Vec<RunId>,
    /// The running run, for its worker to stop.
    pub(super) active: Option<RunId>,
}

/// What a stop of `scope` cancels: the running run, and queued runs only
/// when named or when stopping everything.
#[must_use]
pub(super) fn decide_cancel(
    mut queued: Vec<RunId>,
    active: Option<RunId>,
    scope: StopScope,
) -> Cancellation {
    match scope {
        StopScope::Turn => queued.clear(),
        StopScope::Run { run } => queued.retain(|&queued| queued == run),
        StopScope::All => {}
    }
    Cancellation {
        queued,
        active: active.filter(|&active| match scope {
            StopScope::Run { run } => run == active,
            StopScope::Turn | StopScope::All => true,
        }),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the thread is working; stop it first")]
pub(crate) struct Busy;

/// The input already started, ended, or is not a user's queued input.
#[derive(Debug, thiserror::Error)]
#[error("input is no longer queued")]
pub(crate) struct NotQueued;

/// A terminal status is required wherever the shell persists a run end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl From<EndStatus> for RunStatus {
    fn from(status: EndStatus) -> Self {
        match status {
            EndStatus::Completed => Self::Completed,
            EndStatus::Failed => Self::Failed,
            EndStatus::Cancelled => Self::Cancelled,
            EndStatus::Interrupted => Self::Interrupted,
        }
    }
}

/// How the harness ended a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnEnd {
    pub(super) answer: String,
    pub(super) stop: Stop,
    /// The harness's name for the reason; a continuation has none.
    pub(super) reason: Option<viz_protocol::StopReason>,
    pub(super) usage: Option<viz_protocol::TurnUsage>,
}

/// What the harness's stop reason means for the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Finished,
    Cancelled,
    Refused,
}

/// Why the shell may have ended the turn itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Signals {
    /// A steering input was waiting.
    pub(super) steered: bool,
}

/// A failed turn: the human-readable detail and the harness's structured
/// reason and certainty.
pub(super) struct RunError {
    pub(super) message: String,
    pub(super) failure: RunFailure,
}

/// Settle a run at the end of its turn. The shell's own reasons win over
/// whatever the harness made of them, except that a turn which finished before
/// steering reached it counts as finished. A user stop is not a signal: it is
/// durable state read inside the settlement transaction, so a stop and a turn
/// end cannot both be missed.
#[must_use]
pub(super) fn decide_settle(signals: Signals, turn: Result<TurnEnd, RunError>) -> Settlement {
    let TurnEnd {
        answer,
        stop,
        reason,
        usage,
    } = match turn {
        Ok(end) => end,
        Err(failure) => return Settlement::failed(failure.message, failure.failure),
    };
    let (status, error) = match stop {
        Stop::Cancelled if signals.steered => {
            let mut settlement = Settlement::stopped(
                EndStatus::Cancelled,
                viz_protocol::StopReason::Steered,
                None,
            );
            settlement.end.usage = usage;
            settlement.end.answer = Some(answer).filter(|answer| !answer.is_empty());
            return settlement;
        }
        Stop::Finished => (EndStatus::Completed, None),
        Stop::Cancelled => (EndStatus::Cancelled, None),
        Stop::Refused => {
            let mut settlement = Settlement::failed(
                "ACP runner refused the prompt".into(),
                RunFailure {
                    reason: RunFailureReason::Refused,
                    certainty: RunFailureCertainty::Completed,
                    retry_at: None,
                },
            );
            settlement.end.stop_reason = reason;
            settlement.end.answer = Some(answer);
            settlement.end.usage = usage;
            return settlement;
        }
    };
    Settlement {
        status,
        end: RunEnd {
            stop_reason: reason,
            answer: Some(answer),
            error,
            failure: None,
            usage,
        },
        late_outcome: None,
    }
}

/// A terminal state and the corresponding transcript entry.
#[derive(Debug, Clone)]
pub(super) struct Settlement {
    pub(super) status: EndStatus,
    pub(super) end: RunEnd,
    /// The harness outcome that lost to a stop, kept as evidence. It is not
    /// the run's outcome: the run was stopped, not answered.
    pub(super) late_outcome: Option<RunEnd>,
}

impl Settlement {
    /// Recover an in-flight run without resending the prompt.
    #[must_use]
    pub(super) fn interrupted() -> Self {
        Self {
            status: EndStatus::Interrupted,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::Interrupted),
                error: Some(
                    "server was interrupted during the ACP turn; the prompt was not resent".into(),
                ),
                failure: Some(RunFailure {
                    reason: RunFailureReason::HarnessLost,
                    certainty: RunFailureCertainty::PossiblyExecuted,
                    retry_at: None,
                }),
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// A turn that completed outside viz, with its answer.
    #[must_use]
    pub(super) const fn imported(answer: String) -> Self {
        Self {
            status: EndStatus::Completed,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::EndTurn),
                error: None,
                failure: None,
                answer: Some(answer),
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// End a run whose settlement could not be stored in time.
    #[must_use]
    pub(super) fn orphaned() -> Self {
        Self::failed(
            "the run's outcome could not be stored".into(),
            RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            },
        )
    }

    const fn failed(error: String, failure: RunFailure) -> Self {
        Self {
            status: EndStatus::Failed,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::Error),
                error: Some(error),
                failure: Some(failure),
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// End a running run whose settlement failed after its end entry could
    /// not be written.
    #[must_use]
    pub(super) const fn unrecorded(error: String) -> Self {
        Self::failed(
            error,
            RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            },
        )
    }

    /// End a run because a stop committed before its settlement, retaining
    /// the harness outcome that arrived too late as evidence.
    #[must_use]
    pub(super) fn stopped_by_user(late_outcome: Option<RunEnd>) -> Self {
        Self {
            late_outcome,
            ..Self::stopped(
                EndStatus::Cancelled,
                viz_protocol::StopReason::Cancelled,
                None,
            )
        }
    }

    fn stopped(status: EndStatus, reason: viz_protocol::StopReason, error: Option<&str>) -> Self {
        Self {
            status,
            end: RunEnd {
                stop_reason: Some(reason),
                error: error.map(str::to_owned),
                failure: None,
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }
}

/// Queued and running runs are the two unsettled states.
#[must_use]
pub(super) const fn is_open(status: RunStatus) -> bool {
    match status {
        RunStatus::Queued | RunStatus::Running => true,
        RunStatus::Completed
        | RunStatus::Failed
        | RunStatus::Cancelled
        | RunStatus::Interrupted => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_preserves_the_harness_answer_usage_and_stop_reason() {
        let usage = viz_protocol::TurnUsage {
            context: None,
            cost: None,
            tokens: None,
        };
        let settlement = decide_settle(
            Signals { steered: false },
            Ok(TurnEnd {
                answer: "I can't help with that.".into(),
                stop: Stop::Refused,
                reason: Some(viz_protocol::StopReason::Refusal),
                usage: Some(usage.clone()),
            }),
        );

        assert_eq!(settlement.status, EndStatus::Failed);
        assert_eq!(
            settlement.end.stop_reason,
            Some(viz_protocol::StopReason::Refusal)
        );
        assert_eq!(
            settlement.end.answer.as_deref(),
            Some("I can't help with that.")
        );
        assert_eq!(settlement.end.usage, Some(usage));
        let failure = settlement
            .end
            .failure
            .as_ref()
            .expect("a refusal has a structured failure");
        assert_eq!(failure.reason, RunFailureReason::Refused);
        assert_eq!(failure.certainty, RunFailureCertainty::Completed);
    }
}
