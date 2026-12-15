//! A bot's quote-replies to messages in its home. A reply is its own entry,
//! quoting the start of the message it answers, and, when that message came
//! from Discord, outbox parts that quote it there, committed together and
//! sent at once, ahead of the run's final answer.

use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{BotHandle, EntryData, EntryId, MessageRef, RunId, ThreadId};

use super::{
    super::{
        StoredId as _, Workspace, db::Tx, dirty::Work, entry_store, runs, transcript::PreparedEntry,
    },
    reactions::{Addressed, addressed},
};
use crate::{error::Error, rpc::AgentAuthority};

/// The longest reply, in bytes.
const REPLY_BYTES: usize = 16 * 1024;

/// The most of a message a reply quotes.
const QUOTE_CHARS: usize = 100;

impl Workspace {
    /// Has `bot` reply `text` to `message` in its home, or to the latest
    /// message it was sent, and on Discord too when that message came from
    /// there.
    pub(crate) async fn reply(
        &self,
        bot: BotHandle,
        message: Option<MessageRef>,
        text: String,
        authority: AgentAuthority,
    ) -> Result<(), Error> {
        let text = text.trim().to_owned();
        if text.is_empty() || text.len() > REPLY_BYTES {
            return Err(Error::invalid(format!(
                "a reply is 1 to {REPLY_BYTES} bytes"
            )));
        }
        self.db
            .write(move |mut tx| async move {
                authority.authorize(&mut tx).await?;
                if let Some(run) = authority.run
                    && runs::is_silent(&mut tx, run).await?
                {
                    return Err(Error::invalid("a silent flush turn cannot send a reply"));
                }
                let run = authority
                    .run
                    .ok_or_else(|| Error::corrupt("a reply has no running turn"))?;
                let Addressed { home, entry: to } = addressed(&mut tx, &bot, message).await?;
                let reply = EntryData::Reply {
                    to: EntryId::from_stored(&to)?,
                    quote: quote(&mut tx, &to).await?,
                    text,
                };
                let entry = PreparedEntry::inline(EntryId::new(), &reply)?
                    .insert(&mut tx, ThreadId::from_stored(&home)?, None)
                    .await?;
                let EntryData::Reply { text, .. } = reply else {
                    return tx.commit(());
                };
                queue_reply(&mut tx, run, &to, entry, &text).await?;
                tx.commit(())
            })
            .await
    }
}

/// The start of the message stored as entry `to`: its first line of text,
/// cut short.
async fn quote(db: &mut SqliteConnection, to: &[u8]) -> Result<String, Error> {
    let data = sqlx::query_scalar!("SELECT data FROM entries WHERE id = ?1", to)
        .fetch_one(&mut *db)
        .await?;
    let text = match entry_store::decode(data.as_bytes())? {
        EntryData::Prompt { prompt, .. } => prompt.display_text(),
        EntryData::Run(end) => end.answer.unwrap_or_default(),
        EntryData::Reply { text, .. } | EntryData::TaskResult { text, .. } => text,
        EntryData::Transcript(entry) => {
            if let viz_protocol::Body::Text(segment) = entry.body {
                segment.text
            } else {
                String::new()
            }
        }
        EntryData::Continued | EntryData::Resumed => String::new(),
    };
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut quote: String = line.chars().take(QUOTE_CHARS).collect();
    if quote.len() < line.len() {
        quote.push('…');
    }
    Ok(quote)
}

/// Queues `entry`'s reply to the owner's Discord message `to`, if `to` is
/// one, in parts that each quote it.
async fn queue_reply(
    tx: &mut Tx,
    run: RunId,
    to: &[u8],
    entry: EntryId,
    text: &str,
) -> Result<(), Error> {
    let destination = sqlx::query!(
        "SELECT d.bot, m.message, m.channel FROM runs r
         JOIN discord_destinations d ON d.run = r.id
         JOIN discord_messages m ON m.bot = d.bot AND m.message = d.message
         WHERE r.prompt_entry = ?1 AND r.kind = 'message'",
        to
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(destination) = destination else {
        return Ok(());
    };
    let entry_key = entry.stored();
    let run_key = run.stored();
    for (part, text) in viz_platform::discord::parts(text).into_iter().enumerate() {
        let id = Uuid::now_v7();
        let id_key = id.as_bytes().as_slice();
        let part = i64::try_from(part).map_err(Error::corrupt)?;
        sqlx::query!(
            "INSERT INTO discord_outbox (id, bot, answers, part, channel, text, run, entry, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'reply')",
            id_key,
            destination.bot,
            destination.message,
            part,
            destination.channel,
            text,
            run_key.as_slice(),
            entry_key
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.work(Work::Outbox);
    }
    Ok(())
}
