//! Durable runs: a thread's queue, its single running slot, and how runs end.
//!
//! A run's kind says who queued it. User inputs run before the server's own
//! runs (task results and resumes), each group in the order queued.

use std::collections::HashSet;

use sqlx::SqliteConnection;
use viz_protocol::{
    Prompt, QueuePage, QueuedInput, QueuedInputSummary, RunEnd, RunFailure, RunFailureCertainty,
    RunFailureReason, RunId, RunState, StopScope, ThreadId, ThreadStatus, limits,
};

use super::{
    Workspace,
    attachments::ExtractedMedia,
    requests,
    sessions::persist_snapshot,
    store::{self, StoredThread},
    transcript,
    transcript::{PreparedEntry, Publication},
};
use crate::{
    acp::SessionSnapshot,
    error::Error,
    wire::{EntryId, NewEntry, Run, RunKind, RunStatus},
    workspace::{
        StoredId,
        decisions::{
            lifecycle,
            runs::{self as decisions, Claim, Settlement},
            titles,
        },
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
            .read(async move |db| queued_inputs(db, thread, after, limit).await)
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

/// Whether the thread's queued user inputs are held by an interrupt.
pub(super) async fn is_held(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let held: Option<i64> = sqlx::query_scalar("SELECT queue_held FROM threads WHERE id = ?1")
        .bind(thread.stored())
        .fetch_optional(db)
        .await?;
    Ok(held.is_some_and(|held| held != 0))
}

async fn set_held(db: &mut SqliteConnection, thread: ThreadId, held: bool) -> Result<(), Error> {
    let __sqlx_arg65_0 = thread.stored();
    let __sqlx_arg65_1 = held;
    sqlx::query!(
        "UPDATE threads SET queue_held = ?2 WHERE id = ?1",
        __sqlx_arg65_0,
        __sqlx_arg65_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Releases a held queue so its inputs run as they are. Idempotent: releasing
/// a queue that is not held does nothing.
pub(super) async fn release(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    store::require_thread(db, thread).await?;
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
    let __sqlx_arg66_0 = thread.stored();
    let held = sqlx::query!(
        "SELECT id, prompt FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt' ORDER BY id",
        __sqlx_arg66_0,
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
        .map(|prompt| store::from_json(&prompt))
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
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM runs WHERE thread = ?1 AND end_entry IS NOT NULL
             ORDER BY end_entry DESC LIMIT 1",
        )
        .bind(thread.stored())
        .fetch_optional(db)
        .await?;
        status.as_deref().map(decode_status).transpose()?
    };
    Ok(crate::workspace::decisions::threads::status(
        working,
        setup_failed,
        last,
    ))
}

/// Whether a run is queued or running.
pub(super) async fn is_working(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let __sqlx_arg67_0 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM pending_runs WHERE thread = ?1) != 0",
        __sqlx_arg67_0,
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
    let __sqlx_arg68_0 = thread.stored();
    let __sqlx_arg68_1 = after.map(StoredId::stored);
    let __sqlx_arg68_2 = limit;
    let rows = sqlx::query!(
        "SELECT id, prompt FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
        __sqlx_arg68_0,
        __sqlx_arg68_1,
        __sqlx_arg68_2,
    )
    .fetch_all(db)
    .await?;
    let mut inputs = Vec::with_capacity(rows.len());
    for row in rows {
        inputs.push(QueuedInput {
            run: RunId::from_stored(&row.id)?,
            prompt: store::from_json(&row.prompt)?,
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
        store::require_thread(db, thread).await?;
    }
    let __sqlx_arg69_0 = thread.stored();
    let __sqlx_arg69_1 = run.map(StoredId::stored);
    let row = sqlx::query_as!(
        RunRow,
        "SELECT id, kind, status, answer, error, usage, failure_reason, failure_certainty,
                retry_at
         FROM runs WHERE thread = ?1 AND (?2 IS NULL OR id = ?2)
         ORDER BY id DESC LIMIT 1",
        __sqlx_arg69_0,
        __sqlx_arg69_1,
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
    let __sqlx_arg70_0 = id.stored();
    let __sqlx_arg70_1 = thread.stored();
    let __sqlx_arg70_2 = new.origin.as_str();
    let __sqlx_arg70_3 = store::json(new.prompt)?;
    let __sqlx_arg70_4 = new.existing_entry.map(StoredId::stored);
    let __sqlx_arg70_5 = new.steers.map(StoredId::stored);
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry, steers)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
        __sqlx_arg70_0,
        __sqlx_arg70_1,
        __sqlx_arg70_2,
        __sqlx_arg70_3,
        __sqlx_arg70_4,
        __sqlx_arg70_5,
    )
    .execute(&mut *db)
    .await?;
    let record = StoredThread::require(db, thread).await?;
    let title = titles::enqueue(record.title, &new.prompt.display_text());
    store::set_title(db, thread, &title).await?;
    if new.origin == Origin::Prompt {
        store::touch(db, thread, lifecycle::on_input).await?;
        let __sqlx_arg71_0 = thread.stored();
        sqlx::query!(
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            __sqlx_arg71_0,
        )
        .execute(&mut *db)
        .await?;
    } else {
        store::touch(db, thread, lifecycle::on_agent_activity).await?;
    }
    Ok(id)
}

pub(crate) async fn active_run_from(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<RunId>, Error> {
    store::require_thread(db, thread).await?;
    active_run(db, thread).await
}

async fn active_run(db: &mut SqliteConnection, thread: ThreadId) -> Result<Option<RunId>, Error> {
    let id: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT id FROM runs WHERE thread = ?1 AND status = 'running'")
            .bind(thread.stored())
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
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM runs WHERE id = ?1 AND thread = ?2")
            .bind(run.stored())
            .bind(thread.stored())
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
        let __sqlx_arg72_0 = thread.stored();
        sqlx::query_as!(
            ReplayRow,
            "SELECT prompt, answer FROM runs
             WHERE thread = ?1 AND kind = 'prompt'
               AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
             ORDER BY id DESC",
            __sqlx_arg72_0,
        )
        .fetch_all(&mut *db)
        .await?
    } else {
        let __sqlx_arg73_0 = thread.stored();
        sqlx::query_as!(
            ReplayRow,
            "SELECT prompt, answer FROM runs WHERE thread = ?1 AND kind = 'prompt'
             ORDER BY id DESC LIMIT 1",
            __sqlx_arg73_0,
        )
        .fetch_all(&mut *db)
        .await?
    };
    rows.into_iter()
        .map(|row| {
            Ok(ReplayPrompt {
                prompt: store::from_json::<Prompt>(&row.prompt)?.display_text(),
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
    let __sqlx_arg74_0 = thread.stored();
    let head = sqlx::query!(
        "SELECT r.id, r.kind, r.prompt, r.prompt_entry
         FROM runs AS r
         WHERE r.thread = ?1 AND r.status = 'queued'
           AND r.thread IN (SELECT thread FROM pending_runs)
         ORDER BY r.kind <> 'prompt', r.id LIMIT 1",
        __sqlx_arg74_0,
    )
    .fetch_optional(&mut *db)
    .await?;
    let head_id = head
        .as_ref()
        .map(|row| RunId::from_stored(&row.id))
        .transpose()?;
    let claim = decisions::claim(active, head_id);
    let head = match head {
        None => None,
        Some(row) => {
            let prompt: Prompt = store::from_json(&row.prompt)?;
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
    ) -> Result<Option<(Claimed, super::admission::Grant)>, Error> {
        let (claim, head) = next(db, thread).await?;
        if claim != Claim::Start(self.id)
            || head.is_none()
            || super::git::thread_checkout_removing(db, thread).await?
        {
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
                let entry: Option<Vec<u8>> =
                    sqlx::query_scalar("SELECT prompt_entry FROM runs WHERE id = ?1")
                        .bind(self.id.stored())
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
        let __sqlx_arg75_0 = self.id.stored();
        let __sqlx_arg75_1 = entry.stored();
        let __sqlx_arg75_2 = grant.group();
        sqlx::query!(
            "UPDATE runs SET status = 'running', prompt_entry = ?2, quota_group = ?3
             WHERE id = ?1",
            __sqlx_arg75_0,
            __sqlx_arg75_1,
            __sqlx_arg75_2,
        )
        .execute(&mut *db)
        .await?;
        super::admission::clear_wait(db, thread).await?;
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
    let __sqlx_arg76_0 = run.stored();
    let __sqlx_arg76_1 = thread.stored();
    let __sqlx_arg76_2 = store::json(&Prompt::default())?;
    let __sqlx_arg76_3 = entry.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'unprompted', 'running', ?3, ?4)",
        __sqlx_arg76_0,
        __sqlx_arg76_1,
        __sqlx_arg76_2,
        __sqlx_arg76_3,
    )
    .execute(&mut *db)
    .await?;
    store::touch(db, thread, lifecycle::on_agent_activity).await?;
    Ok((run, entry))
}

/// Records a run that already finished elsewhere, such as a turn imported
/// from a harness's saved history, through the same settlement as a live run.
/// It counts as seen: nobody was waiting for it.
pub(super) async fn record_finished(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
    prompt_entry: EntryId,
    settlement: Settlement,
    prepared: &PreparedEntry,
) -> Result<RunId, Error> {
    let run = RunId::new();
    let __sqlx_arg77_0 = run.stored();
    let __sqlx_arg77_1 = thread.stored();
    let __sqlx_arg77_2 = store::json(prompt)?;
    let __sqlx_arg77_3 = prompt_entry.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry)
         VALUES (?1, ?2, 'prompt', 'running', ?3, ?4)",
        __sqlx_arg77_0,
        __sqlx_arg77_1,
        __sqlx_arg77_2,
        __sqlx_arg77_3,
    )
    .execute(&mut *db)
    .await?;
    settle(db, thread, run, settlement, prepared, true).await?;
    Ok(run)
}

pub(super) async fn has_queue(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let __sqlx_arg78_0 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1 AND status = 'queued') != 0",
        __sqlx_arg78_0,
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
    let __sqlx_arg79_0 = run.stored();
    let __sqlx_arg79_1 = store::now();
    sqlx::query!(
        "UPDATE runs SET stop_requested_at = ?2 WHERE id = ?1 AND status = 'running'",
        __sqlx_arg79_0,
        __sqlx_arg79_1,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Whether a stop intent committed before this transaction.
pub(super) async fn stop_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let __sqlx_arg80_0 = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (
             SELECT 1 FROM runs WHERE id = ?1 AND stop_requested_at IS NOT NULL
         )",
        __sqlx_arg80_0,
    )
    .fetch_one(&mut *db)
    .await?
        != 0)
}

pub(super) async fn steer_requested(db: &mut SqliteConnection, run: RunId) -> Result<bool, Error> {
    let __sqlx_arg81_0 = run.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE steers = ?1) != 0",
        __sqlx_arg81_0,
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
    super::attachments::link_media_blobs(db, thread, batch.media).await?;
    let relist = match batch.snapshot {
        Some(snapshot) => persist_snapshot(db, thread, snapshot, None).await?,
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
    let __sqlx_arg82_0 = run.stored();
    let __sqlx_arg82_1 = encode_status(ended);
    let __sqlx_arg82_2 = end.answer;
    let __sqlx_arg82_3 = end.error;
    let __sqlx_arg82_4 = entry.stored();
    let __sqlx_arg82_5 = end.usage.as_ref().map(store::json).transpose()?;
    let __sqlx_arg82_6 = failure.map(|failure| failure_name(failure.reason));
    let __sqlx_arg82_7 = failure.map(|failure| certainty_name(failure.certainty));
    let __sqlx_arg82_8 = failure.and_then(|failure| failure.retry_at);
    let __sqlx_arg82_9 = late_outcome.as_ref().map(store::json).transpose()?;
    sqlx::query!(
        "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5, usage = ?6,
         failure_reason = ?7, failure_certainty = ?8, retry_at = ?9, late_outcome = ?10
         WHERE id = ?1",
        __sqlx_arg82_0,
        __sqlx_arg82_1,
        __sqlx_arg82_2,
        __sqlx_arg82_3,
        __sqlx_arg82_4,
        __sqlx_arg82_5,
        __sqlx_arg82_6,
        __sqlx_arg82_7,
        __sqlx_arg82_8,
        __sqlx_arg82_9,
    )
    .execute(&mut *db)
    .await?;
    requests::withdraw_pending(db, Some(run), crate::workspace::requests::on_settle(ended)).await?;
    store::touch(db, thread, |current| {
        lifecycle::on_run_end(current, watched)
    })
    .await
}

/// Ends a running run whose settlement could not write an end entry, after
/// the same stop verdict every other settlement path reads.
pub(super) async fn mark_unsettled(
    db: &mut SqliteConnection,
    run: RunId,
    message: &str,
) -> Result<(), Error> {
    let settlement = match committed_stop(db, run, None).await? {
        Some(settlement) => settlement,
        None => Settlement::unrecorded(message.to_owned()),
    };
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
    let __sqlx_arg83_0 = run.stored();
    let __sqlx_arg83_1 = encode_status(ended);
    let __sqlx_arg83_2 = error;
    let __sqlx_arg83_3 = failure.map(|failure| failure_name(failure.reason));
    let __sqlx_arg83_4 = failure.map(|failure| certainty_name(failure.certainty));
    let __sqlx_arg83_5 = failure.and_then(|failure| failure.retry_at);
    let changed = sqlx::query!(
        "UPDATE runs SET status = ?2, answer = NULL, error = ?3, end_entry = NULL,
         usage = NULL, failure_reason = ?4, failure_certainty = ?5, retry_at = ?6,
         late_outcome = NULL
         WHERE id = ?1 AND status = 'running'",
        __sqlx_arg83_0,
        __sqlx_arg83_1,
        __sqlx_arg83_2,
        __sqlx_arg83_3,
        __sqlx_arg83_4,
        __sqlx_arg83_5,
    )
    .execute(&mut *db)
    .await?
    .rows_affected();
    if changed != 0 {
        requests::withdraw_pending(db, Some(run), crate::workspace::requests::on_settle(ended))
            .await?;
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
        sqlx::query_scalar("SELECT DISTINCT thread FROM runs WHERE status = 'queued'")
            .fetch_all(db)
            .await?;
    threads
        .iter()
        .map(|thread| ThreadId::from_stored(thread))
        .collect()
}

async fn queue(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<RunId>, Error> {
    let runs: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'queued'
         ORDER BY kind <> 'prompt', id",
    )
    .bind(thread.stored())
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
        let __sqlx_arg84_0 = run.stored();
        let __sqlx_arg84_1 = reason;
        sqlx::query!(
            "UPDATE runs SET status = 'cancelled', error = ?2
             WHERE id = ?1 AND status = 'queued'",
            __sqlx_arg84_0,
            __sqlx_arg84_1,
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
pub(super) async fn remove(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
) -> Result<QueuedInput, Error> {
    let prompt: String = sqlx::query_scalar(
        "SELECT prompt FROM runs
         WHERE id = ?1 AND thread = ?2 AND status = 'queued' AND kind = 'prompt'",
    )
    .bind(run.stored())
    .bind(thread.stored())
    .fetch_optional(&mut *db)
    .await?
    .ok_or(decisions::NotQueued)?;
    cancel_queued(db, &[run], "removed from queue").await?;
    prune_wait(db, thread).await?;
    if read_queue(db, thread).await?.is_empty() {
        set_held(db, thread, false).await?;
    }
    Ok(QueuedInput {
        run,
        prompt: store::from_json(&prompt)?,
    })
}

/// Cancels what `scope` covers and returns the runs to stop. Interrupting
/// the turn holds any queued user inputs; stopping everything releases them
/// by cancelling them.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    thread: ThreadId,
    scope: StopScope,
) -> Result<decisions::Cancellation, Error> {
    let cancellation = decisions::cancel(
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
    let __sqlx_arg85_0 = thread.stored();
    sqlx::query!(
        "UPDATE threads AS t SET capacity_group = NULL, capacity_position = NULL
         WHERE t.id = ?1 AND t.capacity_group IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM pending_runs WHERE thread = t.id
         )",
        __sqlx_arg85_0,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn require_idle(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    if is_working(db, thread).await? {
        return Err(decisions::Busy.into());
    }
    Ok(())
}

pub(super) async fn has_history(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    let __sqlx_arg86_0 = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE thread = ?1) != 0",
        __sqlx_arg86_0,
    )
    .fetch_one(db)
    .await?
        != 0)
}
