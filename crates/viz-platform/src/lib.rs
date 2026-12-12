//! Bots' chat platforms.
//!
//! Each bot account connects as one task, which hands its owner's direct
//! messages, and reactions in that conversation, to the server and ignores
//! everything else: servers, other people, and its own messages. The
//! server owns what happens to them.

pub mod discord;

use std::fmt;

use tokio::sync::oneshot;

/// A platform's own ID for a message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(String);

/// A platform's own ID for a direct-message conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelId(String);

macro_rules! text_id {
    ($($name:ident),*) => {$(
        impl $name {
            /// Wraps the platform's ID as it spells it.
            #[must_use]
            pub const fn new(id: String) -> Self {
                Self(id)
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    )*};
}

text_id!(MessageId, ChannelId);

/// A direct message from a bot's owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectMessage {
    pub id: MessageId,
    pub channel: ChannelId,
    pub text: String,
    /// The files the owner attached, in their order.
    pub attachments: Vec<Attachment>,
}

/// Most bytes of attachments one direct message brings in; files beyond it
/// are [`Attachment::Missed`].
pub const ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// A file attached to a direct message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attachment {
    /// Downloaded whole.
    Received {
        name: String,
        mime: String,
        bytes: Vec<u8>,
    },
    /// Not brought in, and why: too large, or the download failed.
    Missed { name: String, reason: String },
}

/// A reaction added to or removed from a message in a direct-message
/// conversation, by the owner or the bot itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub message: MessageId,
    pub emoji: String,
    pub by: Reactor,
    pub change: ReactionChange,
}

/// Who reacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reactor {
    Owner,
    /// The bot itself: the echo of its own reaction.
    Bot,
}

/// Whether a reaction was added or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionChange {
    Added,
    Removed,
}

/// What a connection reports to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The connection is up; messages may follow.
    Connected,
    /// The owner wrote to the bot.
    Message(DirectMessage),
    /// The owner, or the bot, reacted to a message in their conversation.
    Reaction(Reaction),
}

/// What the server asks a connection to do.
#[derive(Debug)]
pub enum Command {
    /// Sends `text` to `channel`, quoting `reply_to` when it replies to a
    /// message there. Sending again with the same `nonce` soon after
    /// returns the message sent first instead of a second one.
    Send {
        channel: ChannelId,
        reply_to: Option<MessageId>,
        text: String,
        nonce: String,
        sent: oneshot::Sender<Result<MessageId, SendError>>,
    },
    /// Shows the bot typing in `channel` for the next few seconds.
    Typing { channel: ChannelId },
    /// Adds the bot's `emoji` reaction to `message` in `channel`. Adding
    /// one already there changes nothing, so it may be repeated.
    React {
        channel: ChannelId,
        message: MessageId,
        emoji: String,
        done: oneshot::Sender<Result<(), SendError>>,
    },
}

/// Why a message may not have been sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The platform refused it: it was not sent.
    #[error("refused: {0}")]
    Refused(String),
    /// The request did not get an answer: it may have been sent.
    #[error("{0}")]
    Unanswered(String),
}
