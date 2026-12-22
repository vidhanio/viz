//! Durable turns: direct start lifecycle, completion, waits, and outcomes.

use sqlx::{SqliteConnection, SqlitePool};
use viz_protocol::{
    EntryData, Prompt, ThreadId, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage,
    WaitOutcome,
};

use super::{
    Store, StoreError,
    attachments::put_attachments_conn,
    enum_from_sql, enum_text, now_ms, parse_thread_id, parse_turn_id,
    threads::{mark_thread_unread_conn, touch_thread},
};

/// A running turn claimed by [`Store::start_turn`], including its persisted
/// Discord routing target.
#[derive(Debug, Clone, PartialEq)]
pub struct StartedTurn {
    pub summary: TurnSummary,
    pub reply_to: Option<String>,
}

/// Terminal completion reported when finishing a running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCompletion {
    Completed,
    Failed {
        /// Error message stored on the turn.
        error: String,
    },
    Cancelled,
    Interrupted,
}

/// A turn input with validated attachments that are stored only if the turn
/// is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTurn {
    pub text: String,
    pub attachments: Vec<super::StoredAttachment>,
    pub origin: TurnOrigin,
    pub reply_to: Option<String>,
    /// Client-chosen identifier that makes a resend return the same turn.
    pub turn_id: Option<TurnId>,
}

/// Result of [`Store::start_turn`].
#[derive(Debug, Clone, PartialEq)]
pub enum TurnStart {
    /// A new running turn was inserted.
    Created(StartedTurn),
    /// The requested turn identifier already existed.
    Existing(StartedTurn),
}

/// Current state when waiting for one specific turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnWait {
    /// No matching turn exists on the thread.
    Missing,
    /// The turn is still running.
    Active,
    /// The turn reached a terminal status.
    Finished(WaitOutcome),
}

impl Store {
    /// Inserts and starts a running turn, storing its attachments atomically.
    /// Resending a `turn_id` already used on the same thread returns that turn
    /// without writing anything, so a retry never duplicates the turn or its
    /// blobs. A `turn_id` belonging to another thread is a conflict.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when `turn_id` belongs to another
    /// thread or the thread already runs a turn, or another [`StoreError`] on
    /// database or encoding failure.
    pub async fn start_turn(
        &self,
        thread_id: ThreadId,
        turn: NewTurn,
    ) -> Result<TurnStart, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(turn_id) = &turn.turn_id {
            let existing = sqlx::query_as!(
                TurnRow,
                "SELECT * FROM turns WHERE id = ?",
                turn_id.as_str()
            )
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = existing {
                let reply_to = row.reply_to.clone();
                let summary = row.into_summary()?;
                if summary.thread_id != thread_id {
                    return Err(StoreError::Conflict(format!(
                        "turn {turn_id} belongs to another thread"
                    )));
                }
                tx.commit().await?;
                return Ok(TurnStart::Existing(StartedTurn { summary, reply_to }));
            }
        }
        let attachments =
            put_attachments_conn(&mut tx, thread_id.clone(), &turn.attachments).await?;
        let prompt = Prompt {
            text: turn.text,
            attachments,
        };
        let reply_to = turn.reply_to.clone();
        let summary = insert_running_turn(
            &mut tx,
            thread_id,
            prompt,
            turn.origin,
            turn.reply_to.as_deref(),
            turn.turn_id,
        )
        .await?;
        tx.commit().await?;
        Ok(TurnStart::Created(StartedTurn { summary, reply_to }))
    }

    /// Finishes a running turn with its terminal completion and usage metrics.
    /// # Errors
    /// Returns [`StoreError::NoTurn`] when the turn does not exist,
    /// [`StoreError::Invalid`] when the turn is not running, or another
    /// [`StoreError`] on database failure.
    pub async fn finish_turn(
        &self,
        id: TurnId,
        completion: TurnCompletion,
        usage: Option<&Usage>,
    ) -> Result<TurnSummary, StoreError> {
        let (status, error) = match &completion {
            TurnCompletion::Completed => (TurnStatus::Completed, None),
            TurnCompletion::Failed { error } => (TurnStatus::Failed, Some(error.as_str())),
            TurnCompletion::Cancelled => (TurnStatus::Cancelled, None),
            TurnCompletion::Interrupted => (TurnStatus::Interrupted, None),
        };
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let ended_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as!(
            TurnRow,
            "UPDATE turns SET status = ?, error = ?, usage_json = ?, ended_at = ?
             WHERE id = ? AND status = 'running'
             RETURNING *",
            enum_text(&status)?,
            error,
            usage_json.as_deref(),
            ended_at,
            id.as_str()
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(turn_status_error(&mut tx, &id, None, "running").await);
        };
        let thread_id = parse_thread_id(&row.thread_id)?;
        let _ = touch_thread(&mut tx, thread_id.as_str(), ended_at).await?;
        if matches!(status, TurnStatus::Completed | TurnStatus::Failed) {
            mark_thread_unread_conn(&mut tx, thread_id.as_str()).await?;
        }
        let summary = row.into_summary()?;
        tx.commit().await?;
        Ok(summary)
    }

    /// Marks every running turn as interrupted at startup, returning how many
    /// rows changed.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn mark_running_interrupted(&self) -> Result<u64, StoreError> {
        let result = sqlx::query!(
            "UPDATE turns SET status = 'interrupted', ended_at = ? WHERE status = 'running'",
            now_ms()
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Marks one thread's stale running turn interrupted when a dead actor is
    /// replaced.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn interrupt_running_turn(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<TurnSummary>, StoreError> {
        let Some(started) = self.running_turn(thread_id).await? else {
            return Ok(None);
        };
        match self
            .finish_turn(started.summary.id, TurnCompletion::Interrupted, None)
            .await
        {
            Ok(summary) => Ok(Some(summary)),
            Err(StoreError::NoTurn(_) | StoreError::Invalid(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The running turn of a thread, if one is persisted.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn running_turn(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<StartedTurn>, StoreError> {
        let row = sqlx::query_as!(
            TurnRow,
            "SELECT * FROM turns WHERE thread_id = ? AND status = 'running'
             ORDER BY seq ASC LIMIT 1",
            thread_id.as_str()
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let reply_to = row.reply_to.clone();
        let summary = row.into_summary()?;
        Ok(Some(StartedTurn { summary, reply_to }))
    }

    /// Looks up a turn by identifier across threads.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn turn(&self, id: &TurnId) -> Result<Option<TurnSummary>, StoreError> {
        let row = sqlx::query_as!(TurnRow, "SELECT * FROM turns WHERE id = ?", id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        row.map(TurnRow::into_summary).transpose()
    }

    /// Latest terminal turn outcome and final assistant text block. An empty
    /// thread reports a completed outcome with no answer.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn last_outcome(&self, thread_id: ThreadId) -> Result<WaitOutcome, StoreError> {
        let turn = sqlx::query_as!(
            TurnRow,
            "SELECT * FROM turns t
             WHERE t.thread_id = ?
               AND t.status IN ('completed', 'failed', 'cancelled', 'interrupted')
             ORDER BY t.seq DESC LIMIT 1",
            thread_id.as_str()
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(turn) = turn else {
            return Ok(WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                answer: None,
                error: None,
            });
        };
        outcome_for(&self.pool, &turn.into_summary()?).await
    }

    /// Resolves one turn's terminal outcome, or reports that it is missing or
    /// still active.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn turn_wait(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<TurnWait, StoreError> {
        let row = sqlx::query_as!(
            TurnRow,
            "SELECT * FROM turns WHERE id = ? AND thread_id = ?",
            turn_id.as_str(),
            thread_id.as_str()
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(TurnWait::Missing);
        };
        let summary = row.into_summary()?;
        if summary.status.outcome().is_none() {
            return Ok(TurnWait::Active);
        }
        Ok(TurnWait::Finished(outcome_for(&self.pool, &summary).await?))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "persisting a running turn carries its identity, thread, prompt, and origin"
)]
pub(super) async fn insert_running_turn(
    conn: &mut SqliteConnection,
    thread_id: ThreadId,
    prompt: Prompt,
    origin: TurnOrigin,
    reply_to: Option<&str>,
    turn_id: Option<TurnId>,
) -> Result<TurnSummary, StoreError> {
    let prompt_json = serde_json::to_string(&prompt)?;
    let turn_id = turn_id.unwrap_or_default();
    let created_at = now_ms();
    if touch_thread(conn, thread_id.as_str(), created_at).await? == 0 {
        return Err(StoreError::NoThread(thread_id));
    }
    let seq = sqlx::query_scalar!(
        "INSERT INTO turns
         (id, thread_id, status, prompt_json, origin, reply_to, created_at)
         VALUES (?, ?, 'running', ?, ?, ?, ?)
         RETURNING seq",
        turn_id.as_str(),
        thread_id.as_str(),
        &prompt_json,
        enum_text(&origin)?,
        reply_to,
        created_at
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_turn_insert_error)?
    .ok_or_else(|| StoreError::Corrupt("turn insert returned no seq".to_owned()))?;
    Ok(TurnSummary {
        id: turn_id,
        thread_id,
        seq,
        status: TurnStatus::Running,
        prompt,
        origin,
        error: None,
        usage: None,
        created_at,
        ended_at: None,
    })
}

fn map_turn_insert_error(error: sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = &error
        && database.is_unique_violation()
    {
        return StoreError::Conflict("thread already has a running turn".to_owned());
    }
    StoreError::Database(error)
}

async fn outcome_for(pool: &SqlitePool, summary: &TurnSummary) -> Result<WaitOutcome, StoreError> {
    let answer = final_answer(pool, summary.id.as_str()).await?;
    Ok(WaitOutcome::Completed {
        status: summary.status.outcome().unwrap_or(TurnOutcome::Completed),
        answer,
        error: summary.error.clone(),
    })
}

async fn final_answer(pool: &SqlitePool, turn_id: &str) -> Result<Option<String>, StoreError> {
    let rows: Vec<String> = sqlx::query_scalar!(
        "SELECT data_json FROM entries WHERE turn_id = ? ORDER BY seq DESC",
        turn_id
    )
    .fetch_all(pool)
    .await?;
    for json in rows {
        if let EntryData::Text { text } = serde_json::from_str::<EntryData>(&json)? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

async fn turn_status_error(
    conn: &mut SqliteConnection,
    id: &TurnId,
    thread_id: Option<&ThreadId>,
    expected: &str,
) -> StoreError {
    let status: sqlx::Result<Option<String>> = if let Some(thread_id) = thread_id {
        sqlx::query_scalar!(
            "SELECT status FROM turns WHERE id = ? AND thread_id = ?",
            id.as_str(),
            thread_id.as_str()
        )
        .fetch_optional(&mut *conn)
        .await
    } else {
        sqlx::query_scalar!("SELECT status FROM turns WHERE id = ?", id.as_str())
            .fetch_optional(&mut *conn)
            .await
    };
    match status {
        Ok(Some(status)) => StoreError::Invalid(format!("turn {id} is {status}, not {expected}")),
        Ok(None) => StoreError::NoTurn(id.clone()),
        Err(error) => StoreError::from(error),
    }
}

#[derive(Debug)]
pub(super) struct TurnRow {
    pub(super) seq: i64,
    pub(super) id: String,
    pub(super) thread_id: String,
    pub(super) status: String,
    pub(super) prompt_json: String,
    pub(super) origin: String,
    pub(super) reply_to: Option<String>,
    pub(super) error: Option<String>,
    pub(super) usage_json: Option<String>,
    pub(super) created_at: i64,
    pub(super) ended_at: Option<i64>,
}

impl TurnRow {
    pub(super) fn into_summary(self) -> Result<TurnSummary, StoreError> {
        let id = parse_turn_id(&self.id)?;
        let thread_id = parse_thread_id(&self.thread_id)?;
        let prompt: Prompt = serde_json::from_str(&self.prompt_json)?;
        let origin: TurnOrigin = enum_from_sql(&self.origin)?;
        let usage = self
            .usage_json
            .as_deref()
            .map(serde_json::from_str::<Usage>)
            .transpose()?;
        Ok(TurnSummary {
            id,
            thread_id,
            seq: self.seq,
            status: enum_from_sql(&self.status)?,
            prompt,
            origin,
            error: self.error,
            usage,
            created_at: self.created_at,
            ended_at: self.ended_at,
        })
    }
}
