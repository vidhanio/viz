//! Durable runs: the single thread FIFO, steering input, and how work ends.
//!
//! A thread executes one queued run at a time, ordered by `(priority DESC,
//! seq ASC)`. Prompts, recovery continuations, and internal work
//! (`configure`, `switch`, `open`) share that one queue. New user input joins
//! the newest pending prompt unless internal work stands between them.
//! Threads run independently of each other.

use sqlx::SqliteConnection;
use viz_protocol::{
    OptionChange, Prompt, PromptCause, ReminderId, RunEnd, RunFailure, RunFailureCertainty,
    RunFailureReason, RunId, RunState, RunStatus, StopScope, ThreadId,
};

use super::{
    bots::outbox,
    columns::UsageColumns,
    prompts, requests,
    threads::{self, StoredThread},
    transcript::PreparedEntry,
};
use crate::{
    error::Error,
    wire::{EntryId, NewEntry, Run, RunKind},
    workspace::{StoredId, blobs::BlobStore},
};

/// What a run is, as stored in `runs.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// A user's input.
    Prompt,
    /// The server asking the agent to continue after a stop or interruption.
    Resume,
    /// The agent continuing on its own after its turn ended.
    Unprompted,
    /// A bot's reminder to itself, come due in its home.
    Reminder,
    /// A bot's schedule, come due in its home.
    Schedule,
    /// A direct message from a bot's owner, received in its home.
    Message,
    /// A model or option change applied in queue order.
    Configure,
    /// A harness switch applied in queue order.
    Switch,
    /// Opening the ACP session with no prompt to run.
    Open,
}

impl Origin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Resume => "resume",
            Self::Unprompted => "unprompted",
            Self::Reminder => "reminder",
            Self::Schedule => "schedule",
            Self::Message => "message",
            Self::Configure => "configure",
            Self::Switch => "switch",
            Self::Open => "open",
        }
    }

    fn parse(value: &str) -> Result<Self, Error> {
        Ok(match value {
            "prompt" => Self::Prompt,
            "resume" => Self::Resume,
            "unprompted" => Self::Unprompted,
            "reminder" => Self::Reminder,
            "schedule" => Self::Schedule,
            "message" => Self::Message,
            "configure" => Self::Configure,
            "switch" => Self::Switch,
            "open" => Self::Open,
            _ => return Err(Error::corrupt(format_args!("unknown run kind {value}"))),
        })
    }

    const fn wire(self) -> Option<RunKind> {
        match self {
            Self::Prompt | Self::Resume | Self::Reminder | Self::Schedule | Self::Message => {
                Some(RunKind::Prompt)
            }
            Self::Unprompted => Some(RunKind::Unprompted),
            Self::Configure | Self::Switch | Self::Open => None,
        }
    }
}

/// The configuration an accepted `configure` or `switch` run applies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::workspace) struct Configuration {
    /// The harness a switch moves the thread to; its changes are the options
    /// the next session starts with. `None` for an option-only change.
    pub harness: Option<String>,
    /// Changes to apply in order.
    pub changes: Vec<OptionChange>,
}

/// Where a run joins its thread's queue, as stored in `runs.priority`: the
/// queue runs by `(priority DESC, seq ASC)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Priority {
    /// Behind all work queued before it.
    Normal,
    /// A recovery continuation, ahead of every normal run.
    Recovery,
}

impl Priority {
    const fn stored(self) -> i64 {
        match self {
            Self::Normal => 0,
            Self::Recovery => 1,
        }
    }
}

/// A configuration run at the head of the queue, with what it applies.
pub(super) struct ConfigurationRun {
    pub(super) run: ControlRun,
    pub(super) configuration: Configuration,
}

/// A harness switch at the head of the queue: the session ends, and the
/// next opens on `harness` starting with `changes`.
pub(super) struct SwitchRun {
    pub(super) run: ControlRun,
    pub(super) harness: String,
    pub(super) changes: Vec<OptionChange>,
}

/// Ordered work with no prompt: a `configure`, `switch`, or `open` run. It
/// goes from `queued` straight to `completed` or `failed`, settling in the
/// transaction that applies its effect, so a crash before then runs it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::workspace) struct ControlRun {
    thread: ThreadId,
    id: RunId,
}

impl ControlRun {
    pub(in crate::workspace) const fn thread(self) -> ThreadId {
        self.thread
    }

    pub(in crate::workspace) const fn id(self) -> RunId {
        self.id
    }

    async fn insert(
        db: &mut SqliteConnection,
        thread: ThreadId,
        id: RunId,
        kind: Origin,
        configuration: Option<&Configuration>,
    ) -> Result<Self, Error> {
        let id_key = id.stored();
        let thread_key = thread.stored();
        let kind_text = kind.as_str();
        let configuration = configuration.map(Configuration::encode).transpose()?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, status, configuration, prompt_text)
             VALUES (?1, ?2, ?3, 'queued', ?4, '')",
            id_key,
            thread_key,
            kind_text,
            configuration,
        )
        .execute(&mut *db)
        .await?;
        Ok(Self { thread, id })
    }

    /// Queues an `open` run that opens the thread's ACP session with no
    /// prompt to run.
    pub(in crate::workspace) async fn open(
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Self, Error> {
        Self::insert(db, thread, RunId::new(), Origin::Open, None).await
    }

    /// Records that this run applied. Returns whether it was still queued:
    /// `false` means it was already settled or its thread is gone, and its
    /// effect must not be applied.
    pub(super) async fn complete(self, db: &mut SqliteConnection) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'completed'
             WHERE id = ?1 AND thread = ?2 AND status = 'queued'
               AND kind IN ('configure', 'switch', 'open')",
            run_key,
            thread_key,
        )
        .execute(db)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    /// Records that this run failed with `error`. Returns whether it was
    /// still queued, as [`Self::complete`] does.
    pub(super) async fn fail(self, db: &mut SqliteConnection, error: &str) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'failed', error = ?3
             WHERE id = ?1 AND thread = ?2 AND status = 'queued'
               AND kind IN ('configure', 'switch', 'open')",
            run_key,
            thread_key,
            error,
        )
        .execute(db)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    /// Whether this run's row still exists. Only deleting its thread removes
    /// it.
    pub(super) async fn exists(self, db: &mut SqliteConnection) -> Result<bool, Error> {
        let run_key = self.id.stored();
        Ok(sqlx::query_scalar!(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE id = ?1) != 0",
            run_key
        )
        .fetch_one(db)
        .await?
            != 0)
    }
}

impl Configuration {
    /// The run kind this configuration's queue position is stored under.
    const fn origin(&self) -> Origin {
        if self.harness.is_some() {
            Origin::Switch
        } else {
            Origin::Configure
        }
    }

    fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    fn decode(text: &str) -> Result<Self, Error> {
        serde_json::from_str(text).map_err(Error::corrupt)
    }

    /// Queues this configuration as `id` in the thread's FIFO. A switch is
    /// followed by an `open` run so the new harness opens as soon as it
    /// reaches the queue head.
    pub(in crate::workspace) async fn enqueue(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
        id: RunId,
    ) -> Result<ControlRun, Error> {
        let kind = self.origin();
        let run = ControlRun::insert(db, thread, id, kind, Some(self)).await?;
        if kind == Origin::Switch {
            ControlRun::open(db, thread).await?;
        }
        Ok(run)
    }

    /// The queued configuration work of `thread`, in queue order.
    pub(super) async fn pending(
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Vec<Self>, Error> {
        let thread_key = thread.stored();
        let rows = sqlx::query_scalar!(
            "SELECT configuration FROM runs
             WHERE thread = ?1 AND status = 'queued' AND kind IN ('configure', 'switch')
             ORDER BY priority DESC, seq ASC",
            thread_key,
        )
        .fetch_all(db)
        .await?;
        rows.into_iter()
            .map(|configuration| {
                let configuration = configuration
                    .ok_or_else(|| Error::corrupt("a configuration run has no configuration"))?;
                Self::decode(&configuration)
            })
            .collect()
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

/// Which of a thread's queued or running runs a check counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pending {
    /// Prompt-like runs (`runs_working`): the thread is working on a turn,
    /// as its summary and detailed status both show.
    Turns,
    /// Every run, ordered configuration and session opens included: nothing
    /// may overtake the queue until it is empty.
    Work,
}

impl Pending {
    /// Whether `thread` has work of this kind queued or running.
    pub(crate) async fn exists(
        self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<bool, Error> {
        let thread_key = thread.stored();
        let found = match self {
            Self::Turns => {
                sqlx::query_scalar!(
                    "SELECT EXISTS (SELECT 1 FROM runs_working WHERE thread = ?1) != 0",
                    thread_key,
                )
                .fetch_one(db)
                .await?
            }
            Self::Work => {
                sqlx::query_scalar!(
                    "SELECT EXISTS (
                         SELECT 1 FROM runs WHERE thread = ?1 AND status IN ('queued', 'running')
                     ) != 0",
                    thread_key,
                )
                .fetch_one(db)
                .await?
            }
        };
        Ok(found != 0)
    }

    /// Refuses with [`Busy`] while `thread` has work of this kind.
    pub(super) async fn forbid(
        self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<(), Error> {
        if self.exists(db, thread).await? {
            return Err(Busy.into());
        }
        Ok(())
    }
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
            kind: Origin::parse(&self.kind)?.wire().ok_or_else(|| {
                Error::corrupt(format_args!(
                    "internal run kind {} is not a prompt",
                    self.kind
                ))
            })?,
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
         FROM runs
         WHERE thread = ?1 AND kind NOT IN ('configure', 'switch', 'open')
         ORDER BY seq DESC LIMIT 1",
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
         FROM runs
         WHERE thread = ?1 AND id = ?2 AND kind NOT IN ('configure', 'switch', 'open')",
        thread_key,
        run_key,
    )
    .fetch_optional(db)
    .await?;
    row.ok_or(Error::NoRun { thread, run })?.into_run(thread)
}

/// A run to queue. Only recovery links a resume to the interrupted prompt
/// it retries, so the link is set here and nowhere else.
#[derive(Clone, Copy)]
pub(super) struct NewRun<'a> {
    prompt: &'a Prompt,
    origin: Origin,
    steers: Option<RunId>,
    /// The interrupted prompt run of the same thread a resume retries first.
    retries: Option<RunId>,
    /// Where it joins the queue.
    priority: Priority,
}

impl<'a> NewRun<'a> {
    /// A user's prompt.
    pub(super) const fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            origin: Origin::Prompt,
            steers: None,
            retries: None,
            priority: Priority::Normal,
        }
    }
}

/// Queues a resume, asking the agent to continue where it stopped; it steers
/// `steers` when that run is still going.
pub(super) async fn enqueue_resume(
    db: &mut SqliteConnection,
    thread: ThreadId,
    steers: Option<RunId>,
) -> Result<RunId, Error> {
    let resume = Prompt::new(RESUME_PROMPT);
    enqueue(
        db,
        thread,
        NewRun {
            origin: Origin::Resume,
            steers,
            ..NewRun::new(&resume)
        },
    )
    .await
}

/// Queues `prompt` in a bot's home `thread` for a reminder come due. It
/// waits behind the running turn rather than steering it.
pub(super) async fn enqueue_reminder(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        db,
        thread,
        NewRun {
            origin: Origin::Reminder,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// Queues `prompt` in a bot's home `thread` for a schedule come due, like
/// a reminder.
pub(super) async fn enqueue_schedule(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        db,
        thread,
        NewRun {
            origin: Origin::Schedule,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// Queues `prompt` in a bot's home `thread` for a direct message from its
/// owner, like a reminder: each message is its own run.
pub(super) async fn enqueue_message(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        db,
        thread,
        NewRun {
            origin: Origin::Message,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// Who queued `run`.
pub(super) async fn origin(db: &mut SqliteConnection, run: RunId) -> Result<Origin, Error> {
    let run_key = run.stored();
    let kind = sqlx::query_scalar!("SELECT kind FROM runs WHERE id = ?1", run_key)
        .fetch_one(&mut *db)
        .await?;
    Origin::parse(&kind)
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
        "SELECT id, prompt_text FROM runs r
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND seq = (SELECT max(seq) FROM runs WHERE thread = ?1 AND status = 'queued'
                      AND kind = 'prompt')
           AND NOT EXISTS (SELECT 1 FROM runs c
                           WHERE c.thread = r.thread AND c.seq > r.seq
                             AND c.status IN ('queued', 'running')
                             AND c.kind IN ('configure', 'switch', 'open'))",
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
    let priority = new.priority.stored();
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, priority, prompt_text, steers, retries)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7)",
        id_key,
        thread_key,
        origin_text,
        priority,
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

/// The text of the thread's latest prompt, sent or not.
pub(super) async fn latest_prompt(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<String>, Error> {
    let thread_key = thread.stored();
    let row = sqlx::query!(
        "SELECT id, prompt_text FROM runs WHERE thread = ?1 AND kind = 'prompt'
         ORDER BY seq DESC LIMIT 1",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let prompt = prompts::run_prompt(db, RunId::from_stored(&row.id)?, row.prompt_text).await?;
    Ok(Some(prompt.display_text()))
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

/// Work at the head of a thread's FIFO.
pub(super) enum Head {
    Prompt(PromptHead),
    Configure(ConfigurationRun),
    Switch(SwitchRun),
    Open(ControlRun),
}

/// A prompt-like run at the head of a thread's queue, and the entry it
/// starts with.
pub(super) struct PromptHead<Start = QueuedStart> {
    id: RunId,
    prompt: Prompt,
    start: Start,
    retry: Option<Retried>,
}

/// A queued run's start entry, as the queue read found it.
pub(super) enum QueuedStart {
    /// Appended when the run was queued.
    Existing(EntryId),
    /// Appended when the run starts, once staged outside the transaction.
    NeedsStaging(Box<NewEntry>),
}

/// A run's start entry, ready to claim it within one transaction.
pub(super) enum StagedStart {
    Existing(EntryId),
    Prepared(PreparedEntry),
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

/// The rows that queued a run, joined to it: at most the one its origin
/// names.
struct Sources {
    reminder: Option<Vec<u8>>,
    schedule: Option<String>,
    scheduled: Option<i64>,
    message: Option<String>,
}

impl Sources {
    /// What sent a run of `origin`'s prompt.
    fn cause(self, origin: Origin) -> Result<PromptCause, Error> {
        let missing = || {
            Error::corrupt(format_args!(
                "a {} run lost what queued it",
                origin.as_str()
            ))
        };
        Ok(match origin {
            Origin::Prompt | Origin::Resume | Origin::Unprompted => PromptCause::User,
            Origin::Reminder => PromptCause::Reminder {
                reminder: ReminderId::from_stored(&self.reminder.ok_or_else(missing)?)?,
            },
            Origin::Schedule => PromptCause::Schedule {
                name: self.schedule.ok_or_else(missing)?,
                at: jiff::Timestamp::from_millisecond(self.scheduled.ok_or_else(missing)?)
                    .map_err(Error::corrupt)?,
            },
            Origin::Message => PromptCause::Discord {
                message: self.message.ok_or_else(missing)?,
            },
            Origin::Configure | Origin::Switch | Origin::Open => {
                return Err(Error::corrupt(format_args!(
                    "a {} run has no prompt cause",
                    origin.as_str()
                )));
            }
        })
    }
}

/// One raw row at the head of a thread's FIFO, with the rows that explain
/// what queued a prompt-like run.
#[derive(sqlx::FromRow)]
struct QueuedHead {
    id: Vec<u8>,
    kind: String,
    configuration: Option<String>,
    prompt_text: String,
    prompt_entry: Option<Vec<u8>>,
    retries: Option<Vec<u8>>,
    reminder: Option<Vec<u8>>,
    schedule: Option<String>,
    scheduled: Option<i64>,
    message: Option<String>,
}

impl QueuedHead {
    async fn into_head(self, db: &mut SqliteConnection, thread: ThreadId) -> Result<Head, Error> {
        let id = RunId::from_stored(&self.id)?;
        let run = ControlRun { thread, id };
        match Origin::parse(&self.kind)? {
            Origin::Configure => {
                let configuration = self.configuration()?;
                if configuration.harness.is_some() {
                    return Err(Error::corrupt("a configure run names a harness"));
                }
                Ok(Head::Configure(ConfigurationRun { run, configuration }))
            }
            Origin::Switch => {
                let Configuration { harness, changes } = self.configuration()?;
                let harness =
                    harness.ok_or_else(|| Error::corrupt("a switch run names no harness"))?;
                Ok(Head::Switch(SwitchRun {
                    run,
                    harness,
                    changes,
                }))
            }
            Origin::Open => Ok(Head::Open(run)),
            origin @ (Origin::Prompt
            | Origin::Resume
            | Origin::Unprompted
            | Origin::Reminder
            | Origin::Schedule
            | Origin::Message) => Ok(Head::Prompt(self.prompt_head(db, id, origin).await?)),
        }
    }

    fn configuration(&self) -> Result<Configuration, Error> {
        let configuration = self
            .configuration
            .as_deref()
            .ok_or_else(|| Error::corrupt("a configuration run has no configuration"))?;
        Configuration::decode(configuration)
    }

    async fn prompt_head(
        self,
        db: &mut SqliteConnection,
        id: RunId,
        origin: Origin,
    ) -> Result<PromptHead, Error> {
        let prompt = prompts::run_prompt(db, id, self.prompt_text).await?;
        let entry = self
            .prompt_entry
            .as_deref()
            .map(EntryId::from_stored)
            .transpose()?;
        let sources = Sources {
            reminder: self.reminder,
            schedule: self.schedule,
            scheduled: self.scheduled,
            message: self.message,
        };
        let start = match (entry, origin) {
            (Some(entry), _) => QueuedStart::Existing(entry),
            (None, Origin::Resume) => QueuedStart::NeedsStaging(Box::new(NewEntry::Resumed)),
            (None, origin) => QueuedStart::NeedsStaging(Box::new(NewEntry::Prompt {
                prompt: prompt.clone(),
                cause: sources.cause(origin)?,
            })),
        };
        Ok(PromptHead {
            id,
            prompt,
            start,
            retry: retried(db, self.retries).await?,
        })
    }
}

/// What an idle worker should do: the next queued run at the head of the
/// thread's FIFO, or an orphaned running run to settle.
pub(super) async fn next(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(Claim, Option<Head>), Error> {
    let active = active_run(db, thread).await?;
    let thread_key = thread.stored();
    let head = sqlx::query_as!(
        QueuedHead,
        "SELECT r.id, r.kind, r.configuration, r.prompt_text, r.prompt_entry, r.retries,
                rem.id AS reminder, f.name AS \"schedule?\", f.scheduled AS \"scheduled?\",
                d.message AS \"message?\"
         FROM runs r
         LEFT JOIN reminders rem ON rem.run = r.id
         LEFT JOIN schedule_firings f ON f.run = r.id
         LEFT JOIN discord_destinations d ON d.run = r.id
         WHERE r.thread = ?1 AND r.status = 'queued'
         ORDER BY r.priority DESC, r.seq ASC LIMIT 1",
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
        Some(row) => Some(row.into_head(db, thread).await?),
    };
    Ok((claim, head))
}

impl PromptHead {
    /// Stages the start entry, spilling a large one to a blob before the
    /// claiming transaction.
    pub(super) async fn stage(self, blobs: &BlobStore) -> Result<PromptHead<StagedStart>, Error> {
        let start = match self.start {
            QueuedStart::Existing(entry) => StagedStart::Existing(entry),
            QueuedStart::NeedsStaging(data) => {
                StagedStart::Prepared(PreparedEntry::stage(blobs, &data).await?)
            }
        };
        Ok(PromptHead {
            id: self.id,
            prompt: self.prompt,
            start,
            retry: self.retry,
        })
    }
}

impl PromptHead<StagedStart> {
    /// Starts this run, if it still heads an idle thread's pending work with
    /// the same prompt that was staged. If another send appended to the prompt
    /// while staging ran, returns `None` so the worker re-stages and claims
    /// the merged prompt.
    pub(super) async fn start(
        self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Option<Claimed>, Error> {
        let (claim, head) = next(db, thread).await?;
        let Some(Head::Prompt(current)) = head else {
            return Ok(None);
        };
        if claim != Claim::Start(self.id) || current.prompt != self.prompt {
            return Ok(None);
        }
        let entry = match self.start {
            StagedStart::Existing(entry) => entry,
            StagedStart::Prepared(entry) => entry.insert(db, thread, None).await?,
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
    let entry = PreparedEntry::inline(&NewEntry::Continued)?
        .insert(db, thread, None)
        .await?;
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
    bind(db, thread, run).await?;
    threads::touch(db, thread, threads::on_agent_activity).await?;
    Ok((run, entry))
}

/// Binds a run to the thread's current segment and the model its session
/// holds, as it is sent there.
pub(super) async fn bind(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
) -> Result<(), Error> {
    let session = StoredThread::require(db, thread).await?.saved_session();
    let model = session.held_model();
    let run_key = run.stored();
    let thread_key = thread.stored();
    sqlx::query!(
        "UPDATE runs SET
            segment = (SELECT id FROM segments WHERE thread = ?2 AND closed_at IS NULL),
            model = ?3
         WHERE id = ?1",
        run_key,
        thread_key,
        model
    )
    .execute(db)
    .await?;
    Ok(())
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

/// How many of `run`'s output batches are committed while it runs, or `None`
/// once it has settled: a settled run's output is fenced off.
pub(super) async fn published(db: &mut SqliteConnection, run: RunId) -> Result<Option<u64>, Error> {
    let run_key = run.stored();
    let published = sqlx::query_scalar!(
        "SELECT published FROM runs WHERE id = ?1 AND status = 'running'",
        run_key
    )
    .fetch_optional(db)
    .await?;
    published
        .map(|count| u64::try_from(count).map_err(Error::corrupt))
        .transpose()
}

/// Records that a v2 harness accepted `run`'s prompt as `message` in
/// `session`.
pub(super) async fn record_acceptance(
    db: &mut SqliteConnection,
    run: RunId,
    session: &str,
    message: &str,
) -> Result<(), Error> {
    let run_key = run.stored();
    sqlx::query!(
        "UPDATE runs SET accepted_session = ?2, accepted_message = ?3 WHERE id = ?1",
        run_key,
        session,
        message
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Records `run`'s output batches through `through` as committed, if it still
/// runs with `seen` of them committed. Returns whether it did.
pub(super) async fn advance_published(
    db: &mut SqliteConnection,
    run: RunId,
    seen: u64,
    through: u64,
) -> Result<bool, Error> {
    let run_key = run.stored();
    let seen = i64::try_from(seen).map_err(Error::corrupt)?;
    let through = i64::try_from(through).map_err(Error::corrupt)?;
    let advanced = sqlx::query!(
        "UPDATE runs SET published = ?3 WHERE id = ?1 AND status = 'running' AND published = ?2",
        run_key,
        seen,
        through
    )
    .execute(db)
    .await?;
    Ok(advanced.rows_affected() == 1)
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
) -> Result<Option<Settlement>, Error> {
    Ok(stop_requested(db, run)
        .await?
        .then(Settlement::stopped_by_user))
}

/// Settles a run, choosing between the turn's natural outcome and a stop
/// intent that committed first.
///
/// If the stop won, the run ends cancelled even when the harness had answered;
/// the harness's final transcript entries still commit as evidence of what it
/// said. If this transaction commits first, the response decides the outcome,
/// and a later stop finds no running row and changes nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "settlement chooses between stop intent and natural outcome"
)]
pub(super) async fn settle_run(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    natural: Settlement,
    natural_end: PreparedEntry,
    watched: bool,
) -> Result<(), Error> {
    if let Some(settlement) = committed_stop(db, run).await? {
        let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
        settle(db, thread, run, settlement, prepared, watched).await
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
    settle_run(db, thread, run, natural, prepared, watched).await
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
    prepared: PreparedEntry,
    watched: bool,
) -> Result<(), Error> {
    let Settlement { status, end } = settlement;
    let ended: RunStatus = status.into();
    let entry = prepared.insert(db, thread, None).await?;
    let failure = end.failure.as_ref();
    let run_key = run.stored();
    let ended_status = encode_status(ended);
    let answer = end.answer.clone();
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
    requests::withdraw_pending(db, Some(run), requests::on_settle(ended)).await?;
    let answer = match ended {
        RunStatus::Completed => answer.as_deref().map(outbox::Answer::Final),
        RunStatus::Cancelled => Some(outbox::Answer::Stopped),
        RunStatus::Failed => Some(outbox::Answer::Failed),
        // Recovery continues it, or gives up on it.
        RunStatus::Queued | RunStatus::Running | RunStatus::Interrupted => None,
    };
    if let Some(answer) = answer {
        outbox::queue_answer(db, run, answer).await?;
    }
    threads::touch(db, thread, |current| threads::on_run_end(current, watched)).await
}

/// Ends a running run whose settlement could not write an end entry, after
/// the same stop verdict every other settlement path reads.
pub(super) async fn mark_unsettled(
    db: &mut SqliteConnection,
    run: RunId,
    message: &str,
) -> Result<(), Error> {
    let settlement = committed_stop(db, run)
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
    let Settlement { status, end } = settlement;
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

/// A resume is the third silent interruption if the last two turns were
/// interrupted, the second was itself a resume, and no agent transcript or
/// tool update was committed since the first began. A fresh prompt starts
/// its own sequence. Settlement order follows execution even when queued
/// prompts take priority over resumes.
async fn resume_limit_reached(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        r#"WITH recent AS (
               SELECT kind, status, prompt_entry, end_entry FROM runs
               WHERE thread = ?1 AND end_entry IS NOT NULL
               ORDER BY end_entry DESC LIMIT 2
           )
           SELECT EXISTS (
               SELECT 1 FROM recent first JOIN recent second ON first.end_entry < second.end_entry
               WHERE first.status = 'interrupted' AND second.status = 'interrupted'
                 AND second.kind = 'resume'
                 AND NOT EXISTS (
                     SELECT 1 FROM entries WHERE thread = ?1 AND id > first.prompt_entry
                       AND kind IN ('transcript', 'tool_update')
                 )
           ) AS "reached!: bool""#,
        thread_key,
    )
    .fetch_one(db)
    .await?)
}

/// Settles interrupted turns and continues work unless the user stopped it,
/// the owning bot is no longer declared, or repeated interruptions exhausted
/// automatic recovery.
pub(super) async fn recover(
    db: &mut SqliteConnection,
    declared_bots: &super::bots::Declarations,
) -> Result<(), Error> {
    requests::withdraw_pending(db, None, viz_protocol::Withdrawal::Restarted).await?;
    // The work died with the harness processes that owned it.
    sqlx::query!("DELETE FROM thread_work")
        .execute(&mut *db)
        .await?;
    let running = sqlx::query!(
        "SELECT r.id, r.thread, r.kind, r.retries,
            r.stop_requested_at IS NOT NULL AS stopped,
            r.accepted_message IS NOT NULL AS \"accepted!: bool\",
            COALESCE(t.bot, d.bot) AS \"owner_bot: String\"
         FROM runs r
         JOIN threads t ON t.id = r.thread
         LEFT JOIN dreams d ON d.thread = t.id
         WHERE r.status = 'running'",
    )
    .fetch_all(&mut *db)
    .await?;
    let resume = Prompt::new(RESUME_PROMPT);
    for row in running {
        let run = RunId::from_stored(&row.id)?;
        let thread = ThreadId::from_stored(&row.thread)?;
        let origin = Origin::parse(&row.kind)?;
        let undeclared_bot = row
            .owner_bot
            .as_deref()
            .is_some_and(|bot| !declared_bots.is_declared(bot));
        let mut settlement = Settlement::interrupted();
        if row.stopped == 0
            && !undeclared_bot
            && origin == Origin::Resume
            && resume_limit_reached(db, thread).await?
        {
            settlement.end.error = Some(
                "Stopped resuming after 3 interruptions without progress. Send a message to continue.".into(),
            );
            settle_simple(db, thread, run, settlement, false).await?;
            outbox::queue_answer(db, run, outbox::Answer::GaveUp).await?;
            continue;
        }
        settle_simple(db, thread, run, settlement, false).await?;
        let retries = retry_target(origin, row.accepted, run, row.retries.as_deref())?;
        if row.stopped == 0 && !undeclared_bot {
            let continuation = enqueue(
                db,
                thread,
                NewRun {
                    origin: Origin::Resume,
                    retries,
                    priority: Priority::Recovery,
                    ..NewRun::new(&resume)
                },
            )
            .await?;
            outbox::continue_answering(db, run, continuation).await?;
        }
    }
    cancel_undeclared_bot_runs(db, declared_bots).await
}

/// Returns which interrupted run a recovery continuation still needs to retry.
///
/// A prompt a v2 harness accepted is already in its session, so recovery only
/// continues it. Otherwise it may not have reached the harness, and a resume
/// that was itself retrying one keeps retrying it.
fn retry_target(
    origin: Origin,
    accepted: bool,
    run: RunId,
    retries: Option<&[u8]>,
) -> Result<Option<RunId>, Error> {
    match origin {
        Origin::Prompt | Origin::Reminder | Origin::Schedule | Origin::Message if !accepted => {
            Ok(Some(run))
        }
        Origin::Resume if !accepted => retries.map(RunId::from_stored).transpose(),
        Origin::Prompt
        | Origin::Resume
        | Origin::Unprompted
        | Origin::Reminder
        | Origin::Schedule
        | Origin::Message
        | Origin::Configure
        | Origin::Switch
        | Origin::Open => Ok(None),
    }
}

/// Cancels queued home or dream runs whose owning bot is no longer declared.
async fn cancel_undeclared_bot_runs(
    db: &mut SqliteConnection,
    declared_bots: &super::bots::Declarations,
) -> Result<(), Error> {
    let queued_bot_runs = sqlx::query!(
        "SELECT r.id, COALESCE(t.bot, d.bot) AS \"owner_bot!: String\"
         FROM runs r
         JOIN threads t ON t.id = r.thread
         LEFT JOIN dreams d ON d.thread = t.id
         WHERE r.status = 'queued' AND COALESCE(t.bot, d.bot) IS NOT NULL",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in queued_bot_runs {
        if !declared_bots.is_declared(&row.owner_bot) {
            sqlx::query!(
                "UPDATE runs SET status = 'cancelled', error = 'bot is no longer declared'
                 WHERE id = ?1 AND status = 'queued'",
                row.id,
            )
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

/// The hidden instruction a resumed run sends the agent.
pub(super) const RESUME_PROMPT: &str = "Continue from where you left off.";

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
            let returned_prompts = cancel_queued(db, thread, None).await?;
            if let Some(active) = active {
                request_stop(db, active).await?;
            }
            Ok(Cancellation {
                active,
                returned_prompts,
            })
        }
        StopScope::Run { run } if active == Some(run) => {
            request_stop(db, run).await?;
            Ok(Cancellation {
                active: Some(run),
                returned_prompts: Vec::new(),
            })
        }
        StopScope::Run { run } => Ok(Cancellation {
            active: None,
            returned_prompts: cancel_queued(db, thread, Some(run)).await?,
        }),
    }
}

/// Cancels the thread's queued runs, or only `run`, before dispatch. Returns
/// the pending user prompt among them, which goes back to the thread's draft.
async fn cancel_queued(
    db: &mut SqliteConnection,
    thread: ThreadId,
    only: Option<RunId>,
) -> Result<Vec<Prompt>, Error> {
    let thread_key = thread.stored();
    let run_key = only.map(StoredId::stored);
    let pending = sqlx::query!(
        "SELECT id, prompt_text FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND (?2 IS NULL OR id = ?2)
         ORDER BY seq",
        thread_key,
        run_key,
    )
    .fetch_all(&mut *db)
    .await?;
    let mut returned = Vec::with_capacity(pending.len());
    for row in pending {
        let run = RunId::from_stored(&row.id)?;
        returned.push(prompts::run_prompt(db, run, row.prompt_text).await?);
    }
    // Work from elsewhere ends where it came from.
    let answering = sqlx::query_scalar!(
        "SELECT r.id FROM runs r JOIN discord_destinations d ON d.run = r.id
         WHERE r.thread = ?1 AND r.status = 'queued' AND (?2 IS NULL OR r.id = ?2)",
        thread_key,
        run_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for run in answering {
        outbox::queue_answer(db, RunId::from_stored(&run)?, outbox::Answer::Stopped).await?;
    }
    sqlx::query!(
        "UPDATE runs SET status = 'cancelled', error = 'cancelled before dispatch'
         WHERE thread = ?1 AND status = 'queued'
           AND kind NOT IN ('configure', 'switch', 'open')
           AND (?2 IS NULL OR id = ?2)",
        thread_key,
        run_key,
    )
    .execute(&mut *db)
    .await?;
    Ok(returned)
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
    /// The pending user input cancelled by the stop, in order, to move into
    /// the thread draft.
    pub(super) returned_prompts: Vec<Prompt>,
}

#[derive(Debug, thiserror::Error)]
#[error("the thread has queued or running work; wait for it or stop it first")]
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
    }
}

/// A terminal state and the corresponding transcript entry.
#[derive(Debug, Clone)]
pub(super) struct Settlement {
    pub(super) status: EndStatus,
    pub(super) end: RunEnd,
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

    /// End a run because a stop committed before its settlement.
    #[must_use]
    pub(super) fn stopped_by_user() -> Self {
        Self::stopped(
            EndStatus::Cancelled,
            viz_protocol::StopReason::Cancelled,
            None,
        )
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
    let (source_key, dest_key) = (source.stored(), dest.stored());
    let rows = sqlx::query!(
        "SELECT id, kind, priority, status, prompt_text, prompt_entry, end_entry, answer, error,
                usage_context_used, usage_context_size, usage_cost_currency, usage_cost_amount,
                usage_total_tokens, usage_input_tokens, usage_output_tokens, usage_thought_tokens,
                usage_cached_read_tokens, usage_cached_write_tokens, failure_reason,
                failure_certainty, retry_at, stop_requested_at
         FROM runs
         WHERE thread = ?1 AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
           AND kind NOT IN ('configure', 'switch', 'open')
         ORDER BY seq ASC",
        source_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let new_run_key = RunId::new().stored();
        let prompt_entry = remap_entry(row.prompt_entry.as_deref(), entry_map)?;
        let end_entry = remap_entry(row.end_entry.as_deref(), entry_map)?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, priority, status, prompt_text, prompt_entry,
                end_entry, answer, error, usage_context_used, usage_context_size,
                usage_cost_currency, usage_cost_amount, usage_total_tokens, usage_input_tokens,
                usage_output_tokens, usage_thought_tokens, usage_cached_read_tokens,
                usage_cached_write_tokens, failure_reason, failure_certainty, retry_at,
                stop_requested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
            new_run_key,
            dest_key,
            row.kind,
            row.priority,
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
    sqlx::query!(
        "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
         SELECT 'run_input', ?1, blob_id FROM run_prompt_refs
         WHERE run = ?1 AND blob_id IS NOT NULL",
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
