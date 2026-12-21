//! Bot timers and reminders: scheduling, consuming, and firing turns.

use sqlx::SqliteConnection;
use viz_protocol::{Prompt, ThreadId, Timer, TimerId, TurnOrigin};

use super::{Store, StoreError, parse_id, turns::insert_running_turn};

impl Store {
    /// Inserts a timer row or replaces the row with the same id.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn upsert_timer(&self, timer: Timer) -> Result<Timer, StoreError> {
        sqlx::query!(
            "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                 bot = excluded.bot,
                 due_at = excluded.due_at,
                 recurrence = excluded.recurrence,
                 prompt = excluded.prompt,
                 reply_to = excluded.reply_to",
            timer.id.as_str(),
            &timer.bot,
            timer.due_at,
            timer.recurrence.as_deref(),
            &timer.prompt,
            timer.reply_to.as_deref()
        )
        .execute(&self.pool)
        .await?;
        Ok(timer)
    }

    /// Lists timers ordered by due time, optionally filtered to one bot.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_timers(&self, bot: Option<&str>) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as!(
            TimerRow,
            "SELECT * FROM timers WHERE (? IS NULL OR bot = ?) ORDER BY due_at ASC, id ASC",
            bot,
            bot
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Deletes a timer, returning whether a row was removed.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_timer(&self, id: TimerId) -> Result<bool, StoreError> {
        let result = sqlx::query!("DELETE FROM timers WHERE id = ?", id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists timers due at or before `now_ms`, ordered by due time.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn due_timers(&self, now_ms: i64) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as!(
            TimerRow,
            "SELECT * FROM timers WHERE due_at <= ? ORDER BY due_at ASC, id ASC",
            now_ms
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Conditionally advances or deletes a due timer.
    ///
    /// Returns whether the timer still had the observed `due_at`.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn advance_timer(
        &self,
        timer: &Timer,
        next_due_at: Option<i64>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let changed = consume_timer(&mut tx, timer, next_due_at).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Consumes the observed due timer and starts its running turn in one
    /// transaction.
    ///
    /// The timer is deleted when `next_due_at` is `None`, otherwise its
    /// `due_at` is advanced. Both match the observed `due_at`, so a cancelled
    /// or already-consumed timer returns `None` without inserting a turn.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database or encoding failure.
    pub async fn fire_timer(
        &self,
        thread_id: ThreadId,
        timer: &Timer,
        next_due_at: Option<i64>,
    ) -> Result<Option<super::StartedTurn>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !consume_timer(&mut tx, timer, next_due_at).await? {
            tx.commit().await?;
            return Ok(None);
        }
        let prompt = Prompt {
            text: timer.prompt.clone(),
            attachments: Vec::new(),
        };
        let summary = insert_running_turn(
            &mut tx,
            thread_id,
            prompt,
            TurnOrigin::Timer,
            timer.reply_to.as_deref(),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(super::StartedTurn {
            summary,
            reply_to: timer.reply_to.clone(),
        }))
    }
}

async fn consume_timer(
    conn: &mut SqliteConnection,
    timer: &Timer,
    next_due_at: Option<i64>,
) -> Result<bool, StoreError> {
    let result = match next_due_at {
        Some(due_at) => {
            sqlx::query!(
                "UPDATE timers SET due_at = ? WHERE id = ? AND due_at = ?",
                due_at,
                timer.id.as_str(),
                timer.due_at
            )
            .execute(&mut *conn)
            .await?
        }
        None => {
            sqlx::query!(
                "DELETE FROM timers WHERE id = ? AND due_at = ?",
                timer.id.as_str(),
                timer.due_at
            )
            .execute(&mut *conn)
            .await?
        }
    };
    Ok(result.rows_affected() == 1)
}

#[derive(Debug)]
struct TimerRow {
    id: String,
    bot: String,
    due_at: i64,
    recurrence: Option<String>,
    prompt: String,
    reply_to: Option<String>,
}

impl TimerRow {
    fn into_timer(self) -> Result<Timer, StoreError> {
        let id: TimerId = parse_id(&self.id, "timer")?;
        Ok(Timer {
            id,
            bot: self.bot,
            due_at: self.due_at,
            recurrence: self.recurrence,
            prompt: self.prompt,
            reply_to: self.reply_to,
        })
    }
}
