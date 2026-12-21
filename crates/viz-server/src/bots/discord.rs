use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use backon::{BackoffBuilder as _, ExponentialBuilder};
use serenity::{
    all::{
        ChannelId, Client, Context, CreateMessage, EventHandler, GatewayIntents, Http, Message,
        MessageId, Typing, UserId,
    },
    async_trait,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_config::{ExposeSecret as _, SecretString};
use viz_protocol::{ThreadId, TurnOrigin};

use super::{Error, config::DiscordDecl};
use crate::{store::NewTurn, threads::Threads};

pub const DISCORD_MESSAGE_CHARS: usize = 2000;
const NO_REPLY: &str = "NO_REPLY";
const RECONNECT_MIN_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
const DEDUP_CAPACITY: usize = 2048;

#[expect(
    clippy::disallowed_types,
    reason = "brief synchronous in-memory Discord message dedup; never held across await"
)]
type SyncMutex<T> = std::sync::Mutex<T>;

pub(super) fn has_message(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && text != NO_REPLY
}

fn dm_prompt(content: &str, attachment_count: usize) -> Option<&str> {
    if content.trim().is_empty() {
        if attachment_count > 0 {
            tracing::debug!(
                attachments = attachment_count,
                "skipping attachment-only Discord DM"
            );
        }
        None
    } else {
        Some(content)
    }
}

#[derive(Debug, Default)]
struct MessageDedup {
    inner: SyncMutex<MessageDedupInner>,
}

#[derive(Debug, Default)]
struct MessageDedupInner {
    order: VecDeque<MessageId>,
    seen: HashSet<MessageId>,
}

impl MessageDedup {
    fn reserve(&self, id: MessageId) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !inner.seen.insert(id) {
            return false;
        }
        inner.order.push_back(id);
        if inner.order.len() > DEDUP_CAPACITY
            && let Some(evicted) = inner.order.pop_front()
        {
            let _removed = inner.seen.remove(&evicted);
        }
        true
    }

    fn release(&self, id: MessageId) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.seen.remove(&id)
            && let Some(position) = inner.order.iter().position(|seen| *seen == id)
        {
            let _removed = inner.order.remove(position);
        }
    }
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
    dedup: Arc<MessageDedup>,
}

#[derive(Debug, Clone)]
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
            dedup: Arc::new(MessageDedup::default()),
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
            dedup: Arc::clone(&self.dedup),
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
    for part in split_message(text) {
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
pub fn split_message(text: &str) -> Vec<&str> {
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

#[derive(Clone)]
struct Handler {
    owner: UserId,
    connected: Arc<AtomicBool>,
    target: Target,
    dedup: Arc<MessageDedup>,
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
        let Some(content) =
            dm_prompt(&new_message.content, new_message.attachments.len()).map(str::to_owned)
        else {
            return;
        };
        if !self.dedup.reserve(new_message.id) {
            return;
        }
        let reply_to = new_message.channel_id.to_string();
        let input = NewTurn {
            text: content,
            attachments: Vec::new(),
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
            self.dedup.release(new_message.id);
            tracing::warn!(%error, bot = %self.target.bot, "sending Discord turn");
        }
    }
}

fn reconnect_builder() -> ExponentialBuilder {
    ExponentialBuilder::default()
        .with_min_delay(RECONNECT_MIN_DELAY)
        .with_max_delay(RECONNECT_MAX_DELAY)
        .without_max_times()
}

async fn sleep_or_shutdown(delay: Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

async fn connect(token: String, handler: Handler, shutdown: CancellationToken) {
    let bot = handler.target.bot.clone();
    let connected = Arc::clone(&handler.connected);
    let mut backoff = reconnect_builder().build();
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        let builder =
            Client::builder(&token, GatewayIntents::DIRECT_MESSAGES).event_handler(handler.clone());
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
                    let delay = backoff.next().unwrap_or(RECONNECT_MAX_DELAY);
                    if !sleep_or_shutdown(delay, &shutdown).await {
                        return;
                    }
                    continue;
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
        let was_connected = connected.swap(false, Ordering::Relaxed);
        if shutdown.is_cancelled() {
            return;
        }
        if was_connected {
            backoff = reconnect_builder().build();
        }
        let delay = backoff.next().unwrap_or(RECONNECT_MAX_DELAY);
        if !sleep_or_shutdown(delay, &shutdown).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_message_short_text_is_one_chunk() {
        assert_eq!(split_message("hello world"), vec!["hello world"]);
    }

    #[test]
    fn split_message_exact_boundary_is_one_chunk() {
        let text = "a".repeat(DISCORD_MESSAGE_CHARS);
        let parts = split_message(&text);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].len(), DISCORD_MESSAGE_CHARS);
    }

    #[test]
    fn split_message_prefers_newline_boundaries() {
        let first = "a".repeat(1990);
        let text = format!("{first}\n{}", "b".repeat(20));
        let parts = split_message(&text);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], format!("{first}\n"));
        assert_eq!(parts[1], "b".repeat(20));
    }

    #[test]
    fn split_message_is_multibyte_safe() {
        let text = "é".repeat(DISCORD_MESSAGE_CHARS + 1);
        let parts = split_message(&text);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].chars().count(), DISCORD_MESSAGE_CHARS);
        assert_eq!(parts[1], "é");
    }

    #[test]
    fn split_message_skips_whitespace_only_chunks() {
        assert_eq!(split_message("   \n\t "), Vec::<&str>::new());
        let long = " ".repeat(DISCORD_MESSAGE_CHARS + 1);
        assert_eq!(split_message(&long), Vec::<&str>::new());
    }

    #[test]
    fn no_reply_and_empty_replies_are_suppressed() {
        assert!(!has_message("NO_REPLY"));
        assert!(!has_message("  NO_REPLY \n"));
        assert!(!has_message(""));
        assert!(!has_message("   \n "));
        assert!(has_message("hello"));
    }

    #[test]
    fn attachment_only_and_blank_dms_are_skipped() {
        assert_eq!(dm_prompt("", 1), None);
        assert_eq!(dm_prompt("   \n", 2), None);
        assert_eq!(dm_prompt("hello", 0), Some("hello"));
    }

    #[test]
    fn message_dedup_reserves_releases_and_evicts_oldest() {
        let dedup = MessageDedup::default();
        let first = MessageId::new(1);
        assert!(dedup.reserve(first));
        assert!(!dedup.reserve(first));
        dedup.release(first);
        assert!(dedup.reserve(first));
        for raw in 2..=(u64::try_from(DEDUP_CAPACITY).expect("capacity") + 2) {
            assert!(dedup.reserve(MessageId::new(raw)));
        }
        assert!(
            dedup.reserve(MessageId::new(2)),
            "evicted old messages may be seen again"
        );
    }
}
