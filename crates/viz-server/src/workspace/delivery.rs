//! What a prompt run sends its segment's session, frozen when it is bound
//! there.
//!
//! The transaction that binds a claimed run to its thread's open segment
//! renders everything the run sends — what it tells of a bot, the history
//! the segment's session is owed, the prompt's already-rendered content
//! blocks, and any interrupted prompt it replays first — and stores it in
//! `runs.delivery`, which a trigger keeps as it was. The turn sends exactly
//! what is stored, so nothing is rendered twice: a replay after a crash, or
//! after the thread's history, referenced files, or bot's files changed,
//! sends the same bytes under the same key.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use viz_acp::{FrozenPrompt, InstructionsDelivery};
use viz_protocol::{EntryId, Prompt, RunId, SegmentId, ThreadId};

use super::{StoredId as _, bots::context::Briefing, runs::Retried, segments::OpenSegment};
use crate::error::Error;

/// What a run sent its segment's session, as `runs.delivery` holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Delivery {
    /// The run's own prompt message.
    pub(super) message: Message,
    /// An interrupted prompt sent again first, under its own key, as the
    /// exact message it was frozen to send when the session it went to is
    /// this one; a different segment gets no replay because the handoff seed
    /// already carries the interrupted prompt.
    pub(super) replay: Option<Message>,
}

/// One prompt message as a session is sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Message {
    /// The prompt's entry: its turn, and the message's idempotency key.
    pub(super) turn: EntryId,
    /// Whether this message's blocks carried the session's pending
    /// fallback instructions.
    pub(super) instructions: InstructionsDelivery,
    /// The exact content blocks the session receives, frozen now.
    pub(super) blocks: FrozenPrompt,
    /// The prompt whose attachments must be materialized for its blocks.
    pub(super) prompt: Prompt,
    /// What this message told the session of the bot, in a bot's home.
    pub(super) bot: Option<Briefed>,
    /// The owner's reactions whose text this message carried; marked told
    /// only when this message is the one the harness takes.
    pub(super) reactions: Vec<ToldReaction>,
}

/// An owner reaction a frozen message tells the bot of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ToldReaction {
    pub(super) entry: EntryId,
    pub(super) emoji: String,
}

/// The bot as a delivery told its session of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::workspace) struct Briefed {
    /// The revision of the bot's repository it read.
    pub(in crate::workspace) revision: String,
    /// The digest of the owner's base instructions and profile it read.
    pub(in crate::workspace) profile: String,
    /// The `MEMORY.md` character budget that rendered its capsule.
    pub(in crate::workspace) memory_chars: usize,
}

impl Briefed {
    /// The briefing a delivery carried for the message the harness took:
    /// a retried message answers with what it was sent, an own message with
    /// what the run was told.
    pub(super) fn delivered(
        delivered: Option<&str>,
        message: Option<&str>,
        replay: Option<&str>,
    ) -> Result<Option<Self>, Error> {
        let bot = match delivered {
            None => return Ok(None),
            Some("own") => message,
            Some("replay") => replay,
            Some(other) => {
                return Err(Error::corrupt(format!(
                    "unknown delivered message kind {other:?}"
                )));
            }
        };
        bot.map(|bot| serde_json::from_str(bot).map_err(Error::corrupt))
            .transpose()
    }
}

/// Whether a run's prompt is led by session instructions and context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Preamble {
    /// Lead with pending instructions, the bot briefing, reactions, and seed.
    Full,
    /// Deliver the prompt verbatim at index 0, with no preamble or briefing.
    Bare,
}

/// A run's prompt rendered from its external inputs before the claim
/// transaction, ready to lead with the database-derived context there.
#[derive(Debug)]
pub(super) struct Draft {
    /// System instructions the live session still owes the harness.
    pub(super) instructions: Option<String>,
    /// The run's own prompt blocks, before context.
    pub(super) message: FrozenPrompt,
    /// What may lead the prompt blocks.
    pub(super) preamble: Preamble,
}

/// Everything rendering and freezing a claimed prompt needs, read before
/// the claim transaction.
#[derive(Debug)]
pub(super) struct ClaimInput {
    /// What the bot's files say, when the thread is a bot's home.
    pub(super) briefing: Option<Briefing>,
    /// The prompt blocks and instructions rendered before the transaction.
    pub(super) draft: Draft,
}

impl Delivery {
    /// Renders and freezes what `run`, whose prompt is entry `entry` and
    /// whose prompt is `prompt`, sends to `segment`, the thread's open one.
    /// `briefing` is what the bot's files say, read before the transaction;
    /// `draft` is what the session's external inputs render to, also read
    /// before the transaction.
    #[expect(
        clippy::too_many_arguments,
        reason = "the claim transaction freezes one run's complete delivery"
    )]
    pub(super) async fn freeze(
        db: &mut SqliteConnection,
        thread: ThreadId,
        segment: SegmentId,
        run: RunId,
        entry: EntryId,
        prompt: Prompt,
        retried: Option<&Retried>,
        briefing: Option<Briefing>,
        draft: Draft,
    ) -> Result<Self, Error> {
        let Draft {
            instructions,
            message,
            preamble,
        } = draft;
        let seed = match preamble {
            Preamble::Full => OpenSegment::owed_seed(db, thread, segment, entry).await?,
            Preamble::Bare => None,
        };
        let (bot, told, reactions) = match (preamble, briefing) {
            (Preamble::Full, Some(briefing)) => {
                let (briefed, told, reactions) = briefing.render(db, run, entry).await?;
                (Some(briefed), told, reactions)
            }
            (Preamble::Full, None) | (Preamble::Bare, _) => (None, None, Vec::new()),
        };
        let context = match preamble {
            Preamble::Full => [told, seed]
                .into_iter()
                .flatten()
                .reduce(|told, seed| format!("{told}\n\n{seed}")),
            Preamble::Bare => None,
        };
        let mut instructions = match preamble {
            Preamble::Full => instructions,
            Preamble::Bare => None,
        };
        let replay = match retried {
            Some(retried) => match Self::of(db, retried.run).await? {
                Some((sent_in, old)) if sent_in == segment => {
                    instructions = None;
                    Some(old.message)
                }
                Some(_) | None => None,
            },
            None => None,
        };
        let instructions_delivery = if instructions.is_some() {
            InstructionsDelivery::Carried
        } else {
            InstructionsDelivery::Omitted
        };
        let mut blocks = message;
        blocks.lead(instructions.as_deref(), context.as_deref());
        Ok(Self {
            message: Message {
                turn: entry,
                instructions: instructions_delivery,
                blocks,
                prompt,
                bot,
                reactions,
            },
            replay,
        })
    }

    /// What `run` was frozen to send, if it was bound and sent anything.
    async fn of(db: &mut SqliteConnection, run: RunId) -> Result<Option<(SegmentId, Self)>, Error> {
        let run_key = run.stored();
        let row = sqlx::query!(
            "SELECT segment AS \"segment!\", delivery AS \"delivery!\" FROM runs
             WHERE id = ?1 AND delivery IS NOT NULL",
            run_key
        )
        .fetch_optional(db)
        .await?;
        row.map(|row| {
            Ok((
                SegmentId::from_stored(&row.segment)?,
                serde_json::from_str(&row.delivery).map_err(Error::corrupt)?,
            ))
        })
        .transpose()
    }
}
