//! Emoji reactions on the messages in a bot's home: the owner's, from
//! Discord, and the bot's own, from its `react` tool. Each is a set member
//! per entry, author and emoji, and no turn starts from one.
//!
//! A bot's reaction to a message that came from Discord is added there too,
//! decided in the transaction that records it. The bot is told of its
//! owner's reactions once, in its next run's context.

use std::fmt::Write as _;

use sqlx::SqliteConnection;
use tokio::sync::oneshot;
use viz_platform::{ChannelId, Command, MessageId, Reaction, ReactionChange, Reactor, SendError};
use viz_protocol::{BotHandle, EntryId, MessageRef, RunId};

use super::{
    super::{StoredId as _, Work, Workspace, delivery::ToldReaction, runs},
    outbox::{Current, connected},
};
use crate::{error::Error, rpc::AgentAuthority};

/// The longest emoji a reaction holds, in bytes: Discord's custom emoji
/// are written `<:name:id>`.
const EMOJI_BYTES: usize = 64;

/// The most of a bot's answer quoted when telling it of a reaction to it.
const QUOTED_CHARS: usize = 80;

impl Workspace {
    /// Adds `bot`'s `emoji` reaction to `message` in its home, or to the
    /// latest message it was sent, and on Discord too when that message
    /// came from there.
    pub(crate) async fn react(
        &self,
        bot: BotHandle,
        message: Option<MessageRef>,
        emoji: String,
        authority: AgentAuthority,
    ) -> Result<(), Error> {
        let emoji = emoji.trim().to_owned();
        if emoji.is_empty() || emoji.len() > EMOJI_BYTES || emoji.contains(char::is_whitespace) {
            return Err(Error::invalid(format!(
                "an emoji is 1 to {EMOJI_BYTES} bytes without spaces"
            )));
        }
        self.db
            .write(move |mut tx| async move {
                authority.authorize(&mut tx).await?;
                if let Some(run) = authority.run
                    && runs::is_silent(&mut tx, run).await?
                {
                    return Err(Error::invalid("a silent flush turn cannot react"));
                }
                let entry = addressed(&mut tx, &bot, message).await?.entry;
                let added = sqlx::query!(
                    "INSERT INTO reactions (entry, author, emoji) VALUES (?1, 'bot', ?2)
                     ON CONFLICT DO NOTHING",
                    entry,
                    emoji
                )
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                if added {
                    tx.dirty.entry(EntryId::from_stored(&entry)?);
                    let mirrored = sqlx::query!(
                        "INSERT INTO discord_reactions (entry, emoji, bot, channel, message)
                         SELECT ?1, ?2, d.bot, m.channel, m.message FROM runs r
                         JOIN discord_destinations d ON d.run = r.id
                         JOIN discord_messages m ON m.bot = d.bot AND m.message = d.message
                         WHERE r.prompt_entry = ?1 AND r.kind = 'message'",
                        entry,
                        emoji
                    )
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if mirrored != 0 {
                        tx.dirty.work(Work::Outbox);
                    }
                }
                tx.commit(())
            })
            .await
    }

    /// Records a reaction in `bot`'s Discord conversation on the entry its
    /// message is: one the owner sent, or one the bot answered with. A
    /// reaction to a message viz holds no entry for yet changes nothing.
    pub(super) async fn receive_reaction(
        &self,
        bot: &BotHandle,
        reaction: Reaction,
    ) -> Result<(), Error> {
        let bot = bot.to_string();
        self.db
            .write(move |mut tx| async move {
                let message = reaction.message.as_str();
                let entry = sqlx::query_scalar!(
                    "SELECT r.prompt_entry AS \"entry!\" FROM discord_destinations d
                     JOIN runs r ON r.id = d.run
                     WHERE d.bot = ?1 AND d.message = ?2 AND r.kind = 'message'
                       AND r.prompt_entry IS NOT NULL
                     UNION ALL
                     SELECT entry AS \"entry!\" FROM discord_outbox
                     WHERE bot = ?1 AND sent = ?2 AND entry IS NOT NULL
                     LIMIT 1",
                    bot,
                    message
                )
                .fetch_optional(&mut *tx)
                .await?;
                let Some(entry) = entry else {
                    tracing::debug!(%bot, %message, "a reaction to a message with no entry");
                    return tx.commit(());
                };
                let author = match reaction.by {
                    Reactor::Owner => "owner",
                    Reactor::Bot => "bot",
                };
                let changed =
                    match reaction.change {
                        ReactionChange::Added => {
                            sqlx::query!(
                                "INSERT INTO reactions (entry, author, emoji) VALUES (?1, ?2, ?3)
                         ON CONFLICT DO NOTHING",
                                entry,
                                author,
                                reaction.emoji
                            )
                            .execute(&mut *tx)
                            .await?
                        }
                        ReactionChange::Removed => sqlx::query!(
                            "DELETE FROM reactions WHERE entry = ?1 AND author = ?2 AND emoji = ?3",
                            entry,
                            author,
                            reaction.emoji
                        )
                        .execute(&mut *tx)
                        .await?,
                    }
                    .rows_affected();
                if changed != 0 {
                    tx.dirty.entry(EntryId::from_stored(&entry)?);
                }
                tx.commit(())
            })
            .await
    }

    /// Adds `bot`'s next pending reaction on Discord, waiting for a
    /// connection to add it through, or says there is none.
    pub(super) async fn apply_next_reaction(
        &self,
        bot: &BotHandle,
        current: &mut Current,
    ) -> Result<Applied, Error> {
        let handle = bot.to_string();
        let pending = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT entry, emoji, channel, message FROM discord_reactions
                     WHERE bot = ?1 AND state = 'pending' LIMIT 1",
                    handle
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?;
        let Some(pending) = pending else {
            return Ok(Applied::Nothing);
        };
        let Some(connection) = connected(current).await? else {
            return Ok(Applied::Unanswered);
        };
        let (done, outcome) = oneshot::channel();
        let command = Command::React {
            channel: ChannelId::new(pending.channel),
            message: MessageId::new(pending.message),
            emoji: pending.emoji.clone(),
            done,
        };
        if connection.send(command).is_err() {
            return Ok(Applied::Unanswered);
        }
        let (state, error) = match outcome.await {
            Ok(Ok(())) => ("applied", None),
            Ok(Err(SendError::Refused(error))) => ("refused", Some(error)),
            Ok(Err(SendError::Unanswered(error))) => {
                tracing::warn!(%bot, %error, "a Discord reaction went unanswered");
                return Ok(Applied::Unanswered);
            }
            Err(_dropped) => return Ok(Applied::Unanswered),
        };
        self.db
            .write(move |mut tx| async move {
                sqlx::query!(
                    "UPDATE discord_reactions SET state = ?3, error = ?4
                     WHERE entry = ?1 AND emoji = ?2 AND state = 'pending'",
                    pending.entry,
                    pending.emoji,
                    state,
                    error
                )
                .execute(&mut *tx)
                .await?;
                tx.commit(())
            })
            .await?;
        Ok(Applied::One)
    }
}

/// A message a bot's tool names in its home, by stored keys.
pub(super) struct Addressed {
    pub(super) home: Vec<u8>,
    pub(super) entry: Vec<u8>,
}

/// The message a bot's tool names: `message` in its home, or the latest
/// message it was sent.
pub(super) async fn addressed(
    db: &mut SqliteConnection,
    bot: &BotHandle,
    message: Option<MessageRef>,
) -> Result<Addressed, Error> {
    let handle = bot.as_str();
    let home = sqlx::query_scalar!("SELECT id FROM threads WHERE bot = ?1", handle)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| Error::not_found("you have no home yet"))?;
    let entry = match message {
        None => sqlx::query_scalar!(
            "SELECT id FROM entries WHERE thread = ?1 AND kind = 'prompt'
             ORDER BY seq DESC LIMIT 1",
            home
        )
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| Error::not_found("you have not been sent a message"))?,
        Some(message) => {
            let missing = || Error::not_found(format!("no message {message} in your home"));
            let seq = i64::try_from(message.seq()).map_err(|_too_big| missing())?;
            sqlx::query_scalar!(
                "SELECT id FROM entries WHERE thread = ?1 AND seq = ?2",
                home,
                seq
            )
            .fetch_optional(&mut *db)
            .await?
            .ok_or_else(missing)?
        }
    };
    Ok(Addressed { home, entry })
}

/// What applying a bot's next reaction did.
pub(super) enum Applied {
    /// It settled one; there may be more.
    One,
    /// None is pending.
    Nothing,
    /// The request went unanswered; it is tried again later.
    Unanswered,
}

/// The owner's reactions in `run`'s home it has not been told of, and the
/// keys of those it names in its context.
pub(in crate::workspace) async fn read(
    db: &mut SqliteConnection,
    run: RunId,
) -> Result<(Option<String>, Vec<ToldReaction>), Error> {
    let run_key = run.stored();
    let untold = sqlx::query!(
        "SELECT x.entry AS entry, x.emoji, e.seq,
            (SELECT answer FROM runs WHERE end_entry = x.entry) AS answer
         FROM reactions x JOIN entries e ON e.id = x.entry
         WHERE e.thread = (SELECT thread FROM runs WHERE id = ?1)
           AND x.author = 'owner' AND x.told IS NULL
         ORDER BY e.seq, x.emoji",
        run_key
    )
    .fetch_all(&mut *db)
    .await?;
    if untold.is_empty() {
        return Ok((None, Vec::new()));
    }
    let mut told = "Since your last run:".to_owned();
    let mut reactions = Vec::with_capacity(untold.len());
    for reaction in untold {
        let seq = u64::try_from(reaction.seq).map_err(Error::corrupt)?;
        reactions.push(ToldReaction {
            entry: EntryId::from_stored(&reaction.entry)?,
            emoji: reaction.emoji.clone(),
        });
        match reaction.answer {
            Some(answer) => {
                let quoted: String = answer.chars().take(QUOTED_CHARS).collect();
                let cut = if quoted.len() < answer.len() {
                    "…"
                } else {
                    ""
                };
                write!(
                    told,
                    "\n- Your owner reacted {} to your answer {} “{quoted}{cut}”.",
                    reaction.emoji,
                    MessageRef::new(seq)
                )
            }
            None => write!(
                told,
                "\n- Your owner reacted {} to {}.",
                reaction.emoji,
                MessageRef::new(seq)
            ),
        }
        .map_err(Error::corrupt)?;
    }
    Ok((Some(told), reactions))
}

/// Marks the owner reactions in `reactions` told by `run`, leaving any already
/// told or added later alone. Whether a reaction was told is the bot's own
/// bookkeeping: an entry's history shows only who reacted with what.
pub(in crate::workspace) async fn mark_told(
    db: &mut SqliteConnection,
    run: RunId,
    reactions: &[ToldReaction],
) -> Result<(), Error> {
    let run_key = run.stored();
    for reaction in reactions {
        let entry_key = reaction.entry.stored();
        let emoji = reaction.emoji.as_str();
        sqlx::query!(
            "UPDATE reactions SET told = ?1
             WHERE entry = ?2 AND author = 'owner' AND emoji = ?3 AND told IS NULL",
            run_key,
            entry_key,
            emoji,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}
