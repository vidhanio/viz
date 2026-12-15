//! Reminders a bot sets itself.
//!
//! A reminder is a row until it settles. When it comes due, one transaction
//! queues its run in the bot's home and marks it fired; a cancel commits
//! first or not at all, so the first of the two wins. The timer task reads
//! the due rows again after every wake, so a reminder that came due while
//! the server was down fires once it is back.

use jiff::Timestamp;
use sqlx::SqliteConnection;
use viz_protocol::{BotHandle, Prompt, Reminder, ReminderId, ReminderState, RunId};

use super::super::{StoredId as _, Workspace, db::Tx, dirty::Work, runs};
use crate::{error::Error, rpc::AgentAuthority};

/// The most a reminder's text holds, in bytes.
const TEXT_BYTES: usize = 4096;

/// Where a reminder was set from, preserved so its answer returns to the
/// owner there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::workspace) enum ReminderOrigin {
    /// A Discord direct message a bot was answering when it set the reminder.
    Discord { bot: BotHandle, message: String },
}

impl ReminderOrigin {
    /// Attaches this origin's Discord destination to fired `run` of `bot`.
    async fn attach(&self, tx: &mut Tx, run: RunId, bot: &BotHandle) -> Result<(), Error> {
        match self {
            Self::Discord {
                bot: origin_bot,
                message,
            } => {
                if origin_bot != bot {
                    return Err(Error::corrupt("a reminder's origin names another bot"));
                }
                sqlx::query!(
                    "INSERT INTO discord_destinations (run, bot, message)
                     VALUES (?1, ?2, ?3)",
                    run.stored(),
                    origin_bot.as_str(),
                    message
                )
                .execute(&mut **tx)
                .await?;
            }
        }
        Ok(())
    }
}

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
            due: Timestamp::from_millisecond(self.due).map_err(Error::corrupt)?,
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

impl Workspace {
    /// Sets `bot` a reminder of `text`, due `at`.
    pub(crate) async fn set_reminder(
        &self,
        bot: BotHandle,
        at: Timestamp,
        text: String,
        authority: AgentAuthority,
    ) -> Result<Reminder, Error> {
        self.bots.declared(&bot)?;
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
            .write(move |mut tx| async move {
                authority.authorize(&mut tx).await?;
                let origin = match authority.run {
                    Some(run) => {
                        let run_key = run.stored();
                        sqlx::query!(
                            "SELECT d.bot, d.message FROM discord_destinations d WHERE d.run = ?1",
                            run_key
                        )
                        .fetch_optional(&mut *tx)
                        .await?
                        .map(|origin| -> Result<ReminderOrigin, Error> {
                            Ok(ReminderOrigin::Discord {
                                bot: origin.bot.parse().map_err(Error::corrupt)?,
                                message: origin.message,
                            })
                        })
                        .transpose()?
                    }
                    None => None,
                };
                let origin_json = origin.as_ref().map(serde_json::to_string).transpose()?;
                let id = row.id.stored();
                let bot = row.bot.as_str();
                let due = row.due.as_millisecond();
                sqlx::query!(
                    "INSERT INTO reminders (id, bot, due, text, origin_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    id,
                    bot,
                    due,
                    row.text,
                    origin_json
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Reminders);
                tx.commit(())
            })
            .await?;
        Ok(reminder)
    }

    /// Cancels `reminder` unless it already settled, and returns it as it
    /// stands. A bot's agent reaches only its own bot's reminders.
    pub(crate) async fn cancel_reminder(
        &self,
        reminder: ReminderId,
        bot: Option<BotHandle>,
        authority: Option<AgentAuthority>,
    ) -> Result<Reminder, Error> {
        self.db
            .write(move |mut tx| async move {
                if let Some(authority) = authority {
                    authority.authorize(&mut tx).await?;
                }
                let row = Row::read(&mut tx, reminder)
                    .await?
                    .filter(|row| bot.as_ref().is_none_or(|bot| bot.as_str() == row.bot))
                    .ok_or(Error::NoReminder(reminder))?;
                if row.state != "pending" {
                    return tx.commit(row.into_wire()?);
                }
                let key = reminder.stored();
                sqlx::query!(
                    "UPDATE reminders SET state = 'cancelled' WHERE id = ?1",
                    key
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Reminders);
                let value = Row::read(&mut tx, reminder)
                    .await?
                    .ok_or(Error::NoReminder(reminder))?
                    .into_wire()?;
                tx.commit(value)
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

    /// Fires every reminder due by `now`, and returns when to look next:
    /// when the next comes due, or `retry` when one could not fire.
    pub(super) async fn fire_reminders(
        &self,
        now: Timestamp,
        retry: Timestamp,
    ) -> Result<Option<Timestamp>, Error> {
        let now = now.as_millisecond();
        let due = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT id, bot FROM reminders WHERE state = 'pending' AND due <= ?1
                     ORDER BY due, id",
                    now
                )
                .fetch_all(&mut *db)
                .await?)
            })
            .await?;
        let mut failed = None;
        for row in due {
            let bot = row.bot.parse().map_err(Error::corrupt)?;
            if !self.bots.declarations.settings.contains_key(&bot) {
                continue;
            }
            if let Err(error) = self.fire(&row.id, bot).await {
                tracing::warn!(%error, bot = row.bot, "firing a reminder");
                failed = Some(retry);
            }
        }
        let later = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT min(due) AS \"due: i64\" FROM reminders
                     WHERE state = 'pending' AND due > ?1",
                    now
                )
                .fetch_one(&mut *db)
                .await?)
            })
            .await?
            .map(Timestamp::from_millisecond)
            .transpose()
            .map_err(Error::corrupt)?;
        Ok(later.into_iter().chain(failed).min())
    }

    /// Queues the run of reminder `id` in `bot`'s home, unless it was
    /// cancelled first.
    async fn fire(&self, id: &[u8], bot: BotHandle) -> Result<(), Error> {
        let reminder = ReminderId::from_stored(id)?;
        let home = self.bot_home(bot.clone()).await?;
        self.db
            .write(move |mut tx| async move {
                let key = reminder.stored();
                let row = sqlx::query!(
                    "SELECT text, origin_json FROM reminders
                     WHERE id = ?1 AND state = 'pending'",
                    key
                )
                .fetch_optional(&mut *tx)
                .await?;
                let Some(row) = row else {
                    return tx.commit(());
                };
                let prompt = Prompt::new(format!("Your reminder is due: {}", row.text));
                let run = runs::enqueue_reminder(&mut tx, home, &prompt).await?;
                if let Some(origin_json) = row.origin_json.as_deref() {
                    let origin: ReminderOrigin =
                        serde_json::from_str(origin_json).map_err(Error::corrupt)?;
                    origin.attach(&mut tx, run, &bot).await?;
                }
                let run_key = run.stored();
                sqlx::query!(
                    "UPDATE reminders SET state = 'fired', run = ?2 WHERE id = ?1",
                    key,
                    run_key
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Reminders);
                tx.commit(())
            })
            .await
    }
}
