//! Bots' chat platforms.
//!
//! Each bot account connects as one task, which hands its owner's direct
//! messages to the server and ignores everything else: servers, other
//! people, and its own messages. The server owns what happens to them.

pub mod discord;

use std::fmt;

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
}

/// What a connection reports to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The connection is up; messages may follow.
    Connected,
    /// The owner wrote to the bot.
    Message(DirectMessage),
}
