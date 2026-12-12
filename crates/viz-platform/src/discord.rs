//! Discord, through serenity: one gateway connection per bot application.

use std::{str::FromStr, sync::Arc};

use secrecy::{ExposeSecret as _, SecretString};
use serenity::{
    all::{Context, EventHandler, GatewayIntents, Message, Ready, UserId},
    async_trait,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{ChannelId, DirectMessage, Event, MessageId};

/// The Discord user whose direct messages a bot accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner(UserId);

impl FromStr for Owner {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        match text.parse::<u64>() {
            Ok(id) if id != 0 => Ok(Self(UserId::new(id))),
            Ok(_) | Err(_) => Err(Error::Owner(text.to_owned())),
        }
    }
}

/// Why a Discord connection could not start or ended.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("owner {0:?} is not a Discord user ID")]
    Owner(String),
    #[error(transparent)]
    Discord(#[from] serenity::Error),
}

/// Connects the bot with `token`, and sends `events` its `owner`'s direct
/// messages until `closing`, or until the connection fails.
///
/// # Errors
/// Returns why the connection could not start, or why it ended.
pub async fn connect(
    token: &SecretString,
    owner: Owner,
    events: mpsc::UnboundedSender<Event>,
    closing: CancellationToken,
) -> Result<(), Error> {
    let intents = GatewayIntents::DIRECT_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    let mut client = serenity::Client::builder(token.expose_secret(), intents)
        .event_handler(Handler { owner, events })
        .await?;
    let shards = Arc::clone(&client.shard_manager);
    tokio::select! {
        started = client.start() => Ok(started?),
        () = closing.cancelled() => {
            shards.shutdown_all().await;
            Ok(())
        }
    }
}

/// Passes the owner's direct messages on, and nothing else.
struct Handler {
    owner: Owner,
    events: mpsc::UnboundedSender<Event>,
}

impl Handler {
    fn send(&self, event: Event) {
        if self.events.send(event).is_err() {
            tracing::debug!("a Discord event arrived after its server stopped listening");
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _: Context, _: Ready) {
        self.send(Event::Connected);
    }

    async fn message(&self, _: Context, new_message: Message) {
        let from_owner = new_message.author.id == self.owner.0 && !new_message.author.bot;
        if new_message.guild_id.is_some() || !from_owner {
            return;
        }
        self.send(Event::Message(DirectMessage {
            id: MessageId::new(new_message.id.to_string()),
            channel: ChannelId::new(new_message.channel_id.to_string()),
            text: new_message.content,
        }));
    }
}
