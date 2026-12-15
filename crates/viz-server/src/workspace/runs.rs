//! Durable runs: the single thread FIFO, steering input, and how work ends.
//!
//! A thread executes one queued run at a time, ordered by `(priority DESC,
//! seq ASC)`. Prompts, recovery continuations, and internal work
//! (`configure`, `switch`, `open`, `repo`) share that one queue. New user
//! input joins the newest pending prompt unless internal work stands between
//! them. Threads run independently of each other.

use sqlx::SqliteConnection;
use viz_acp::DeliveredPrompt;
use viz_protocol::{
    OptionChange, Prompt, PromptCause, ReminderId, RunCheckpoint, RunEnd, RunFailure,
    RunFailureCertainty, RunFailureReason, RunId, RunState, RunStatus, SegmentId, StopScope,
    ThreadId,
};

use super::{
    Work, Workspace,
    bots::{BotEvent, BotHooks, RepoOp},
    columns::{PromptOwner, StoredPrompt, UsageColumns},
    db::Tx,
    delivery::{ClaimInput, Delivery},
    requests,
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
    /// A silent home turn before compaction, saving durable facts.
    Flush,
    /// A user's `/compact` slash command, delivered verbatim as its own turn.
    Compact,
    /// A model or option change applied in queue order.
    Configure,
    /// A harness switch applied in queue order.
    Switch,
    /// Opening the ACP session with no prompt to run.
    Open,
    /// A bot repository operation executed in the bot's home FIFO.
    Repo,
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
            Self::Flush => "flush",
            Self::Compact => "compact",
            Self::Configure => "configure",
            Self::Switch => "switch",
            Self::Open => "open",
            Self::Repo => "repo",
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
            "flush" => Self::Flush,
            "compact" => Self::Compact,
            "configure" => Self::Configure,
            "switch" => Self::Switch,
            "open" => Self::Open,
            "repo" => Self::Repo,
            _ => return Err(Error::corrupt(format_args!("unknown run kind {value}"))),
        })
    }

    const fn wire(self) -> Option<RunKind> {
        match self {
            Self::Prompt
            | Self::Resume
            | Self::Reminder
            | Self::Schedule
            | Self::Message
            | Self::Flush
            | Self::Compact => Some(RunKind::Prompt),
            Self::Unprompted => Some(RunKind::Unprompted),
            Self::Configure | Self::Switch | Self::Open | Self::Repo => None,
        }
    }
}

/// The configuration an accepted `configure` or `switch` run applies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Configuration {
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

/// Ordered control work with no prompt: `configure`, `switch`, or `open`.
/// A repository run is queued through [`ControlRun::repo`], but becomes a
/// [`ClaimedRepo`] once it claims `running` before touching Git.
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
        tx: &mut Tx,
        thread: ThreadId,
        id: RunId,
        kind: Origin,
        configuration: Option<&Configuration>,
    ) -> Result<Self, Error> {
        let id_key = id.stored();
        let thread_key = thread.stored();
        let kind_text = kind.as_str();
        let configuration = configuration.map(Configuration::encode).transpose()?;
        let prompt = StoredPrompt::of(&Prompt::default())?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, status, configuration, prompt_json)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5)",
            id_key,
            thread_key,
            kind_text,
            configuration,
            prompt.json(),
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.run(thread);
        Ok(Self { thread, id })
    }

    /// Queues an `open` run that opens the thread's ACP session with no
    /// prompt to run.
    pub(in crate::workspace) async fn open(tx: &mut Tx, thread: ThreadId) -> Result<Self, Error> {
        Self::insert(tx, thread, RunId::new(), Origin::Open, None).await
    }

    /// Queues a `repo` run applying `repo_op` in the thread's FIFO.
    pub(in crate::workspace) async fn repo(
        tx: &mut Tx,
        thread: ThreadId,
        id: RunId,
        repo_op: &RepoOp,
    ) -> Result<Self, Error> {
        let id_key = id.stored();
        let thread_key = thread.stored();
        let repo_op = serde_json::to_string(repo_op)?;
        let prompt = StoredPrompt::of(&Prompt::default())?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
             VALUES (?1, ?2, 'repo', 'queued', ?3, ?4)",
            id_key,
            thread_key,
            repo_op,
            prompt.json(),
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.run(thread);
        Ok(Self { thread, id })
    }

    /// Records that this queued control run applied. Returns whether it was
    /// still queued: `false` means it was already settled or its thread is
    /// gone, and its effect must not be applied.
    pub(super) async fn complete(self, tx: &mut Tx) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'completed'
             WHERE id = ?1 AND thread = ?2 AND status = 'queued'
               AND kind IN ('configure', 'switch', 'open')",
            run_key,
            thread_key,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.run(self.thread);
        }
        Ok(changed == 1)
    }

    /// Claims a queued repository run before its Git mutation starts.
    pub(super) async fn claim_repo(self, tx: &mut Tx) -> Result<Option<ClaimedRepo>, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let claimed = sqlx::query!(
            "UPDATE runs SET status = 'running'
             WHERE id = ?1 AND thread = ?2 AND status = 'queued' AND kind = 'repo'",
            run_key,
            thread_key,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if claimed != 0 {
            tx.dirty.thread_state(self.thread);
            return Ok(Some(ClaimedRepo {
                thread: self.thread,
                id: self.id,
            }));
        }
        Ok(None)
    }

    /// Records that this queued run failed with `error`. A repository run may
    /// fail before claiming only when its stored operation cannot be decoded.
    pub(super) async fn fail(self, tx: &mut Tx, error: &str) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'failed', error = ?3
             WHERE id = ?1 AND thread = ?2 AND status = 'queued'
               AND kind IN ('configure', 'switch', 'open', 'repo')",
            run_key,
            thread_key,
            error,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.run(self.thread);
        }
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

/// A repository run that owns the durable `running` claim for its Git
/// operation and settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::workspace) struct ClaimedRepo {
    thread: ThreadId,
    id: RunId,
}

impl ClaimedRepo {
    pub(in crate::workspace) const fn thread(self) -> ThreadId {
        self.thread
    }

    pub(in crate::workspace) const fn id(self) -> RunId {
        self.id
    }

    /// Settles this claimed repository run as completed.
    pub(super) async fn complete(
        self,
        tx: &mut Tx,
        checkpoint: Option<&RunCheckpoint>,
    ) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let checkpoint = checkpoint.map(serde_json::to_string).transpose()?;
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'completed', checkpoint = ?3
             WHERE id = ?1 AND thread = ?2 AND status = 'running' AND kind = 'repo'",
            run_key,
            thread_key,
            checkpoint,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.run(self.thread);
        }
        Ok(changed == 1)
    }

    /// Settles this claimed repository run as failed, keeping its checkpoint.
    pub(super) async fn fail(
        self,
        tx: &mut Tx,
        error: &str,
        checkpoint: Option<&RunCheckpoint>,
    ) -> Result<bool, Error> {
        let run_key = self.id.stored();
        let thread_key = self.thread.stored();
        let checkpoint = checkpoint.map(serde_json::to_string).transpose()?;
        let changed = sqlx::query!(
            "UPDATE runs SET status = 'failed', error = ?3, checkpoint = ?4
             WHERE id = ?1 AND thread = ?2 AND status = 'running' AND kind = 'repo'",
            run_key,
            thread_key,
            error,
            checkpoint,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.run(self.thread);
        }
        Ok(changed == 1)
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
        tx: &mut Tx,
        thread: ThreadId,
        id: RunId,
    ) -> Result<ControlRun, Error> {
        let kind = self.origin();
        let run = ControlRun::insert(tx, thread, id, kind, Some(self)).await?;
        if kind == Origin::Switch {
            ControlRun::open(tx, thread).await?;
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
         WHERE thread = ?1 AND kind NOT IN ('configure', 'switch', 'open', 'repo')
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
         WHERE thread = ?1 AND id = ?2 AND kind NOT IN ('configure', 'switch', 'open', 'repo')",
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
    tx: &mut Tx,
    thread: ThreadId,
    steers: Option<RunId>,
) -> Result<RunId, Error> {
    let resume = Prompt::new(RESUME_PROMPT);
    enqueue(
        tx,
        thread,
        NewRun {
            origin: Origin::Resume,
            steers,
            ..NewRun::new(&resume)
        },
    )
    .await
}

/// Queues an unprompted continuation in `thread`'s FIFO.
#[cfg(feature = "test-util")]
pub(super) async fn enqueue_unprompted(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        tx,
        thread,
        NewRun {
            origin: Origin::Unprompted,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// Queues `prompt` in a bot's home `thread` for a reminder come due. It
/// waits behind the running turn rather than steering it.
pub(super) async fn enqueue_reminder(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        tx,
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
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        tx,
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
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        tx,
        thread,
        NewRun {
            origin: Origin::Message,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// Whether `prompt` is the `/compact` slash command at index 0: exactly
/// `/compact`, or `/compact` followed by ASCII whitespace and arguments.
pub(super) fn is_compact_command(prompt: &Prompt) -> bool {
    let text = prompt.text.as_str();
    text == "/compact"
        || text
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_whitespace()))
}

/// Queues the standalone `/compact` slash command in `thread`, never merging
/// it with another prompt.
pub(super) async fn enqueue_compact(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<RunId, Error> {
    enqueue(
        tx,
        thread,
        NewRun {
            origin: Origin::Compact,
            ..NewRun::new(prompt)
        },
    )
    .await
}

/// The silent instruction a pre-compaction flush sends the bot.
pub(super) const FLUSH_PROMPT: &str = "Your context is about to be compacted. Save any durable \
facts worth keeping to MEMORY.md (staying within its budget) or as daily notes in \
memory/YYYY-MM-DD.md now, then reply NO_REPLY.";

/// Queues a silent pre-compaction flush in a bot's home `thread`.
pub(super) async fn enqueue_flush(tx: &mut Tx, thread: ThreadId) -> Result<RunId, Error> {
    let prompt = Prompt::new(FLUSH_PROMPT);
    enqueue(
        tx,
        thread,
        NewRun {
            origin: Origin::Flush,
            ..NewRun::new(&prompt)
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

/// Whether `run` is a silent maintenance turn: a `flush` run (including
/// recovery continuations that keep its kind), or a `resume` retrying one.
pub(in crate::workspace) async fn is_silent(
    db: &mut SqliteConnection,
    run: RunId,
) -> Result<bool, Error> {
    let run_key = run.stored();
    let silent: i64 = sqlx::query_scalar!(
        "WITH RECURSIVE chain(id, kind, retries) AS (
             SELECT id, kind, retries FROM runs WHERE id = ?1
             UNION ALL
             SELECT r.id, r.kind, r.retries FROM runs r JOIN chain c ON r.id = c.retries
         )
         SELECT EXISTS (SELECT 1 FROM chain WHERE kind = 'flush') != 0",
        run_key
    )
    .fetch_one(db)
    .await?;
    Ok(silent != 0)
}

/// Records user input on `thread`: appends to its single pending user input
/// if one is already waiting, otherwise inserts a new queued prompt run.
pub(super) async fn enqueue_user_input(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
    steers: Option<RunId>,
) -> Result<RunId, Error> {
    let thread_key = thread.stored();
    let is_bot_home = sqlx::query_scalar!("SELECT bot FROM threads WHERE id = ?1", thread_key)
        .fetch_optional(&mut **tx)
        .await?
        .flatten()
        .is_some();
    if is_compact_command(prompt) {
        if is_bot_home {
            enqueue_flush(tx, thread).await?;
        }
        return enqueue_compact(tx, thread, prompt).await;
    }
    let pending = sqlx::query!(
        "SELECT id, prompt_json FROM runs r
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND seq = (SELECT max(seq) FROM runs WHERE thread = ?1 AND status = 'queued'
                      AND kind = 'prompt')
           AND NOT EXISTS (SELECT 1 FROM runs c
                           WHERE c.thread = r.thread AND c.seq > r.seq
                             AND c.status IN ('queued', 'running')
                             AND c.kind IN ('configure', 'switch', 'open', 'repo', 'flush', 'compact'))",
        thread_key,
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = pending else {
        return enqueue(
            tx,
            thread,
            NewRun {
                steers,
                ..NewRun::new(prompt)
            },
        )
        .await;
    };
    let id = RunId::from_stored(&row.id)?;
    let queued = StoredPrompt::decode(&row.prompt_json)?;
    let merged = queued.joined(prompt).ok_or_else(|| {
        Error::invalid(
            "this input would change the pending prompt's references; send it after the pending prompt starts",
        )
    })?;
    super::blobs::validate_prompt(tx, &merged).await?;
    let stored = StoredPrompt::of(&merged)?;
    let steers_key = steers.map(StoredId::stored);
    sqlx::query!(
        "UPDATE runs SET prompt_json = ?2, steers = COALESCE(steers, ?3) WHERE id = ?1",
        row.id,
        stored.json(),
        steers_key,
    )
    .execute(&mut **tx)
    .await?;
    // The merged prompt, and any steer it now asks for, are its task's.
    tx.dirty.work(Work::Thread(thread));
    stored.pin(tx, PromptOwner::Run(id)).await?;
    record_input_activity(tx, thread, &merged, Origin::Prompt).await?;
    Ok(id)
}

pub(super) async fn enqueue(
    tx: &mut Tx,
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
    let prompt = StoredPrompt::of(new.prompt)?;
    sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, priority, prompt_json, steers, retries)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7)",
        id_key,
        thread_key,
        origin_text,
        priority,
        prompt.json(),
        steers_key,
        retries_key,
    )
    .execute(&mut **tx)
    .await?;
    tx.dirty.run(thread);
    prompt.pin(tx, PromptOwner::Run(id)).await?;
    record_input_activity(tx, thread, new.prompt, new.origin).await?;
    Ok(id)
}

async fn record_input_activity(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
    origin: Origin,
) -> Result<(), Error> {
    let record = StoredThread::require(tx, thread).await?;
    let title = threads::enqueue(record.title, &prompt.display_text());
    threads::set_title(tx, thread, &title).await?;
    if origin == Origin::Prompt {
        threads::touch(tx, thread, threads::on_input).await?;
        let thread_key = thread.stored();
        sqlx::query!(
            "UPDATE threads SET last_input_at = updated_at WHERE id = ?1",
            thread_key,
        )
        .execute(&mut **tx)
        .await?;
    } else {
        threads::touch(tx, thread, threads::on_agent_activity).await?;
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
        "SELECT id FROM runs WHERE thread = ?1 AND status = 'running' AND kind <> 'repo'",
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
        "SELECT prompt_json FROM runs WHERE thread = ?1 AND kind = 'prompt'
         ORDER BY seq DESC LIMIT 1",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let prompt = StoredPrompt::decode(&row.prompt_json)?;
    Ok(Some(prompt.display_text()))
}

/// A prompt run now running its bound attempt with its frozen delivery.
pub(super) struct Started {
    pub(super) attempt: BoundAttempt,
    pub(super) delivery: Delivery,
}

/// An interrupted prompt run that a resume sends again first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Retried {
    pub(super) run: RunId,
}

/// Work at the head of a thread's FIFO.
pub(super) enum Head {
    Prompt(PromptHead),
    Configure(ConfigurationRun),
    Switch(SwitchRun),
    Open(ControlRun),
    Repo(ControlRun),
}

/// A prompt-like run at the head of a thread's queue, and the entry it
/// starts with.
pub(super) struct PromptHead<Start = QueuedStart> {
    id: RunId,
    prompt: Prompt,
    start: Start,
    retry: Option<Retried>,
    origin: Origin,
}

impl<Start> PromptHead<Start> {
    /// The prompt queued on it.
    pub(super) const fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    /// What queued the run.
    pub(super) const fn origin(&self) -> Origin {
        self.origin
    }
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
    let entry = sqlx::query_scalar!("SELECT prompt_entry FROM runs WHERE id = ?1", run_key,)
        .fetch_one(&mut *db)
        .await?;
    Ok(entry.map(|_| Retried { run }))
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
            Origin::Prompt | Origin::Resume | Origin::Unprompted | Origin::Compact => {
                PromptCause::User
            }
            Origin::Flush => PromptCause::Flush,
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
            Origin::Configure | Origin::Switch | Origin::Open | Origin::Repo => {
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
    prompt_json: String,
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
            Origin::Repo => Ok(Head::Repo(run)),
            origin @ (Origin::Prompt
            | Origin::Resume
            | Origin::Unprompted
            | Origin::Reminder
            | Origin::Schedule
            | Origin::Message
            | Origin::Flush
            | Origin::Compact) => Ok(Head::Prompt(self.prompt_head(db, id, origin).await?)),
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
        let prompt = StoredPrompt::decode(&self.prompt_json)?;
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
            origin,
        })
    }
}

/// A running claim an idle worker must settle or recover before draining
/// queued work.
pub(super) enum RunningClaim {
    /// End a running harness turn no worker is on: settling it failed. It
    /// holds the slot until then.
    OrphanTurn(RunId),
    /// Recover a repository run that already owns the durable running claim.
    RecoverRepo(ClaimedRepo),
}

/// The thread's running claim, if one is not owned by its live worker.
pub(super) async fn running_claim(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<RunningClaim>, Error> {
    let thread_key = thread.stored();
    let row = sqlx::query!(
        "SELECT id, kind FROM runs WHERE thread = ?1 AND status = 'running'",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = RunId::from_stored(&row.id)?;
    if row.kind == "repo" {
        Ok(Some(RunningClaim::RecoverRepo(ClaimedRepo { thread, id })))
    } else {
        Ok(Some(RunningClaim::OrphanTurn(id)))
    }
}

/// The queued run at the head of `thread`'s FIFO, if any.
pub(super) async fn next_queued(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<Head>, Error> {
    let thread_key = thread.stored();
    let head = sqlx::query_as!(
        QueuedHead,
        "SELECT r.id, r.kind, r.configuration, r.prompt_json, r.prompt_entry, r.retries,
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
    let Some(row) = head else {
        return Ok(None);
    };
    Ok(Some(row.into_head(db, thread).await?))
}

impl PromptHead {
    /// Stages the start entry, spilling a large one to a blob before the
    /// claiming transaction.
    pub(super) async fn stage(self, blobs: &BlobStore) -> Result<PromptHead<StagedStart>, Error> {
        let start = match self.start {
            QueuedStart::Existing(entry) => StagedStart::Existing(entry),
            QueuedStart::NeedsStaging(data) => {
                StagedStart::Prepared(PreparedEntry::stage(blobs, EntryId::new(), &data).await?)
            }
        };
        Ok(PromptHead {
            id: self.id,
            prompt: self.prompt,
            start,
            retry: self.retry,
            origin: self.origin,
        })
    }
}

impl PromptHead<StagedStart> {
    /// The id of the start entry this run will store.
    pub(super) const fn entry_id(&self) -> EntryId {
        match &self.start {
            StagedStart::Existing(entry) => *entry,
            StagedStart::Prepared(entry) => entry.id(),
        }
    }

    /// Claims this run atomically, if it still heads an idle thread's pending
    /// work with the same prompt that was staged. One transaction inserts its
    /// start entry, binds it to `segment` (the live session's open one),
    /// freezes its delivery, and marks it running. If another send appended to
    /// the prompt while staging ran, returns `None` so the worker re-stages
    /// and claims the merged prompt.
    pub(super) async fn claim(
        self,
        tx: &mut Tx,
        thread: ThreadId,
        segment: SegmentId,
        input: ClaimInput,
    ) -> Result<Option<Started>, Error> {
        if running_claim(tx, thread).await?.is_some() {
            return Ok(None);
        }
        let Some(Head::Prompt(current)) = next_queued(tx, thread).await? else {
            return Ok(None);
        };
        if current.id != self.id || current.prompt != self.prompt {
            return Ok(None);
        }
        let Self {
            id,
            prompt,
            start,
            retry,
            ..
        } = self;
        let entry = match start {
            StagedStart::Existing(entry) => entry,
            StagedStart::Prepared(entry) => entry.insert(tx, thread, None).await?,
        };
        let ClaimInput { briefing, draft } = input;
        let delivery = Delivery::freeze(
            tx,
            thread,
            segment,
            id,
            entry,
            prompt,
            retry.as_ref(),
            briefing,
            draft,
        )
        .await?;
        let binding = ClaimBinding {
            thread,
            run: id,
            entry,
            segment,
        };
        let attempt = BoundAttempt::claim(tx, binding, &delivery).await?;
        Ok(Some(Started { attempt, delivery }))
    }

    /// Fails this still-queued head cleanly when setup failed before it could
    /// be claimed. Leaves it queued if another prompt replaced it.
    #[expect(
        clippy::too_many_lines,
        reason = "a still-queued head's failure settles its run and bot consequences together"
    )]
    pub(super) async fn fail_unstarted(
        self,
        tx: &mut Tx,
        thread: ThreadId,
        failure: Settlement,
        watched: Watched,
    ) -> Result<bool, Error> {
        if running_claim(tx, thread).await?.is_some() {
            return Ok(false);
        }
        let Some(Head::Prompt(current)) = next_queued(tx, thread).await? else {
            return Ok(false);
        };
        if current.id != self.id || current.prompt != self.prompt {
            return Ok(false);
        }
        let Settlement { status, end } = failure;
        let ended: RunStatus = status.into();
        if ended != RunStatus::Failed {
            return Err(Error::corrupt(
                "only a failed run may settle before it is claimed",
            ));
        }
        let entry = PreparedEntry::inline(EntryId::new(), &NewEntry::Run(end.clone()))?
            .insert(tx, thread, None)
            .await?;
        let failure = end.failure.as_ref();
        let run = self.id;
        let run_key = run.stored();
        let thread_key = thread.stored();
        let ended_status = encode_status(ended);
        let error_value = end.error;
        let entry_key = entry.stored();
        let failure_reason = failure.map(|failure| failure_name(failure.reason));
        let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
        let retry_at = failure.and_then(|failure| failure.retry_at);
        let failed = sqlx::query!(
            "UPDATE runs SET status = ?2, error = ?3, end_entry = ?4,
             failure_reason = ?5, failure_certainty = ?6, retry_at = ?7
             WHERE id = ?1 AND thread = ?8 AND status = 'queued'",
            run_key,
            ended_status,
            error_value,
            entry_key,
            failure_reason,
            failure_certainty,
            retry_at,
            thread_key,
        )
        .execute(&mut **tx)
        .await?;
        if failed.rows_affected() != 1 {
            return Err(Error::corrupt(format_args!(
                "run {run} was no longer queued to fail before claim"
            )));
        }
        tx.dirty.run(thread);
        requests::withdraw_pending(tx, Some(run), requests::on_settle(ended)).await?;
        <Workspace as BotHooks>::on_settled(
            tx,
            BotEvent::Settled {
                run,
                status: RunStatus::Failed,
                answer: None,
            },
        )
        .await?;
        threads::touch(tx, thread, |current| threads::on_run_end(current, watched)).await?;
        Ok(true)
    }
}

/// Opens a continuation run and its synthetic entry atomically, bound to
/// `segment`, the thread's open one, whose session produced the output it
/// holds.
pub(super) async fn begin_unprompted(
    tx: &mut Tx,
    thread: ThreadId,
    segment: SegmentId,
) -> Result<(BoundAttempt, EntryId), Error> {
    let entry = PreparedEntry::inline(EntryId::new(), &NewEntry::Continued)?
        .insert(tx, thread, None)
        .await?;
    let saved = StoredThread::require(tx, thread).await?.saved_session();
    let model = saved.held_model();
    let run = RunId::new();
    let run_key = run.stored();
    let thread_key = thread.stored();
    let entry_key = entry.stored();
    let segment_key = segment.stored();
    let prompt = StoredPrompt::of(&Prompt::default())?;
    let inserted = sqlx::query!(
        "INSERT INTO runs (id, thread, kind, status, prompt_json, prompt_entry, segment, model)
         SELECT ?1, ?2, 'unprompted', 'running', ?3, ?4, ?5, ?6
         WHERE EXISTS (SELECT 1 FROM segments
                       WHERE id = ?5 AND thread = ?2 AND closed_at IS NULL)",
        run_key,
        thread_key,
        prompt.json(),
        entry_key,
        segment_key,
        model,
    )
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() != 1 {
        return Err(Error::unavailable(format!(
            "segment {segment} is no longer the thread's open segment"
        )));
    }
    tx.dirty.run(thread);
    threads::touch(tx, thread, threads::on_agent_activity).await?;
    Ok((
        BoundAttempt {
            run,
            segment,
            thread,
        },
        entry,
    ))
}

/// Whether a fence admitted a write or found the attempt had been fenced off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishResult {
    /// The attempt still runs in its open segment; the write committed.
    Committed,
    /// The attempt settled or its segment closed; nothing committed.
    Fenced,
}

/// Whether a run's settlement counts as seen by an active watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Watched {
    Watched,
    Unwatched,
}

impl Watched {
    pub(super) const fn of(watched: bool) -> Self {
        if watched {
            Self::Watched
        } else {
            Self::Unwatched
        }
    }

    pub(super) const fn is_watched(self) -> bool {
        matches!(self, Self::Watched)
    }
}

/// The queued run, frozen start entry, and open segment a claim binds.
pub(super) struct ClaimBinding {
    pub(super) thread: ThreadId,
    pub(super) run: RunId,
    pub(super) entry: EntryId,
    pub(super) segment: SegmentId,
}

/// A running run bound to its thread and the segment whose session executes
/// it. Every output commit and settlement carries one, and SQL fences them by
/// the attempt's `id`, `thread`, `status = 'running'`, its exact non-NULL
/// `segment`, and that segment still being open: a task left from an earlier
/// segment or another thread commits nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BoundAttempt {
    pub(super) run: RunId,
    pub(super) segment: SegmentId,
    pub(super) thread: ThreadId,
}

impl BoundAttempt {
    /// Atomically claims `run`, whose start entry is `entry` and whose frozen
    /// delivery is `delivery`, for `segment`, the thread's open one. Fails
    /// unless the run is still queued and the segment is still open and owned
    /// by the thread.
    pub(super) async fn claim(
        tx: &mut Tx,
        binding: ClaimBinding,
        delivery: &Delivery,
    ) -> Result<Self, Error> {
        let ClaimBinding {
            thread,
            run,
            entry,
            segment,
        } = binding;
        let saved = StoredThread::require(tx, thread).await?.saved_session();
        let model = saved.held_model();
        let run_key = run.stored();
        let thread_key = thread.stored();
        let entry_key = entry.stored();
        let segment_key = segment.stored();
        let delivery_json = serde_json::to_string(delivery)?;
        let bound = sqlx::query!(
            "UPDATE runs SET status = 'running', prompt_entry = ?3, segment = ?4,
                    model = ?5, delivery = ?6
             WHERE id = ?1 AND thread = ?2 AND status = 'queued'
               AND EXISTS (SELECT 1 FROM segments
                           WHERE id = ?4 AND thread = ?2 AND closed_at IS NULL)",
            run_key,
            thread_key,
            entry_key,
            segment_key,
            model,
            delivery_json,
        )
        .execute(&mut **tx)
        .await?;
        if bound.rows_affected() != 1 {
            return Err(Error::unavailable(format!(
                "run {run} is no longer waiting for the open segment {segment}"
            )));
        }
        tx.dirty.run(thread);
        Ok(Self {
            run,
            segment,
            thread,
        })
    }

    /// `run`'s bound attempt while it runs: for owners that end the run
    /// (stop, recovery, a failed settlement).
    pub(super) async fn running(
        db: &mut SqliteConnection,
        run: RunId,
    ) -> Result<Option<Self>, Error> {
        let run_key = run.stored();
        let row = sqlx::query!(
            "SELECT thread, segment FROM runs WHERE id = ?1 AND status = 'running'",
            run_key
        )
        .fetch_optional(db)
        .await?;
        row.map(|row| {
            let segment = row.segment.ok_or_else(|| {
                Error::corrupt(format_args!("running run {run} has no bound segment"))
            })?;
            Ok(Self {
                run,
                segment: SegmentId::from_stored(&segment)?,
                thread: ThreadId::from_stored(&row.thread)?,
            })
        })
        .transpose()
    }

    /// Records which frozen message the harness took as soon as acceptance or
    /// first output commits, marking only that message's owner reactions told.
    pub(super) async fn record_delivered(
        &self,
        tx: &mut Tx,
        delivered: DeliveredPrompt,
    ) -> Result<(), Error> {
        let label = match delivered {
            DeliveredPrompt::Own => "own",
            DeliveredPrompt::Replay => "replay",
        };
        let run_key = self.run.stored();
        let segment_key = self.segment.stored();
        let thread_key = self.thread.stored();
        let row = sqlx::query!(
            "SELECT delivered_message AS delivered, delivery AS \"delivery!\" FROM runs
             WHERE id = ?1 AND status = 'running' AND segment = ?2 AND thread = ?3
               AND EXISTS (SELECT 1 FROM segments s
                           WHERE s.id = ?2 AND s.thread = runs.thread
                             AND s.closed_at IS NULL)",
            run_key,
            segment_key,
            thread_key,
        )
        .fetch_optional(&mut **tx)
        .await?;
        let Some(row) = row else {
            return Err(Error::corrupt(format_args!(
                "run {} has no running attempt in segment {} to record delivery for",
                self.run, self.segment
            )));
        };
        if row.delivered.as_deref() == Some(label)
            || (row.delivered.as_deref() == Some("own") && label == "replay")
        {
            return Ok(());
        }
        let recorded = sqlx::query!(
            "UPDATE runs SET delivered_message = ?2
             WHERE id = ?1 AND status = 'running' AND segment = ?3 AND thread = ?4
               AND EXISTS (SELECT 1 FROM segments s
                           WHERE s.id = ?3 AND s.thread = runs.thread
                             AND s.closed_at IS NULL)",
            run_key,
            label,
            segment_key,
            thread_key,
        )
        .execute(&mut **tx)
        .await?;
        if recorded.rows_affected() != 1 {
            return Err(Error::corrupt(format_args!(
                "run {} has no running attempt in segment {} to record delivery for",
                self.run, self.segment
            )));
        }
        let delivery: Delivery = serde_json::from_str(&row.delivery).map_err(Error::corrupt)?;
        let message = match delivered {
            DeliveredPrompt::Own => &delivery.message,
            DeliveredPrompt::Replay => delivery.replay.as_ref().ok_or_else(|| {
                Error::corrupt("a run recorded a replay without a frozen replay message")
            })?,
        };
        <Workspace as BotHooks>::on_delivered(tx, self.run, &message.reactions).await
    }

    /// Writes `end`'s terminal columns for this attempt, failing unless it
    /// still runs in its segment and that segment is open.
    #[expect(
        clippy::too_many_lines,
        reason = "a settlement writes every terminal run column in one fenced update"
    )]
    async fn record(
        &self,
        db: &mut SqliteConnection,
        settlement: &Settlement,
        entry: EntryId,
    ) -> Result<(), Error> {
        let ended_status = encode_status(settlement.status.into());
        let end = &settlement.end;
        let failure = end.failure.as_ref();
        let run = self.run;
        let run_key = run.stored();
        let segment_key = self.segment.stored();
        let thread_key = self.thread.stored();
        let answer_value = end.answer.clone();
        let error_value = end.error.clone();
        let entry_key = entry.stored();
        let usage = UsageColumns::of(end.usage.as_ref())?;
        let failure_reason = failure.map(|failure| failure_name(failure.reason));
        let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
        let retry_at = failure.and_then(|failure| failure.retry_at);
        let checkpoint = end
            .checkpoint
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let settled = sqlx::query!(
            "UPDATE runs SET status = ?2, answer = ?3, error = ?4, end_entry = ?5,
             usage_context_used = ?6, usage_context_size = ?7, usage_cost_currency = ?8,
             usage_cost_amount = ?9, usage_total_tokens = ?10, usage_input_tokens = ?11,
             usage_output_tokens = ?12, usage_thought_tokens = ?13, usage_cached_read_tokens = ?14,
             usage_cached_write_tokens = ?15, failure_reason = ?16, failure_certainty = ?17,
             retry_at = ?18, checkpoint = ?19
             WHERE id = ?1 AND status = 'running' AND segment = ?20 AND thread = ?21
               AND EXISTS (SELECT 1 FROM segments s
                           WHERE s.id = ?20 AND s.thread = runs.thread
                             AND s.closed_at IS NULL)",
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
            checkpoint,
            segment_key,
            thread_key,
        )
        .execute(&mut *db)
        .await?;
        if settled.rows_affected() != 1 {
            // The transaction rolls back, end entry and all.
            return Err(Error::corrupt(format_args!(
                "run {run} has no running attempt in segment {} to settle",
                self.segment
            )));
        }
        Ok(())
    }

    /// Whether this attempt still runs in its open segment, the fence every
    /// output commit and settlement checks inside the writer transaction.
    pub(super) async fn fence(&self, db: &mut SqliteConnection) -> Result<PublishResult, Error> {
        let run_key = self.run.stored();
        let segment_key = self.segment.stored();
        let thread_key = self.thread.stored();
        let running = sqlx::query_scalar!(
            "SELECT EXISTS (SELECT 1 FROM runs r JOIN segments s
                 ON s.id = r.segment AND s.thread = r.thread
               WHERE r.id = ?1 AND r.status = 'running' AND r.segment = ?2
                 AND r.thread = ?3 AND s.closed_at IS NULL) AS \"running!: bool\"",
            run_key,
            segment_key,
            thread_key,
        )
        .fetch_one(db)
        .await?;
        Ok(if running {
            PublishResult::Committed
        } else {
            PublishResult::Fenced
        })
    }

    /// The newest entry this attempt's session had seen when its turn began
    /// (when the turn is a prompt) and what queued the run.
    pub(super) async fn turn(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<Option<(Option<EntryId>, Origin)>, Error> {
        let run_key = self.run.stored();
        let thread_key = self.thread.stored();
        let row = sqlx::query!(
            "SELECT r.prompt_entry, r.kind, e.kind AS \"turn_kind?\"
             FROM runs r
             LEFT JOIN entries e ON e.id = r.prompt_entry
             WHERE r.id = ?1 AND r.thread = ?2",
            run_key,
            thread_key,
        )
        .fetch_optional(db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let entry = match (&row.prompt_entry, row.turn_kind.as_deref()) {
            (Some(entry), Some(kind)) if !matches!(kind, "continued" | "resumed") => {
                Some(EntryId::from_stored(entry)?)
            }
            (None | Some(_), _) => None,
        };
        Ok(Some((entry, Origin::parse(&row.kind)?)))
    }

    /// Records that a v2 harness accepted this run's prompt as `message` in
    /// `session`, while this attempt still runs in its open segment.
    pub(super) async fn record_acceptance(
        &self,
        db: &mut SqliteConnection,
        session: &str,
        message: &str,
    ) -> Result<(), Error> {
        let run_key = self.run.stored();
        let segment_key = self.segment.stored();
        let thread_key = self.thread.stored();
        let recorded = sqlx::query!(
            "UPDATE runs SET accepted_session = ?2, accepted_message = ?3
             WHERE id = ?1 AND status = 'running' AND segment = ?4 AND thread = ?5
               AND EXISTS (SELECT 1 FROM segments s
                           WHERE s.id = ?4 AND s.thread = runs.thread
                             AND s.closed_at IS NULL)",
            run_key,
            session,
            message,
            segment_key,
            thread_key,
        )
        .execute(db)
        .await?;
        if recorded.rows_affected() != 1 {
            return Err(Error::corrupt(format_args!(
                "run {} has no running attempt in segment {} to record acceptance for",
                self.run, self.segment
            )));
        }
        Ok(())
    }

    /// The stop intent that committed before this transaction, as the
    /// settlement it dictates.
    ///
    /// This is the one place first-commit-wins is decided. Stop intents and
    /// settlements are serialized by the single SQLite writer, so reading the
    /// column inside the settlement transaction orders them; every path that
    /// ends a running run goes through here.
    async fn committed_stop(&self, db: &mut SqliteConnection) -> Result<Option<Settlement>, Error> {
        Ok(stop_requested(db, self.run)
            .await?
            .then(Settlement::stopped_by_user))
    }

    /// Settles this attempt, choosing between the turn's natural outcome and
    /// a stop intent that committed first.
    ///
    /// If the stop won, the run ends cancelled even when the harness had
    /// answered; the harness's final transcript entries still commit as
    /// evidence of what it said. If this transaction commits first, the
    /// response decides the outcome, and a later stop finds no running row
    /// and changes nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "settlement chooses between stop intent, natural outcome, and delivery accounting"
    )]
    pub(super) async fn settle_run(
        &self,
        tx: &mut Tx,
        natural: Settlement,
        natural_end: PreparedEntry,
        watched: Watched,
        delivered: Option<DeliveredPrompt>,
    ) -> Result<(), Error> {
        if let Some(mut settlement) = self.committed_stop(tx).await? {
            // The commit still happened before the stop won; whoever sees the
            // run settle must see it too.
            settlement.end.checkpoint = natural.end.checkpoint.clone();
            let prepared =
                PreparedEntry::inline(EntryId::new(), &NewEntry::Run(settlement.end.clone()))?;
            self.settle(tx, settlement, prepared, watched, delivered)
                .await
        } else {
            self.settle(tx, natural, natural_end, watched, delivered)
                .await
        }
    }

    /// Settles running `run`, bound to its open segment, outside a turn,
    /// creating its end entry in the transaction. For owners that end a run:
    /// a stop, recovery, or a turn whose own settlement failed.
    pub(super) async fn settle_running(
        tx: &mut Tx,
        run: RunId,
        natural: Settlement,
        watched: Watched,
    ) -> Result<(), Error> {
        let attempt = Self::running(tx, run)
            .await?
            .ok_or_else(|| Error::corrupt(format_args!("run {run} is not running to settle")))?;
        let prepared = PreparedEntry::inline(EntryId::new(), &NewEntry::Run(natural.end.clone()))?;
        attempt
            .settle_run(tx, natural, prepared, watched, None)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the end transaction writes the run row, entry, and hooks together"
    )]
    async fn settle(
        &self,
        tx: &mut Tx,
        settlement: Settlement,
        prepared: PreparedEntry,
        watched: Watched,
        delivered: Option<DeliveredPrompt>,
    ) -> Result<(), Error> {
        let thread = self.thread;
        if let Some(delivered) = delivered {
            self.record_delivered(tx, delivered).await?;
        }
        let entry = prepared.insert(tx, thread, None).await?;
        self.record(tx, &settlement, entry).await?;
        tx.dirty.run(thread);
        let Settlement { status, end } = settlement;
        let ended: RunStatus = status.into();
        let run = self.run;
        requests::withdraw_pending(tx, Some(run), requests::on_settle(ended)).await?;
        <Workspace as BotHooks>::on_settled(
            tx,
            BotEvent::Settled {
                run,
                status: ended,
                answer: end.answer,
            },
        )
        .await?;
        threads::touch(tx, thread, |current| threads::on_run_end(current, watched)).await
    }

    /// Ends this running attempt without an end entry after the same stop
    /// verdict every other settlement path reads.
    pub(super) async fn mark_unsettled(
        &self,
        tx: &mut Tx,
        message: &str,
        checkpoint: Option<&RunCheckpoint>,
    ) -> Result<(), Error> {
        let settlement = self
            .committed_stop(tx)
            .await?
            .unwrap_or_else(|| Settlement::unrecorded(message.to_owned()));
        self.release_without_entry(tx, settlement, checkpoint).await
    }

    /// Writes a terminal state without an end entry, fenced by this attempt
    /// still running in its open segment. The caller has already applied the
    /// stop verdict.
    async fn release_without_entry(
        &self,
        tx: &mut Tx,
        settlement: Settlement,
        checkpoint: Option<&RunCheckpoint>,
    ) -> Result<(), Error> {
        let Settlement { status, end } = settlement;
        let RunEnd { error, failure, .. } = end;
        let ended: RunStatus = status.into();
        let failure = failure.as_ref();
        let run = self.run;
        let run_key = run.stored();
        let segment_key = self.segment.stored();
        let thread_key = self.thread.stored();
        let ended_status = encode_status(ended);
        let error_value = error;
        let failure_reason = failure.map(|failure| failure_name(failure.reason));
        let failure_certainty = failure.map(|failure| certainty_name(failure.certainty));
        let retry_at = failure.and_then(|failure| failure.retry_at);
        let checkpoint = checkpoint.map(serde_json::to_string).transpose()?;
        let released = sqlx::query_scalar!(
            "UPDATE runs SET status = ?2, answer = NULL, error = ?3, end_entry = NULL,
             usage_context_used = NULL, usage_context_size = NULL, usage_cost_currency = NULL,
             usage_cost_amount = NULL, usage_total_tokens = NULL, usage_input_tokens = NULL,
             usage_output_tokens = NULL, usage_thought_tokens = NULL,
             usage_cached_read_tokens = NULL, usage_cached_write_tokens = NULL,
             failure_reason = ?4, failure_certainty = ?5, retry_at = ?6, checkpoint = ?7
             WHERE id = ?1 AND status = 'running' AND segment = ?8 AND thread = ?9
               AND EXISTS (SELECT 1 FROM segments s
                           WHERE s.id = ?8 AND s.thread = runs.thread
                             AND s.closed_at IS NULL)
             RETURNING thread",
            run_key,
            ended_status,
            error_value,
            failure_reason,
            failure_certainty,
            retry_at,
            checkpoint,
            segment_key,
            thread_key,
        )
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(thread) = released {
            tx.dirty.run(ThreadId::from_stored(&thread)?);
            requests::withdraw_pending(tx, Some(run), requests::on_settle(ended)).await?;
        }
        Ok(())
    }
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
pub(super) async fn request_stop(tx: &mut Tx, run: RunId) -> Result<(), Error> {
    let run_key = run.stored();
    let now_value = super::now();
    let stopped = sqlx::query_scalar!(
        "UPDATE runs SET stop_requested_at = ?2 WHERE id = ?1 AND status = 'running'
         RETURNING thread",
        run_key,
        now_value,
    )
    .fetch_optional(&mut **tx)
    .await?;
    // No projection shows the intent; the thread's task acts on it.
    if let Some(thread) = stopped {
        tx.dirty.work(Work::Thread(ThreadId::from_stored(&thread)?));
    }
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

/// A recovery continuation is the third silent interruption if the last two
/// turns were interrupted, the second was itself a continuation (a resume or
/// a flush recovery), and no agent transcript or tool update was committed
/// since the first began. A fresh prompt starts its own sequence. Settlement
/// order follows execution even when queued prompts take priority over
/// continuations.
async fn resume_limit_reached(db: &mut SqliteConnection, thread: ThreadId) -> Result<bool, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        r#"WITH recent AS (
               SELECT r.kind, r.status, r.prompt_entry, r.priority, e.seq AS end_seq
               FROM runs r JOIN entries e ON e.id = r.end_entry
               WHERE r.thread = ?1 AND r.end_entry IS NOT NULL
               ORDER BY e.seq DESC LIMIT 2
           )
           SELECT EXISTS (
               SELECT 1 FROM recent first JOIN recent second ON first.end_seq < second.end_seq
               WHERE first.status = 'interrupted' AND second.status = 'interrupted'
                 AND (second.kind = 'resume' OR (second.kind = 'flush' AND second.priority = 1))
                 AND NOT EXISTS (
                     SELECT 1 FROM entries
                     WHERE thread = ?1 AND kind = 'transcript'
                       AND seq > (SELECT prompt.seq FROM entries prompt
                                  WHERE prompt.thread = ?1 AND prompt.id = first.prompt_entry)
                 )
           ) AS "reached!: bool""#,
        thread_key,
    )
    .fetch_one(db)
    .await?)
}

/// Settles interrupted harness turns, preserving the home checkpoint commits
/// their runs already produced in Git, and continues work unless the user
/// stopped it, the owning bot is no longer declared, or repeated interruptions
/// exhausted automatic recovery. Running repository runs are left untouched
/// for the idle worker's `RunningClaim::RecoverRepo` path.
#[expect(
    clippy::too_many_lines,
    reason = "startup settles every interrupted run and queues its continuation"
)]
pub(super) async fn recover_with(
    tx: &mut Tx,
    declared_bots: &super::bots::Declarations,
    checkpoints: &std::collections::HashMap<RunId, RunCheckpoint>,
) -> Result<(), Error> {
    requests::withdraw_pending(tx, None, viz_protocol::Withdrawal::Restarted).await?;
    let running = sqlx::query!(
        "SELECT r.id, r.thread, r.kind, r.retries, r.priority,
            r.stop_requested_at IS NOT NULL AS stopped,
            r.accepted_message IS NOT NULL AS \"accepted!: bool\",
            COALESCE(
                t.bot,
                d.bot,
                (SELECT f.bot
                   FROM schedule_firings f
                   JOIN runs sr ON sr.id = f.run
                  WHERE sr.thread = r.thread
                  LIMIT 1)
            ) AS \"owner_bot: String\"
         FROM runs r
         JOIN threads t ON t.id = r.thread
         LEFT JOIN dreams d ON d.thread = t.id
         WHERE r.status = 'running' AND r.kind <> 'repo'",
    )
    .fetch_all(&mut **tx)
    .await?;
    let resume = Prompt::new(RESUME_PROMPT);
    for row in running {
        let run = RunId::from_stored(&row.id)?;
        let thread = ThreadId::from_stored(&row.thread)?;
        let origin = Origin::parse(&row.kind)?;
        let recovery = origin == Origin::Resume
            || (origin == Origin::Flush && row.priority == Priority::Recovery.stored());
        let undeclared_bot = row
            .owner_bot
            .as_deref()
            .is_some_and(|bot| !declared_bots.is_declared(bot));
        let mut settlement = Settlement::interrupted();
        if let Some(checkpoint) = checkpoints.get(&run) {
            settlement.end.checkpoint = Some(checkpoint.clone());
        }
        if row.stopped == 0
            && !undeclared_bot
            && recovery
            && resume_limit_reached(tx, thread).await?
        {
            settlement.end.error = Some(
                "Stopped resuming after 3 interruptions without progress. Send a message to continue.".into(),
            );
            BoundAttempt::settle_running(tx, run, settlement, Watched::Unwatched).await?;
            <Workspace as BotHooks>::on_settled(tx, BotEvent::GaveUp { run }).await?;
            continue;
        }
        BoundAttempt::settle_running(tx, run, settlement, Watched::Unwatched).await?;
        let retries = retry_target(origin, row.accepted, run, row.retries.as_deref())?;
        if row.stopped == 0 && !undeclared_bot {
            let continuation_origin = if origin == Origin::Flush {
                Origin::Flush
            } else {
                Origin::Resume
            };
            let continuation = enqueue(
                tx,
                thread,
                NewRun {
                    origin: continuation_origin,
                    retries,
                    priority: Priority::Recovery,
                    ..NewRun::new(&resume)
                },
            )
            .await?;
            <Workspace as BotHooks>::on_settled(
                tx,
                BotEvent::Continued {
                    interrupted: run,
                    continuation,
                },
            )
            .await?;
        }
    }
    cancel_undeclared_bot_runs(tx, declared_bots).await
}

/// Returns which interrupted run a recovery continuation still needs to retry.
///
/// A prompt a v2 harness accepted is already in its session, so recovery only
/// continues it. Otherwise it may not have reached the harness, and a resume
/// or flush recovery that was itself retrying one keeps retrying it.
fn retry_target(
    origin: Origin,
    accepted: bool,
    run: RunId,
    retries: Option<&[u8]>,
) -> Result<Option<RunId>, Error> {
    match origin {
        Origin::Prompt
        | Origin::Reminder
        | Origin::Schedule
        | Origin::Message
        | Origin::Compact
            if !accepted =>
        {
            Ok(Some(run))
        }
        Origin::Resume if !accepted => retries.map(RunId::from_stored).transpose(),
        Origin::Flush if !accepted => {
            Ok(retries.map(RunId::from_stored).transpose()?.or(Some(run)))
        }
        Origin::Prompt
        | Origin::Resume
        | Origin::Unprompted
        | Origin::Reminder
        | Origin::Schedule
        | Origin::Message
        | Origin::Flush
        | Origin::Compact
        | Origin::Configure
        | Origin::Switch
        | Origin::Open
        | Origin::Repo => Ok(None),
    }
}

/// Cancels queued home or dream runs whose owning bot is no longer declared.
async fn cancel_undeclared_bot_runs(
    tx: &mut Tx,
    declared_bots: &super::bots::Declarations,
) -> Result<(), Error> {
    let queued_bot_runs = sqlx::query!(
        "SELECT r.id,
            COALESCE(
                t.bot,
                d.bot,
                (SELECT f.bot
                   FROM schedule_firings f
                   JOIN runs sr ON sr.id = f.run
                  WHERE sr.thread = r.thread
                  LIMIT 1)
            ) AS \"owner_bot!: String\"
         FROM runs r
         JOIN threads t ON t.id = r.thread
         LEFT JOIN dreams d ON d.thread = t.id
         WHERE r.status = 'queued'
           AND COALESCE(
               t.bot,
               d.bot,
               (SELECT f.bot
                  FROM schedule_firings f
                  JOIN runs sr ON sr.id = f.run
                 WHERE sr.thread = r.thread
                 LIMIT 1)
           ) IS NOT NULL",
    )
    .fetch_all(&mut **tx)
    .await?;
    for row in queued_bot_runs {
        if !declared_bots.is_declared(&row.owner_bot) {
            let cancelled = sqlx::query_scalar!(
                "UPDATE runs SET status = 'cancelled', error = 'bot is no longer declared'
                 WHERE id = ?1 AND status = 'queued'
                 RETURNING thread",
                row.id,
            )
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(thread) = cancelled {
                tx.dirty.run(ThreadId::from_stored(&thread)?);
            }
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
    tx: &mut Tx,
    thread: ThreadId,
    scope: StopScope,
) -> Result<Cancellation, Error> {
    let active = active_run_from(tx, thread).await?;
    match scope {
        StopScope::Turn | StopScope::All => {
            let returned_prompts = cancel_queued(tx, thread, None).await?;
            if let Some(active) = active {
                request_stop(tx, active).await?;
            }
            Ok(Cancellation {
                active,
                returned_prompts,
            })
        }
        StopScope::Run { run } if active == Some(run) => {
            request_stop(tx, run).await?;
            Ok(Cancellation {
                active: Some(run),
                returned_prompts: Vec::new(),
            })
        }
        StopScope::Run { run } => Ok(Cancellation {
            active: None,
            returned_prompts: cancel_queued(tx, thread, Some(run)).await?,
        }),
    }
}

/// Cancels the thread's queued runs, or only `run`, before dispatch. Returns
/// the pending user prompt among them, which goes back to the thread's draft.
pub(in crate::workspace) async fn cancel_queued(
    tx: &mut Tx,
    thread: ThreadId,
    only: Option<RunId>,
) -> Result<Vec<Prompt>, Error> {
    let thread_key = thread.stored();
    let run_key = only.map(StoredId::stored);
    let pending = sqlx::query!(
        "SELECT id, prompt_json FROM runs
         WHERE thread = ?1 AND status = 'queued' AND kind = 'prompt'
           AND (?2 IS NULL OR id = ?2)
         ORDER BY seq",
        thread_key,
        run_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut returned = Vec::with_capacity(pending.len());
    for row in pending {
        returned.push(StoredPrompt::decode(&row.prompt_json)?);
    }
    // Work from elsewhere ends where it came from.
    let answering = sqlx::query_scalar!(
        "SELECT r.id FROM runs r JOIN discord_destinations d ON d.run = r.id
         WHERE r.thread = ?1 AND r.status = 'queued' AND (?2 IS NULL OR r.id = ?2)",
        thread_key,
        run_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    for run in answering {
        <Workspace as BotHooks>::on_settled(
            tx,
            BotEvent::Settled {
                run: RunId::from_stored(&run)?,
                status: RunStatus::Cancelled,
                answer: None,
            },
        )
        .await?;
    }
    let cancelled = sqlx::query!(
        "UPDATE runs SET status = 'cancelled', error = 'cancelled before dispatch'
         WHERE thread = ?1 AND status = 'queued'
           AND kind NOT IN ('configure', 'switch', 'open', 'repo')
           AND (?2 IS NULL OR id = ?2)",
        thread_key,
        run_key,
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if cancelled != 0 {
        tx.dirty.run(thread);
    }
    Ok(returned)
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

impl RunError {
    /// The structured failure for `error`, preserving the harness's reason
    /// and certainty. A local failure may still have let the harness run the
    /// prompt; it has no provider classification of its own.
    pub(super) fn of(error: &Error) -> Self {
        let failure = if let Error::Harness(harness) = error {
            viz_acp::run_failure(harness)
        } else {
            RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            }
        };
        Self {
            message: viz_rpc::report(error),
            failure,
        }
    }

    /// The failed settlement this error dictates.
    pub(super) fn settlement(self) -> Settlement {
        Settlement::failed(self.message, self.failure)
    }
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
            checkpoint: None,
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
                checkpoint: None,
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
                checkpoint: None,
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
                checkpoint: None,
            },
        }
    }
}

/// Clones settled runs (and their prompt references) from `source` into `dest`,
/// remapping `prompt_entry` and `end_entry` through `entry_map`.
#[expect(
    clippy::too_many_lines,
    reason = "cloning settled runs copies every run column and prompt reference atomically"
)]
pub(in crate::workspace) async fn clone_settled_runs(
    tx: &mut Tx,
    source: ThreadId,
    dest: ThreadId,
    entry_map: &std::collections::HashMap<EntryId, EntryId>,
) -> Result<(), Error> {
    let (source_key, dest_key) = (source.stored(), dest.stored());
    let rows = sqlx::query!(
        "SELECT id, kind, priority, status, prompt_json, prompt_entry, end_entry, answer, error,
                usage_context_used, usage_context_size, usage_cost_currency, usage_cost_amount,
                usage_total_tokens, usage_input_tokens, usage_output_tokens, usage_thought_tokens,
                usage_cached_read_tokens, usage_cached_write_tokens, failure_reason,
                failure_certainty, retry_at, stop_requested_at
         FROM runs
         WHERE thread = ?1 AND status IN ('completed', 'failed', 'cancelled', 'interrupted')
           AND kind NOT IN ('configure', 'switch', 'open', 'repo')
         ORDER BY seq ASC",
        source_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let new_run = RunId::new();
        let new_run_key = new_run.stored();
        let prompt = StoredPrompt::decode(&row.prompt_json)?;
        let prompt_entry = remap_entry(row.prompt_entry.as_deref(), entry_map)?;
        let end_entry = remap_entry(row.end_entry.as_deref(), entry_map)?;
        let stored = StoredPrompt::of(&prompt)?;
        sqlx::query!(
            "INSERT INTO runs (id, thread, kind, priority, status, prompt_json, prompt_entry,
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
            stored.json(),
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
        .execute(&mut **tx)
        .await?;
        stored.pin(tx, PromptOwner::Run(new_run)).await?;
        tx.dirty.run(dest);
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
