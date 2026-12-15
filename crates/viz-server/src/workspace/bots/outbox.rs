//! A bot's answers to its owner's Discord messages.
//!
//! The transaction that settles a run answering a received message decides
//! what to send: the run's final answer, frozen into the parts Discord can
//! hold. The bot's connection then sends its parts in order. Each send is
//! recorded as attempted before it goes, and carries a nonce Discord
//! deduplicates for a few minutes, so a send cut short by a crash or a lost
//! reply is sent again within that window and marked uncertain after it,
//! for the owner to judge, rather than risk a duplicate.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use sqlx::SqliteConnection;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use uuid::Uuid;
use viz_platform::{ChannelId, Command, MessageId, SendError};
use viz_protocol::{BotHandle, RunId, UnsentPart, UnsentState};

use super::{
    super::{Change, StoredId as _, Work, Workspace, db::Tx, runs},
    reactions::Applied,
};
use crate::error::Error;

/// How long after a part's first send Discord still deduplicates its nonce;
/// shorter than Discord's own few minutes.
const NONCE_WINDOW: SignedDuration = SignedDuration::from_mins(2);

/// How long a part whose send went unanswered waits to be sent again.
const RETRY: Duration = Duration::from_secs(10);

/// The final answer a bot sends instead of a message when it has nothing to
/// say outbound.
pub(in crate::workspace) const NO_REPLY: &str = "NO_REPLY";

/// How a run answering a received message ended, as the message's DM is
/// told.
#[derive(Debug, Clone, Copy)]
pub(in crate::workspace) enum Answer<'a> {
    /// Its final answer; an empty, whitespace-only, or [`NO_REPLY`] one sends
    /// nothing.
    Final(&'a str),
    /// The owner stopped it, queued or running.
    Stopped,
    /// It failed.
    Failed,
    /// Recovery stopped resuming it after repeated interruptions.
    GaveUp,
}

impl<'a> Answer<'a> {
    /// What the DM is sent, or `None` when nothing is sent.
    fn delivery(self) -> Option<&'a str> {
        let text = match self {
            Self::Final(text) => {
                let trimmed = text.trim();
                return (!trimmed.is_empty() && trimmed != NO_REPLY).then_some(text);
            }
            Self::Stopped => "(Stopped before answering.)",
            Self::Failed => "(Something went wrong before I could answer; see viz.)",
            Self::GaveUp => {
                "(I was interrupted repeatedly without making progress, so I stopped; see viz.)"
            }
        };
        Some(text)
    }
}

/// Queues `answer` for the received message `run` answers, if it answers
/// one. Each run's answer to a message is queued once.
pub(in crate::workspace) async fn queue_answer(
    tx: &mut Tx,
    run: RunId,
    answer: Answer<'_>,
) -> Result<(), Error> {
    let Some(answer) = answer.delivery() else {
        return Ok(());
    };
    if runs::is_silent(&mut *tx, run).await? {
        return Ok(());
    }
    let run_key = run.stored();
    let destination = sqlx::query!(
        "SELECT d.bot, d.message, m.channel, r.end_entry FROM discord_destinations d
         JOIN discord_messages m ON m.bot = d.bot AND m.message = d.message
         JOIN runs r ON r.id = d.run
         WHERE d.run = ?1",
        run_key.as_slice()
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(destination) = destination else {
        return Ok(());
    };
    for (part, text) in viz_platform::discord::parts(answer).into_iter().enumerate() {
        let id = Uuid::now_v7();
        let id_key = id.as_bytes().as_slice();
        let part = i64::try_from(part).map_err(Error::corrupt)?;
        let queued = sqlx::query!(
            "INSERT INTO discord_outbox (id, bot, answers, part, channel, text, run, entry)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (bot, run, part) WHERE kind = 'answer' DO NOTHING",
            id_key,
            destination.bot,
            destination.message,
            part,
            destination.channel,
            text,
            run_key.as_slice(),
            destination.end_entry
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if queued != 0 {
            tx.dirty.work(Work::Outbox);
        }
    }
    Ok(())
}

/// Has `continuation` answer the message `interrupted` was answering, if
/// any.
pub(in crate::workspace) async fn continue_answering(
    db: &mut SqliteConnection,
    interrupted: RunId,
    continuation: RunId,
) -> Result<(), Error> {
    let interrupted_key = interrupted.stored();
    let continuation_key = continuation.stored();
    sqlx::query!(
        "INSERT INTO discord_destinations (run, bot, message)
         SELECT ?2, bot, message FROM discord_destinations WHERE run = ?1",
        interrupted_key,
        continuation_key
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// The nonce a part is sent with: the random end of its ID, within the 25
/// characters Discord allows.
fn nonce(id: Uuid) -> String {
    let hex = id.simple().to_string();
    hex[hex.len() - 25..].to_owned()
}

/// A part to send next.
struct Part {
    id: Uuid,
    channel: String,
    /// The message it quotes, when it is part of a reply.
    reply_to: Option<String>,
    text: String,
    /// When its first send began, if one did.
    attempted: Option<Timestamp>,
}

/// What a delivery pass did.
enum Delivered {
    /// It settled a part; there may be more.
    One,
    /// Nothing is left to send.
    Nothing,
    /// A send went unanswered; it is sent again later.
    Unanswered,
}

/// The connection a bot's outbox sends through, while it has one.
pub(super) type Current = watch::Receiver<Option<mpsc::UnboundedSender<Command>>>;

/// The bot's connection, once it has one.
pub(super) async fn connected(
    current: &mut Current,
) -> Result<Option<mpsc::UnboundedSender<Command>>, Error> {
    Ok(current
        .wait_for(Option::is_some)
        .await
        .map_err(|_closed| Error::unavailable("the connection stopped"))?
        .clone())
}

impl Workspace {
    /// Sends `bot`'s outbox in order, through its current connection, until
    /// `stop`. `changes` is subscribed before the first look.
    pub(super) async fn deliver(
        &self,
        bot: &BotHandle,
        mut changes: broadcast::Receiver<Change>,
        mut current: Current,
        stop: &tokio_util::sync::CancellationToken,
    ) {
        loop {
            let delivered = tokio::select! {
                () = stop.cancelled() => return,
                delivered = self.deliver_next(bot, &mut current) => delivered,
            };
            let pause = match delivered {
                Ok(Delivered::One) => continue,
                Ok(Delivered::Nothing) => None,
                Ok(Delivered::Unanswered) => Some(RETRY),
                Err(error) => {
                    tracing::warn!(%error, %bot, "sending a bot's outbox");
                    Some(RETRY)
                }
            };
            let retry = async {
                match pause {
                    Some(pause) => tokio::time::sleep(pause).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = stop.cancelled() => return,
                () = Change::next_touching(&mut changes, &[Work::Outbox]) => {}
                () = retry => {}
            }
        }
    }

    /// Settles `bot`'s next pending reaction, else its next unsent part,
    /// waiting for a connection to send it through.
    async fn deliver_next(
        &self,
        bot: &BotHandle,
        current: &mut Current,
    ) -> Result<Delivered, Error> {
        match self.apply_next_reaction(bot, current).await? {
            Applied::One => return Ok(Delivered::One),
            Applied::Unanswered => return Ok(Delivered::Unanswered),
            Applied::Nothing => {}
        }
        let Some(part) = self.next_part(bot).await? else {
            return Ok(Delivered::Nothing);
        };
        let now = Timestamp::now();
        let attempted = match part.attempted {
            Some(attempted)
                if attempted
                    .checked_add(NONCE_WINDOW)
                    .is_ok_and(|end| end < now) =>
            {
                self.settle_part(part.id, Settled::Uncertain).await?;
                return Ok(Delivered::One);
            }
            Some(attempted) => attempted,
            None => now,
        };
        let Some(connection) = connected(current).await? else {
            return Ok(Delivered::Unanswered);
        };
        self.attempt_part(part.id, attempted).await?;
        let (sent, outcome) = oneshot::channel();
        let command = Command::Send {
            channel: ChannelId::new(part.channel),
            reply_to: part.reply_to.map(MessageId::new),
            text: part.text,
            nonce: nonce(part.id),
            sent,
        };
        if connection.send(command).is_err() {
            return Ok(Delivered::Unanswered);
        }
        match outcome.await {
            Ok(Ok(message)) => {
                self.settle_part(part.id, Settled::Sent(message)).await?;
                Ok(Delivered::One)
            }
            Ok(Err(SendError::Refused(error))) => {
                self.settle_part(part.id, Settled::Failed(error)).await?;
                Ok(Delivered::One)
            }
            Ok(Err(SendError::Unanswered(error))) => {
                tracing::warn!(%bot, %error, "a Discord send went unanswered");
                Ok(Delivered::Unanswered)
            }
            Err(_dropped) => Ok(Delivered::Unanswered),
        }
    }

    async fn next_part(&self, bot: &BotHandle) -> Result<Option<Part>, Error> {
        let bot = bot.to_string();
        let row = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT id, channel, text, attempted,
                        CASE kind WHEN 'reply' THEN answers END AS reply_to
                     FROM discord_outbox
                     WHERE bot = ?1 AND state IN ('pending', 'sending')
                     ORDER BY id LIMIT 1",
                    bot
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(Part {
            id: Uuid::from_slice(&row.id).map_err(Error::corrupt)?,
            channel: row.channel,
            reply_to: row.reply_to,
            text: row.text,
            attempted: row
                .attempted
                .map(Timestamp::from_millisecond)
                .transpose()
                .map_err(Error::corrupt)?,
        }))
    }

    /// Records that part `id` is being sent, first at `attempted`. Only the
    /// delivery loop sending it reads its state, so neither this nor its
    /// settlement wakes anyone.
    async fn attempt_part(&self, id: Uuid, attempted: Timestamp) -> Result<(), Error> {
        let attempted = attempted.as_millisecond();
        self.db
            .write(move |mut tx| async move {
                let id_key = id.as_bytes().as_slice();
                sqlx::query!(
                    "UPDATE discord_outbox SET state = 'sending', attempted = ?2
                     WHERE id = ?1 AND state IN ('pending', 'sending')",
                    id_key,
                    attempted
                )
                .execute(&mut *tx)
                .await?;
                tx.commit(())
            })
            .await
    }

    async fn settle_part(&self, id: Uuid, settled: Settled) -> Result<(), Error> {
        let (state, sent, error) = match settled {
            Settled::Sent(message) => ("sent", Some(message.to_string()), None),
            Settled::Failed(error) => ("failed", None, Some(error)),
            Settled::Uncertain => ("uncertain", None, None),
        };
        self.db
            .write(move |mut tx| async move {
                let id_key = id.as_bytes().as_slice();
                sqlx::query!(
                    "UPDATE discord_outbox SET state = ?2, sent = ?3, error = ?4
                     WHERE id = ?1 AND state = 'sending'",
                    id_key,
                    state,
                    sent,
                    error
                )
                .execute(&mut *tx)
                .await?;
                tx.commit(())
            })
            .await
    }
}

impl Workspace {
    /// `bot`'s answer parts not known to be sent, oldest first.
    pub(super) async fn unsent(&self, bot: &BotHandle) -> Result<Vec<UnsentPart>, Error> {
        let bot = bot.to_string();
        let rows = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT answers, part, text, state, error FROM discord_outbox
                     WHERE bot = ?1 AND state <> 'sent' ORDER BY id",
                    bot
                )
                .fetch_all(&mut *db)
                .await?)
            })
            .await?;
        rows.into_iter()
            .map(|row| {
                let state = match (row.state.as_str(), row.error) {
                    ("pending", None) => UnsentState::Pending,
                    ("sending", None) => UnsentState::Sending,
                    ("uncertain", None) => UnsentState::Uncertain,
                    ("failed", Some(error)) => UnsentState::Failed { error },
                    (state, _) => {
                        return Err(Error::corrupt(format_args!("outbox state {state}")));
                    }
                };
                Ok(UnsentPart {
                    answers: row.answers,
                    part: u32::try_from(row.part).map_err(Error::corrupt)?,
                    text: row.text,
                    state,
                })
            })
            .collect()
    }
}

/// How a part's sending ended.
enum Settled {
    Sent(MessageId),
    /// Discord refused it.
    Failed(String),
    /// It may or may not have been sent, and is past the nonce window.
    Uncertain,
}
