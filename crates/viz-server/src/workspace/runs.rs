//! Durable runs: steering input, the single running slot, and how runs end.
//!
//! A thread runs one attempt at a time and holds at most one pending user input
//! (`runs_one_pending_user_input`). User input runs before server-originated
//! runs (resumes). Quota admission happens before a claim, in memory; see
//! `capacity`.

use sqlx::SqliteConnection;
use viz_protocol::{
    Prompt, RunEnd, RunFailure, RunFailureCertainty, RunFailureReason, RunId, RunState, RunStatus,
    StopScope, ThreadId, ThreadStatus,
};

use super::{
    columns::UsageColumns,
    harnesses::Catalogs,
    prompts, requests,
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
    /// The agent continuing on its own after its turn ended.
    Unprompted,
}

impl Origin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Resume => "resume",
            Self::Unprompted => "unprompted",
        }
    }

    fn parse(value: &str) -> Result<Self, Error> {
        Ok(match value {
            "prompt" => Self::Prompt,
            "resume" => Self::Resume,
            "unprompted" => Self::Unprompted,
            _ => return Err(Error::corrupt(format_args!("unknown run kind {value}"))),
        })
    }

    const fn wire(self) -> RunKind {
        match self {
            Self::Prompt | Self::Resume => RunKind::Prompt,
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

pub(super) async fn read_status(
    db: &mut SqliteConnection,
    thread: ThreadId,
    setup_failed: bool,
) -> Result<ThreadStatus, Error> {
    let working = is_working(db, thread).await?;
    let activity = if working {
        threads::RunActivity::Active
    } else {
        let thread_key = thread.stored();
        let status: Option<String> = sqlx::query_scalar!(
            "SELECT status FROM runs WHERE thread = ?1 AND end_entry IS NOT NULL
             ORDER BY end_entry DESC LIMIT 1",
            thread_key,
        )
        .fetch_optional(db)
        .await?;
        let last = status.as_deref().map(decode_status).transpose()?;
        threads::RunActivity::Idle { last_end: last }
    };
    Ok(threads::status(activity, setup_failed))
}

/// Whether a run is queued or running.
pub(crate) async fn is_working(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
             SELECT 1 FROM runs WHERE thread = ?1 AND status IN ('queued', 'running')
         ) != 0",
        thread_key,
    )
    .fetch_one(db)
    .await?
        != 0)
}

#[derive(Debug, sqlx::FromRow)]
struct RunRow {
    id: Vec<u8>,
    kind: String,
    status: String,
    answer: Option<String>,
    error: Option<String>,
    usage_context_used: Option<i64>,
    usage_context_size: Option<i64>,
    usage_cost_currency: Option<String>,
    usage_cost_amount: Option<f64>,
    usage_total_tokens: Option<i64>,
    usage_input_tokens: Option<i64>,
    usage_output_tokens: Option<i64>,
    usage_thought_tokens: Option<i64>,
    usage_cached_read_tokens: Option<i64>,
    usage_cached_write_tokens: Option<i64>,
    failure_reason: Option<String>,
    failure_certainty: Option<String>,
    retry_at: Option<i64>,
}

impl RunRow {
    fn into_run(self, thread: ThreadId) -> Result<Run, Error> {
        let usage = UsageColumns {
            context_used: self.usage_context_used,
            context_size: self.usage_context_size,
            cost_currency: self.usage_cost_currency,
            cost_amount: self.usage_cost_amount,
            total_tokens: self.usage_total_tokens,
            input_tokens: self.usage_input_tokens,
            output_tokens: self.usage_output_tokens,
            thought_tokens: self.usage_thought_tokens,
            cached_read_tokens: self.usage_cached_read_tokens,
            cached_write_tokens: self.usage_cached_write_tokens,
        };
        Ok(Run {
            id: RunId::from_stored(&self.id)?,
            thread,
            kind: Origin::parse(&self.kind)?.wire(),
            state: run_state(decode_status(&self.status)?, self.answer, self.error),
            usage: usage.into_usage()?,
            failure: decode_failure(self.failure_reason, self.failure_certainty, self.retry_at)?,
        })
    }
}

/// The thread's newest run, or `None` before its first.
///
/// # Errors
/// [`Error::NoThread`] when `thread` does not exist.
pub(crate) async fn latest_run(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<Run>, Error> {
    threads::require_thread(db, thread).await?;
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        RunRow,
        "SELECT id, kind, status, answer, error, usage_context_used, usage_context_size,
                usage_cost_currency, usage_cost_amount, usage_total_tokens, usage_input_tokens,
                usage_output_tokens, usage_thought_tokens, usage_cached_read_tokens,
                usage_cached_write_tokens, failure_reason, failure_certainty, retry_at
         FROM runs WHERE thread = ?1
         ORDER BY id DESC LIMIT 1",
        thread_key,
    )
    .fetch_optional(db)
    .await?;
    row.map(|row| row.into_run(thread)).transpose()
}

/// Run `run` of `thread`.
///
/// # Errors
/// [`Error::NoRun`] when `thread` has no run `run`, including when `run`
/// belongs to another thread.
pub(crate) async fn require_run(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
) -> Result<Run, Error> {
    let thread_key = thread.stored();
    let run_key = run.stored();
    let row = sqlx::query_as!(
        RunRow,
        "SELECT id, kind, status, answer, error, usage_context_used, usage_context_size,
                usage_cost_currency, usage_cost_amount, usage_total_tokens, usage_input_tokens,
                usage_output_tokens, usage_thought_tokens, usage_cached_read_tokens,
                usage_cached_write_tokens, failure_reason, failure_certainty, retry_at
         FROM runs WHERE thread = ?1 AND id = ?2",
        thread_key,
        run_key,
    )
    .fetch_optional(db)
    .await?;
    row.ok_or(Error::NoRun { thread, run })?.into_run(thread)
}

/// A run to queue.
#[derive(Clone, Copy)]
pub(super) struct NewRun<'a> {
    pub(super) prompt: &'a Prompt,
    pub(super) origin: Origin,
    pub(super) steers: Option<RunId>,
    /// The interrupted prompt run a resume retries first.
    pub(super) retries: Option<RunId>,
}

impl<'a> NewRun<'a> {
    pub(super) const fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            origin: Origin::Prompt,
            steers: None,
            retries: None,
        }
    }
}

/// Records user input on `thread`: appends to its single pending user input
/// if one is already waiting, otherwise inserts a new queued prompt run.
pub(super) async fn enqueue_user_input(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
    steers: Option<RunId>,
) -> Result<RunId, Error> {
    let thread_key = thread.stored();
    let pending = sqlx::query!(
        "SELECT id, prompt_text FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = pending else {
        return enqueue(
            db,
            thread,
            NewRun {
                steers,
                ..NewRun::new(prompt)
            },
        )
        .await;
    };
    let id = RunId::from_stored(&row.id)?;
    let queued = prompts::run_prompt(db, id, row.prompt_text).await?;
    let merged = queued.joined(prompt).ok_or_else(|| {
        Error::invalid(
            "this input would change the pending prompt's references; send it after the pending prompt starts",
        )
    })?;
    super::blobs::validate_prompt(db, &merged).await?;
    let steers_key = steers.map(StoredId::stored);
    sqlx::query!(
        "UPDATE runs SET prompt_text = ?2, steers = COALESCE(steers, ?3) WHERE id = ?1",
        row.id,
        merged.text,
        steers_key,
    )
    .execute(&mut *db)
    .await?;
    prompts::save_run_refs(db, id, &merged).await?;
    record_input_activity(db, thread, &merged, Origin::Prompt).await?;
    Ok(id)
}

pub(super) async fn enqueue(
    db: &mut SqliteConnection,
    thread: ThreadId,
    new: NewRun<'_>,
) -> Result<RunId, Error> {
    let id = RunId::new();
    let id_key = id.stored();
    let thread_key = thread.stored();
    let origin_text = new.origin.as_str();
    let steers_key = new.steers.map(StoredId::stored);
    let retries_key = new.retries.map(StoredId::stored);
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt_text, steers, retries)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
        id_key,
        thread_key,
        origin_text,
        new.prompt.text,
        steers_key,
        retries_key,
    )
    .execute(&mut *db)
    .await?;
    prompts::save_run_refs(db, id, new.prompt).await?;
    record_input_activity(db, thread, new.prompt, new.origin).await?;
    Ok(id)
}

async fn record_input_activity(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
    origin: Origin,
) -> Result<(), Error> {
    let record = StoredThread::require(db, thread).await?;
    let title = threads::enqueue(record.title, &prompt.display_text());
    threads::set_title(db, thread, &title).await?;
    if origin == Origin::Prompt {
        threads::touch(db, thread, threads::on_input).await?;
        let thread_key = thread.stored();
        sqlx::query!(
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            thread_key,
        )
        .execute(&mut *db)
        .await?;
    } else {
        threads::touch(db, thread, threads::on_agent_activity).await?;
    }
    Ok(())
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

/// The user's dispatched prompts and their answers, newest first, until
/// together they exceed `budget` bytes. Rows stream from SQLite, so a long
/// history is never loaded whole. A prompt never sent to the harness (still
/// queued, or cancelled before it started) is not part of the session being
/// handed off; resumes and task results are the server's and left out.
pub(super) async fn handoff_turns(
    db: &mut SqliteConnection,
    thread: ThreadId,
    budget: usize,
) -> Result<Vec<ReplayPrompt>, Error> {
    let thread_key = thread.stored();
    let mut turns = Vec::new();
    let mut size = 0;
    let mut before: Option<Vec<u8>> = None;
    while size <= budget {
        let row = sqlx::query_as!(
            ReplayRow,
            "SELECT id, prompt_text, answer FROM runs
             WHERE thread = ?1 AND kind = 'prompt' AND prompt_entry IS NOT NULL
               AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
               AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT 1",
            thread_key,
            before,
        )
        .fetch_optional(&mut *db)
        .await?;
        let Some(row) = row else {
            break;
        };
        before = Some(row.id.clone());
        let turn = row.into_turn(db).await?;
        size += turn.prompt.len() + turn.answer.len();
        turns.push(turn);
    }
    Ok(turns)
}

/// The text of the thread's latest prompt, sent or not.
pub(super) async fn latest_prompt(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<String>, Error> {
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        ReplayRow,
        "SELECT id, prompt_text, answer FROM runs WHERE thread = ?1 AND kind = 'prompt'
         ORDER BY id DESC LIMIT 1",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    match row {
        Some(row) => Ok(Some(row.into_turn(db).await?.prompt)),
        None => Ok(None),
    }
}

#[derive(sqlx::FromRow)]
struct ReplayRow {
    id: Vec<u8>,
    prompt_text: String,
    answer: Option<String>,
}

impl ReplayRow {
    async fn into_turn(self, db: &mut SqliteConnection) -> Result<ReplayPrompt, Error> {
        let prompt =
            prompts::run_prompt(db, RunId::from_stored(&self.id)?, self.prompt_text).await?;
        Ok(ReplayPrompt {
            prompt: prompt.display_text(),
            answer: self.answer.unwrap_or_default(),
        })
    }
}

pub(super) struct Claimed {
    pub(super) id: RunId,
    pub(super) entry: EntryId,
    pub(super) prompt: Prompt,
    pub(super) retry: Option<Retried>,
}

/// An interrupted prompt run that a resume sends again first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Retried {
    pub(super) run: RunId,
    /// The interrupted turn's prompt entry, its idempotency key.
    pub(super) entry: EntryId,
    pub(super) prompt: Prompt,
}

/// The run at the head of a thread's queue, and the entry it starts with.
pub(super) struct Head {
    id: RunId,
    prompt: Prompt,
    /// The entry to append when it starts, if it has none yet.
    start: Option<NewEntry>,
    retry: Option<Retried>,
}

/// The prompt run `run` retries, if it started before it was interrupted.
async fn retried(
    db: &mut SqliteConnection,
    run: Option<Vec<u8>>,
) -> Result<Option<Retried>, Error> {
    let Some(run) = run.as_deref().map(RunId::from_stored).transpose()? else {
        return Ok(None);
    };
    let run_key = run.stored();
    let row = sqlx::query!(
        "SELECT prompt_text, prompt_entry FROM runs WHERE id = ?1",
        run_key,
    )
    .fetch_one(&mut *db)
    .await?;
    let Some(entry) = row
        .prompt_entry
        .as_deref()
        .map(EntryId::from_stored)
        .transpose()?
    else {
        return Ok(None);
    };
    Ok(Some(Retried {
        run,
        entry,
        prompt: prompts::run_prompt(db, run, row.prompt_text).await?,
    }))
}

/// What an idle worker should do: the next runnable queued run, or an orphaned
/// running run to settle.
pub(super) async fn next(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(Claim, Option<Head>), Error> {
    let active = active_run(db, thread).await?;
    let thread_key = thread.stored();
    let head = sqlx::query!(
        "SELECT id, kind, prompt_text, prompt_entry, retries
         FROM runs
         WHERE thread = ?1 AND status = 'queued'
         ORDER BY kind <> 'prompt', id LIMIT 1",
        thread_key,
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
            let prompt =
                prompts::run_prompt(db, RunId::from_stored(&row.id)?, row.prompt_text).await?;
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
                retry: retried(db, row.retries).await?,
            })
        }
    };
    Ok((claim, head))
}

impl Head {
    pub(super) const fn start_entry(&self) -> Option<&NewEntry> {
        self.start.as_ref()
    }

    /// Starts this run, if it still heads an idle thread's pending work with
    /// the same prompt that was staged. If another send appended to the prompt
    /// while staging ran, returns `None` so the worker re-stages and claims
    /// the merged prompt.
    pub(super) async fn start(
        self,
        db: &mut SqliteConnection,
        thread: ThreadId,
        staged: Option<&PreparedEntry>,
    ) -> Result<Option<Claimed>, Error> {
        let (claim, head) = next(db, thread).await?;
        let Some(current) = head else {
            return Ok(None);
        };
        if claim != Claim::Start(self.id) || current.prompt != self.prompt {
            return Ok(None);
        }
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
        let id_key = self.id.stored();
        let entry_key = entry.stored();
        sqlx::query!(
            "UPDATE runs SET status = 'running', prompt_entry = ?2 WHERE id = ?1",
            id_key,
            entry_key,
        )
        .execute(&mut *db)
        .await?;
        Ok(Some(Claimed {
            id: self.id,
            entry,
            prompt: self.prompt,
            retry: self.retry,
        }))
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
    let run_key = run.stored();
    let thread_key = thread.stored();
    let entry_key = entry.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt_text, prompt_entry)
         VALUES (?1, ?2, 'unprompted', 'running', '', ?3)",
        run_key,
        thread_key,
        entry_key,
    )
    .execute(&mut *db)
    .await?;
    threads::touch(db, thread, threads::on_agent_activity).await?;
    Ok((run, entry))
}

pub(super) async fn has_queue(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1 AND status = 'queued') != 0",
        thread_key,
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

pub(super) fn decode_failure(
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
    let run_key = run.stored();
    let now_value = super::now();
    sqlx::query!(
        "UPDATE runs SET stop_requested_at = ?2 WHERE id = ?1 AND status = 'running'",
        run_key,
        now_value,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Whether a stop intent committed before this transaction.
pub(super) async fn stop_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let run_key = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
             SELECT 1 FROM runs WHERE id = ?1 AND stop_requested_at IS NOT NULL
         )",
        run_key,
    )
    .fetch_one(&mut *db)
    .await?
        != 0)
}

pub(super) async fn steer_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let run_key = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE steers = ?1) != 0",
        run_key,
    )
    .fetch_one(db)
    .await?
        != 0)
}

/// The final transcript batch that settles with a turn.
pub(super) struct SettlementBatch<'a> {
    pub(super) session: &'a str,
    pub(super) publications: &'a [Publication],
    pub(super) snapshot: Option<SessionSnapshot>,
    /// What pending configuration in the snapshot projects against.
    pub(super) catalog: &'a Catalogs,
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
    let relist = match batch.snapshot {
        Some(snapshot) => persist_snapshot(db, thread, snapshot, None, batch.catalog).await?,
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
/// that outcome is retained in `run_late_outcomes` and its final transcript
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
    let usage = UsageColumns::of(end.usage.as_ref())?;
    let failure_reason = failure.map(|failure| failure_name(failure.reason));
    let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
    let retry_at = failure.and_then(|failure| failure.retry_at);
    sqlx::query!(
        "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5,
         usage_context_used = ?6, usage_context_size = ?7, usage_cost_currency = ?8,
         usage_cost_amount = ?9, usage_total_tokens = ?10, usage_input_tokens = ?11,
         usage_output_tokens = ?12, usage_thought_tokens = ?13, usage_cached_read_tokens = ?14,
         usage_cached_write_tokens = ?15, failure_reason = ?16, failure_certainty = ?17,
         retry_at = ?18
         WHERE id = ?1",
        run_key,
        ended_status,
        answer_value,
        error_value,
        entry_key,
        usage.context_used,
        usage.context_size,
        usage.cost_currency,
        usage.cost_amount,
        usage.total_tokens,
        usage.input_tokens,
        usage.output_tokens,
        usage.thought_tokens,
        usage.cached_read_tokens,
        usage.cached_write_tokens,
        failure_reason,
        failure_certainty,
        retry_at,
    )
    .execute(&mut *db)
    .await?;
    if let Some(late) = &late_outcome {
        save_late_outcome(db, run, late).await?;
    }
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
    let run_key = run.stored();
    let ended_status = encode_status(ended);
    let error_value = error;
    let failure_reason = failure.map(|failure| failure_name(failure.reason));
    let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
    let retry_at = failure.and_then(|failure| failure.retry_at);
    let changed = sqlx::query!(
        "UPDATE runs SET status = ?2, answer = NULL, error = ?3, end_entry = NULL,
         usage_context_used = NULL, usage_context_size = NULL, usage_cost_currency = NULL,
         usage_cost_amount = NULL, usage_total_tokens = NULL, usage_input_tokens = NULL,
         usage_output_tokens = NULL, usage_thought_tokens = NULL,
         usage_cached_read_tokens = NULL, usage_cached_write_tokens = NULL,
         failure_reason = ?4, failure_certainty = ?5, retry_at = ?6
         WHERE id = ?1 AND status = 'running'",
        run_key,
        ended_status,
        error_value,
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

/// Keeps the harness outcome that lost to a stop as evidence for `run`.
async fn save_late_outcome(
    db: &mut SqliteConnection,
    run: RunId,
    late: &RunEnd,
) -> Result<(), Error> {
    let run_key = run.stored();
    let stop_reason = late
        .stop_reason
        .as_ref()
        .map(viz_protocol::StopReason::as_str);
    let failure = late.failure.as_ref();
    let failure_reason = failure.map(|failure| failure_name(failure.reason));
    let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
    let retry_at = failure.and_then(|failure| failure.retry_at);
    let usage = UsageColumns::of(late.usage.as_ref())?;
    sqlx::query!(
        "INSERT INTO run_late_outcomes (run, stop_reason, answer, error, failure_reason,
            failure_certainty, retry_at, usage_context_used, usage_context_size,
            usage_cost_currency, usage_cost_amount, usage_total_tokens, usage_input_tokens,
            usage_output_tokens, usage_thought_tokens, usage_cached_read_tokens,
            usage_cached_write_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        run_key,
        stop_reason,
        late.answer,
        late.error,
        failure_reason,
        failure_certainty,
        retry_at,
        usage.context_used,
        usage.context_size,
        usage.cost_currency,
        usage.cost_amount,
        usage.total_tokens,
        usage.input_tokens,
        usage.output_tokens,
        usage.thought_tokens,
        usage.cached_read_tokens,
        usage.cached_write_tokens,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Settles the runs a stopped daemon left running and queues a continuation
/// for each one the user had not stopped, so work in progress resumes on its
/// own once the daemon is back. The harness reloads its saved session and is
/// asked to continue; questions it was waiting on are withdrawn, and it asks
/// again if it still needs them.
pub(super) async fn recover(db: &mut SqliteConnection) -> Result<(), Error> {
    requests::withdraw_pending(db, None, viz_protocol::Withdrawal::Restarted).await?;
    // The work died with the harness processes that owned it.
    sqlx::query!("DELETE FROM thread_work")
        .execute(&mut *db)
        .await?;
    let running = sqlx::query!(
        "SELECT id, thread, kind, retries, stop_requested_at IS NOT NULL AS stopped
         FROM runs WHERE status = 'running'",
    )
    .fetch_all(&mut *db)
    .await?;
    let resume = Prompt::new(RESUME_PROMPT);
    for row in running {
        let run = RunId::from_stored(&row.id)?;
        let thread = ThreadId::from_stored(&row.thread)?;
        settle_simple(db, thread, run, Settlement::interrupted(), false).await?;
        // A prompt may not have reached the harness; a resume that was
        // itself retrying one keeps retrying it.
        let retries = match Origin::parse(&row.kind)? {
            Origin::Prompt => Some(run),
            Origin::Resume => row.retries.as_deref().map(RunId::from_stored).transpose()?,
            Origin::Unprompted => None,
        };
        if row.stopped == 0 {
            enqueue(
                db,
                thread,
                NewRun {
                    origin: Origin::Resume,
                    retries,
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

/// The threads with open work, in the order their oldest open run was queued.
pub(super) async fn queued_threads(db: &mut SqliteConnection) -> Result<Vec<ThreadId>, Error> {
    let threads: Vec<Vec<u8>> = sqlx::query_scalar!(
        r#"SELECT thread AS "thread!" FROM runs
           WHERE status IN ('queued', 'running')
           GROUP BY thread ORDER BY MIN(id)"#
    )
    .fetch_all(db)
    .await?;
    threads
        .iter()
        .map(|thread| ThreadId::from_stored(thread))
        .collect()
}

/// Cancels what `scope` covers and returns the running attempt (if any) and
/// any pending user prompt cancelled by the stop so the caller can move it
/// into the thread's draft in the same transaction.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    thread: ThreadId,
    scope: StopScope,
) -> Result<Cancellation, Error> {
    let active = active_run_from(db, thread).await?;
    match scope {
        StopScope::Turn | StopScope::All => {
            let thread_key = thread.stored();
            let pending = sqlx::query!(
                "SELECT id, prompt_text FROM runs
                 WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'",
                thread_key,
            )
            .fetch_optional(&mut *db)
            .await?;
            let returned_prompt = match pending {
                Some(row) => {
                    let run = RunId::from_stored(&row.id)?;
                    Some(prompts::run_prompt(db, run, row.prompt_text).await?)
                }
                None => None,
            };
            sqlx::query!(
                "UPDATE runs SET status = 'cancelled', error = 'cancelled before dispatch'
                 WHERE thread = ?1 AND status = 'queued'",
                thread_key,
            )
            .execute(&mut *db)
            .await?;
            if let Some(active) = active {
                request_stop(db, active).await?;
            }
            Ok(Cancellation {
                active,
                returned_prompt,
            })
        }
        StopScope::Run { run } => {
            if active == Some(run) {
                request_stop(db, run).await?;
                return Ok(Cancellation {
                    active: Some(run),
                    returned_prompt: None,
                });
            }
            let run_key = run.stored();
            let thread_key = thread.stored();
            sqlx::query!(
                "UPDATE runs SET status = 'cancelled', error = 'cancelled before dispatch'
                 WHERE id = ?1 AND thread = ?2 AND status = 'queued'",
                run_key,
                thread_key,
            )
            .execute(&mut *db)
            .await?;
            Ok(Cancellation {
                active: None,
                returned_prompt: None,
            })
        }
    }
}

pub(super) async fn require_idle(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    if is_working(db, thread).await? {
        return Err(Busy.into());
    }
    Ok(())
}

/// Whether the harness session holds earlier turns of the thread: a run was
/// sent to it and has ended. Runs still queued, or cancelled before they
/// started, were never sent; the run being sent now is not an earlier turn.
pub(super) async fn has_history(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
            SELECT 1 FROM runs
            WHERE thread = ?1 AND prompt_entry IS NOT NULL
              AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
         ) != 0",
        thread_key,
    )
    .fetch_one(db)
    .await?
        != 0)
}

/// What an idle worker does with its thread's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    Nothing,
    /// Take the next pending run.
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

/// What stopping a thread, or one of its runs, touched.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Cancellation {
    /// The running run, if one was marked for stop.
    pub(super) active: Option<RunId>,
    /// The pending user input cancelled by the stop, to move into the thread
    /// draft.
    pub(super) returned_prompt: Option<Prompt>,
}

#[derive(Debug, thiserror::Error)]
#[error("the thread is working; stop it first")]
pub(crate) struct Busy;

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

/// Clones settled runs (and their prompt references) from `source` into `dest`,
/// remapping `prompt_entry` and `end_entry` through `entry_map`.
pub(in crate::workspace) async fn clone_settled_runs(
    db: &mut SqliteConnection,
    source: ThreadId,
    dest: ThreadId,
    entry_map: &std::collections::HashMap<EntryId, EntryId>,
) -> Result<(), Error> {
    let source_key = source.stored();
    let dest_key = dest.stored();
    let rows = sqlx::query!(
        "SELECT id, kind, status, prompt_text, prompt_entry, end_entry, answer, error,
                usage_context_used, usage_context_size, usage_cost_currency, usage_cost_amount,
                usage_total_tokens, usage_input_tokens, usage_output_tokens, usage_thought_tokens,
                usage_cached_read_tokens, usage_cached_write_tokens, failure_reason,
                failure_certainty, retry_at, stop_requested_at
         FROM runs
         WHERE thread = ?1 AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
         ORDER BY id ASC",
        source_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let new_run_key = RunId::new().stored();
        let prompt_entry = remap_entry(row.prompt_entry.as_deref(), entry_map)?;
        let end_entry = remap_entry(row.end_entry.as_deref(), entry_map)?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, status, prompt_text, prompt_entry, end_entry,
                answer, error, usage_context_used, usage_context_size, usage_cost_currency,
                usage_cost_amount, usage_total_tokens, usage_input_tokens, usage_output_tokens,
                usage_thought_tokens, usage_cached_read_tokens, usage_cached_write_tokens,
                failure_reason, failure_certainty, retry_at, stop_requested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23)",
            new_run_key,
            dest_key,
            row.kind,
            row.status,
            row.prompt_text,
            prompt_entry,
            end_entry,
            row.answer,
            row.error,
            row.usage_context_used,
            row.usage_context_size,
            row.usage_cost_currency,
            row.usage_cost_amount,
            row.usage_total_tokens,
            row.usage_input_tokens,
            row.usage_output_tokens,
            row.usage_thought_tokens,
            row.usage_cached_read_tokens,
            row.usage_cached_write_tokens,
            row.failure_reason,
            row.failure_certainty,
            row.retry_at,
            row.stop_requested_at,
        )
        .execute(&mut *db)
        .await?;
        clone_run_prompt_refs(db, &row.id, &new_run_key).await?;
    }
    Ok(())
}

fn remap_entry(
    stored: Option<&[u8]>,
    entry_map: &std::collections::HashMap<EntryId, EntryId>,
) -> Result<Option<Vec<u8>>, Error> {
    Ok(stored
        .map(EntryId::from_stored)
        .transpose()?
        .and_then(|old| entry_map.get(&old).copied())
        .map(StoredId::stored))
}

async fn clone_run_prompt_refs(
    db: &mut SqliteConnection,
    source_run: &[u8],
    dest_run: &[u8],
) -> Result<(), Error> {
    sqlx::query!(
        "INSERT INTO run_prompt_refs (run, position, kind, path, directory, blob_id, name,
            mime, uri, title, thread, harness, model, thinking)
         SELECT ?2, position, kind, path, directory, blob_id, name, mime, uri, title, thread,
            harness, model, thinking
         FROM run_prompt_refs
         WHERE run = ?1",
        source_run,
        dest_run,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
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
