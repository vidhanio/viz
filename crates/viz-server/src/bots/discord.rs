use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use serenity::{
    all::{
        ChannelId, Client, Context, CreateMessage, EventHandler, GatewayIntents, Http, Message,
        Typing, UserId,
    },
    async_trait,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_config::{ExposeSecret as _, SecretString};
use viz_protocol::{Prompt, ThreadId, TurnOrigin};

use super::{Error, config::DiscordDecl};
use crate::threads::{Threads, TurnInput};

pub const DISCORD_MESSAGE_CHARS: usize = 2000;
const NO_REPLY: &str = "NO_REPLY";

pub(super) fn has_message(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && text != NO_REPLY
}

/// A live Discord typing indicator; dropping it stops the indicator.
#[derive(Debug)]
pub struct TypingGuard(Option<Typing>);

impl Drop for TypingGuard {
    fn drop(&mut self) {
        if let Some(typing) = self.0.take() {
            let _stopped = typing.stop();
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Bridge {
    token: SecretString,
    owner: UserId,
    pub(super) http: Arc<Http>,
    connected: Arc<AtomicBool>,
}

pub(super) struct Target {
    pub(super) bot: String,
    pub(super) thread: ThreadId,
    pub(super) threads: Threads,
}

impl Bridge {
    pub(super) fn new(handle: &str, declaration: &DiscordDecl) -> Result<Option<Self>, Error> {
        let owner: UserId = declaration
            .owner
            .parse()
            .map_err(|error| Error::bot(handle, format!("Discord owner: {error}")))?;
        let token = match declaration.token.resolve() {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(
                    %error,
                    bot = %handle,
                    "Discord credentials unavailable; disabling bridge"
                );
                return Ok(None);
            }
        };
        let http = Arc::new(Http::new(token.expose_secret()));
        Ok(Some(Self {
            token,
            owner,
            http,
            connected: Arc::new(AtomicBool::new(false)),
        }))
    }

    pub(super) fn connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub(super) fn typing(&self, channel: &str) -> Option<TypingGuard> {
        let channel = channel.parse::<ChannelId>().ok()?;
        Some(TypingGuard(Some(self.http.start_typing(channel))))
    }

    pub(super) fn start(&self, target: Target, shutdown: CancellationToken, tasks: &TaskTracker) {
        let handler = Handler {
            owner: self.owner,
            connected: Arc::clone(&self.connected),
            target,
        };
        let token = self.token.expose_secret().to_owned();
        tasks.spawn(async move { connect(token, handler, shutdown).await });
    }
}

/// Rejects a reply target that is not a nonzero Discord channel id.
pub(super) fn validate_channel(handle: &str, channel: &str) -> Result<(), Error> {
    channel.parse::<ChannelId>().map(|_| ()).map_err(|error| {
        Error::bot(
            handle,
            format!("invalid Discord channel {channel:?}: {error}"),
        )
    })
}

/// Posts `answer` to `channel` in chunks, skipping empty replies and
/// `NO_REPLY`.
///
/// # Errors
/// Returns an error when the channel ID is invalid or a post fails.
pub async fn deliver_answer(http: &Http, channel: &str, answer: &str) -> Result<(), String> {
    let text = answer.trim();
    if !has_message(text) {
        return Ok(());
    }
    let channel = channel
        .parse::<ChannelId>()
        .map_err(|error| format!("invalid Discord channel {channel:?}: {error}"))?;
    for part in chunks(text) {
        channel
            .send_message(http, CreateMessage::new().content(part))
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Splits `text` at Discord's limit, preferring newlines and skipping blank
/// chunks.
#[must_use]
pub fn chunks(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let cut = rest
            .char_indices()
            .nth(DISCORD_MESSAGE_CHARS)
            .map_or(rest.len(), |(at, _)| at);
        let end = if cut == rest.len() {
            cut
        } else {
            rest[..cut].rfind('\n').map_or(cut, |newline| newline + 1)
        };
        let (part, after) = rest.split_at(end);
        if !part.trim().is_empty() {
            parts.push(part);
        }
        rest = after;
    }
    parts
}

struct Handler {
    owner: UserId,
    connected: Arc<AtomicBool>,
    target: Target,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _context: Context, _ready: serenity::all::Ready) {
        self.connected.store(true, Ordering::Relaxed);
    }

    async fn message(&self, _context: Context, new_message: Message) {
        if new_message.guild_id.is_some()
            || new_message.author.bot
            || new_message.author.id != self.owner
        {
            return;
        }
        let reply_to = new_message.channel_id.to_string();
        let input = TurnInput {
            prompt: Prompt {
                text: new_message.content,
                attachments: Vec::new(),
            },
            origin: TurnOrigin::Discord,
            reply_to: Some(reply_to),
            turn_id: None,
        };
        if let Err(error) = self
            .target
            .threads
            .send(self.target.thread.clone(), input)
            .await
        {
            tracing::warn!(%error, bot = %self.target.bot, "queueing Discord turn");
        }
    }
}

async fn connect(token: String, handler: Handler, shutdown: CancellationToken) {
    let bot = handler.target.bot.clone();
    let connected = Arc::clone(&handler.connected);
    let builder = Client::builder(&token, GatewayIntents::DIRECT_MESSAGES).event_handler(handler);
    let mut client = tokio::select! {
        biased;
        () = shutdown.cancelled() => {
            connected.store(false, Ordering::Relaxed);
            return;
        }
        built = builder => match built {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, %bot, "connecting Discord");
                return;
            }
        }
    };
    let shards = Arc::clone(&client.shard_manager);
    tokio::select! {
        result = client.start() => if let Err(error) = result {
            tracing::warn!(%error, %bot, "Discord connection ended");
        },
        () = shutdown.cancelled() => shards.shutdown_all().await,
    }
    connected.store(false, Ordering::Relaxed);
}
