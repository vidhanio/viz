//! Discord, through serenity: one gateway connection per bot application.

use std::{str::FromStr, sync::Arc};

use secrecy::{ExposeSecret as _, SecretString};
use serenity::{
    all::{
        ChannelId as DiscordChannel, Context, CreateMessage, EventHandler, GatewayIntents, Http,
        HttpError, Message, Nonce, Ready, UserId,
    },
    async_trait,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{ChannelId, Command, DirectMessage, Event, MessageId, SendError};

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

/// The most characters one Discord message holds.
pub const MESSAGE_CHARS: usize = 2000;

/// Splits `text` into the messages Discord can hold, in order: each at most
/// [`MESSAGE_CHARS`] characters, broken after a newline where there is one.
/// Joined, they are `text`.
#[must_use]
pub fn parts(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let limit = rest
            .char_indices()
            .nth(MESSAGE_CHARS)
            .map_or(rest.len(), |(index, _)| index);
        let end = if limit == rest.len() {
            limit
        } else {
            rest[..limit]
                .rfind('\n')
                .map_or(limit, |newline| newline + 1)
        };
        let (part, after) = rest.split_at(end);
        parts.push(part);
        rest = after;
    }
    parts
}

/// Connects the bot with `token`, sends `events` its `owner`'s direct
/// messages and carries out `commands` until `closing`, or until the
/// connection fails.
///
/// # Errors
/// Returns why the connection could not start, or why it ended.
pub async fn connect(
    token: &SecretString,
    owner: Owner,
    events: mpsc::UnboundedSender<Event>,
    commands: mpsc::UnboundedReceiver<Command>,
    closing: CancellationToken,
) -> Result<(), Error> {
    let intents = GatewayIntents::DIRECT_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    let mut client = serenity::Client::builder(token.expose_secret(), intents)
        .event_handler(Handler { owner, events })
        .await?;
    let shards = Arc::clone(&client.shard_manager);
    let http = Arc::clone(&client.http);
    tokio::select! {
        started = client.start() => Ok(started?),
        () = serve(&http, commands) => Ok(()),
        () = closing.cancelled() => {
            shards.shutdown_all().await;
            Ok(())
        }
    }
}

/// Carries out `commands` in order until their sender is gone.
async fn serve(http: &Http, mut commands: mpsc::UnboundedReceiver<Command>) {
    while let Some(command) = commands.recv().await {
        match command {
            Command::Send {
                channel,
                text,
                nonce,
                sent,
            } => {
                let result = send(http, &channel, text, nonce).await;
                if sent.send(result).is_err() {
                    tracing::debug!("a send's outcome arrived after its asker left");
                }
            }
            Command::Typing { channel } => {
                if let Err(error) = typing(http, &channel).await {
                    tracing::debug!(%error, "showing typing");
                }
            }
        }
    }
}

/// Discord's ID for `channel`.
fn discord_channel(channel: &ChannelId) -> Result<DiscordChannel, SendError> {
    channel
        .as_str()
        .parse()
        .map(DiscordChannel::new)
        .map_err(|_bad| SendError::Refused(format!("channel {channel} is not a Discord ID")))
}

async fn typing(http: &Http, channel: &ChannelId) -> Result<(), SendError> {
    discord_channel(channel)?
        .broadcast_typing(http)
        .await
        .map_err(|error| SendError::Unanswered(error.to_string()))
}

async fn send(
    http: &Http,
    channel: &ChannelId,
    text: String,
    nonce: String,
) -> Result<MessageId, SendError> {
    let channel = discord_channel(channel)?;
    let message = CreateMessage::new()
        .content(text)
        .nonce(Nonce::String(nonce))
        .enforce_nonce(true);
    channel
        .send_message(http, message)
        .await
        .map(|sent| MessageId::new(sent.id.to_string()))
        .map_err(|error| {
            let refused = matches!(
                &error,
                serenity::Error::Http(HttpError::UnsuccessfulRequest(response))
                    if response.status_code.is_client_error()
            );
            if refused {
                SendError::Refused(error.to_string())
            } else {
                SendError::Unanswered(error.to_string())
            }
        })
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{MESSAGE_CHARS, parts};

    proptest! {
        /// Parts are non-empty, within Discord's limit, join back into the
        /// text, and break after a newline whenever the part before has one.
        #[test]
        fn parts_hold_the_text_within_the_limit(
            text in "(?s)[a-zé\n ]{0,5000}",
        ) {
            let parts = parts(&text);
            prop_assert_eq!(parts.concat(), text.clone());
            for (index, part) in parts.iter().enumerate() {
                prop_assert!(!part.is_empty());
                prop_assert!(part.chars().count() <= MESSAGE_CHARS);
                let last = index + 1 == parts.len();
                if !last && part.contains('\n') {
                    prop_assert!(part.ends_with('\n'), "a part broke mid-line: {part:?}");
                }
            }
        }
    }
}
