//! Reminders a bot sets itself.
//!
//! A reminder is a row until it settles. When it comes due, one transaction
//! queues its run in the bot's home and marks it fired; a cancel commits
//! first or not at all, so the first of the two wins. The task that fires
//! them keeps nothing but when to look next: it reads the due rows again
//! after every wake, so a reminder that came due while the server was down
//! fires once it is back.

use std::{sync::Arc, time::Duration};

use sqlx::SqliteConnection;
use tokio::sync::mpsc;
use viz_protocol::{BotHandle, Prompt, Reminder, ReminderId, ReminderState, RunId};

use super::super::{StoredId as _, Workspace, now, runs};
use crate::error::Error;

/// The most a reminder's text holds, in bytes.
const TEXT_BYTES: usize = 4096;

/// How long a reminder that could not fire waits before it is tried again,
/// in milliseconds.
const RETRY_MS: i64 = 60_000;

/// A `reminders` row.
struct Row {
    id: Vec<u8>,
    bot: String,
    due: i64,
    text: String,
    state: String,
    run: Option<Vec<u8>>,
}

impl Row {
    fn into_wire(self) -> Result<Reminder, Error> {
        let state = match (self.state.as_str(), self.run.as_deref()) {
            ("pending", None) => ReminderState::Pending,
            ("fired", Some(run)) => ReminderState::Fired {
                run: RunId::from_stored(run)?,
            },
            ("cancelled", None) => ReminderState::Cancelled,
            (state, _) => {
                return Err(Error::corrupt(format_args!("reminder state {state}")));
            }
        };
        Ok(Reminder {
            id: ReminderId::from_stored(&self.id)?,
            bot: self.bot.parse().map_err(Error::corrupt)?,
            due: jiff::Timestamp::from_millisecond(self.due).map_err(Error::corrupt)?,
            text: self.text,
            state,
        })
    }

    async fn read(db: &mut SqliteConnection, reminder: ReminderId) -> Result<Option<Self>, Error> {
        let key = reminder.stored();
        Ok(sqlx::query_as!(
            Self,
            "SELECT id, bot, due, text, state, run FROM reminders WHERE id = ?1",
            key
        )
        .fetch_optional(&mut *db)
        .await?)
    }
}

/// Wakes the reminder task to look again, after a reminder is set.
#[derive(Debug, Clone)]
pub(crate) struct Wake(mpsc::UnboundedSender<()>);

impl Wake {
    pub(in crate::workspace) fn new() -> (Self, mpsc::UnboundedReceiver<()>) {
        let (wake, woken) = mpsc::unbounded_channel();
        (Self(wake), woken)
    }

    fn send(&self) {
        if self.0.send(()).is_err() {
            tracing::debug!("no reminder task to wake: the server is closing");
        }
    }
}

impl Workspace {
    /// Sets `bot` a reminder of `text`, due `at`.
    pub(crate) async fn set_reminder(
        &self,
        bot: BotHandle,
        at: jiff::Timestamp,
        text: String,
    ) -> Result<Reminder, Error> {
        let text = text.trim().to_owned();
        if text.is_empty() || text.len() > TEXT_BYTES {
            return Err(Error::invalid(format!(
                "a reminder's text is 1 to {TEXT_BYTES} bytes"
            )));
        }
        let reminder = Reminder {
            id: ReminderId::new(),
            bot,
            due: at,
            text,
            state: ReminderState::Pending,
        };
        let row = reminder.clone();
        self.db
            .write(async move |tx| {
                let id = row.id.stored();
                let bot = row.bot.as_str();
                let due = row.due.as_millisecond();
                sqlx::query!(
                    "INSERT INTO reminders (id, bot, due, text) VALUES (?1, ?2, ?3, ?4)",
                    id,
                    bot,
                    due,
                    row.text
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await?;
        self.reminders.send();
        Ok(reminder)
    }

    /// Cancels `reminder` unless it already settled, and returns it as it
    /// stands. A bot's agent reaches only its own bot's reminders.
    pub(crate) async fn cancel_reminder(
        &self,
        reminder: ReminderId,
        bot: Option<BotHandle>,
    ) -> Result<Reminder, Error> {
        self.db
            .write(async move |tx| {
                let row = Row::read(tx, reminder)
                    .await?
                    .filter(|row| bot.as_ref().is_none_or(|bot| bot.as_str() == row.bot))
                    .ok_or(Error::NoReminder(reminder))?;
                if row.state != "pending" {
                    return row.into_wire();
                }
                let key = reminder.stored();
                sqlx::query!(
                    "UPDATE reminders SET state = 'cancelled' WHERE id = ?1",
                    key
                )
                .execute(&mut **tx)
                .await?;
                Row::read(tx, reminder)
                    .await?
                    .ok_or(Error::NoReminder(reminder))?
                    .into_wire()
            })
            .await
    }

    /// `bot`'s reminders, newest first.
    pub(crate) async fn list_reminders(&self, bot: BotHandle) -> Result<Vec<Reminder>, Error> {
        self.db
            .read(async move |db| {
                let bot = bot.as_str();
                sqlx::query_as!(
                    Row,
                    "SELECT id, bot, due, text, state, run FROM reminders
                     WHERE bot = ?1 ORDER BY id DESC",
                    bot
                )
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .map(Row::into_wire)
                .collect()
            })
            .await
    }

    /// Fires reminders as they come due until the server closes, waking
    /// early when one is set.
    pub(in crate::workspace) async fn remind(
        self: Arc<Self>,
        mut woken: mpsc::UnboundedReceiver<()>,
    ) {
        loop {
            let next = match self.fire_due().await {
                Ok(next) => next,
                Err(error) => {
                    tracing::warn!(%error, "firing due reminders");
                    Some(now().saturating_add(RETRY_MS))
                }
            };
            let sleep = async {
                match next {
                    Some(at) => {
                        let wait = u64::try_from(at.saturating_sub(now())).unwrap_or_default();
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.closing.cancelled() => return,
                woke = woken.recv() => if woke.is_none() { return },
                () = sleep => {}
            }
        }
    }

    /// Fires every reminder due by now, and returns when to look next, in
    /// Unix milliseconds: when the next comes due, or sooner to try again
    /// one that could not fire.
    async fn fire_due(&self) -> Result<Option<i64>, Error> {
        let started = now();
        let due = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT id, bot FROM reminders WHERE state = 'pending' AND due <= ?1
                     ORDER BY due, id",
                    started
                )
                .fetch_all(&mut *db)
                .await?)
            })
            .await?;
        let mut retry = None;
        for row in due {
            if let Err(error) = self.fire(&row.id, &row.bot).await {
                tracing::warn!(%error, bot = row.bot, "firing a reminder");
                retry = Some(started.saturating_add(RETRY_MS));
            }
        }
        let later = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT min(due) AS \"due: i64\" FROM reminders
                     WHERE state = 'pending' AND due > ?1",
                    started
                )
                .fetch_one(&mut *db)
                .await?)
            })
            .await?;
        Ok(later.into_iter().chain(retry).min())
    }

    /// Queues the run of reminder `id` in `bot`'s home, unless it was
    /// cancelled first.
    async fn fire(&self, id: &[u8], bot: &str) -> Result<(), Error> {
        let reminder = ReminderId::from_stored(id)?;
        let home = self.bot_home(bot.parse().map_err(Error::corrupt)?).await?;
        self.db
            .write(async move |tx| {
                let key = reminder.stored();
                let text = sqlx::query_scalar!(
                    "SELECT text FROM reminders WHERE id = ?1 AND state = 'pending'",
                    key
                )
                .fetch_optional(&mut **tx)
                .await?;
                let Some(text) = text else {
                    return Ok(());
                };
                let prompt = Prompt::new(format!("Your reminder is due: {text}"));
                let run = runs::enqueue_reminder(tx, home, &prompt).await?;
                let run_key = run.stored();
                sqlx::query!(
                    "UPDATE reminders SET state = 'fired', run = ?2 WHERE id = ?1",
                    key,
                    run_key
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
    }
}
