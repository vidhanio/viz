//! Bots' Discord connections.
//!
//! One task owns every connection. Whenever it looks, and at least every
//! [`POLL`], it reads each bot's `[discord]` table, keeps one connection
//! per account that resolves, and restarts one whose account changed. A
//! connection that fails is retried after a pause that grows until it
//! connects again. Connections are live state only: nothing about them is
//! stored.

use std::{collections::BTreeMap, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, DropGuard};
use viz_config::Secret;
use viz_platform::{Attachment, ChannelId, Command, DirectMessage, Event, discord::Owner};
use viz_protocol::{
    BotHandle, DiscordConnection, DiscordSettings, Prompt, PromptAttachment, ThreadId, TokenSource,
};

use super::{
    super::{Change, StoredId, Work, Workspace, runs},
    outbox::Current,
};
use crate::error::Error;

/// The longest the owner goes without rereading bots' settings.
const POLL: Duration = Duration::from_secs(60);

/// The pause after a connection first fails; each failure after doubles it.
const FIRST_PAUSE: Duration = Duration::from_secs(5);

/// How often the bot shows itself typing while it answers; Discord shows
/// it for ten seconds.
const TYPING: Duration = Duration::from_secs(8);

/// The longest pause between attempts to connect.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

/// A `[discord]` table as the bot's files spell it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiscordFile {
    token: Secret,
    owner: String,
}

impl DiscordFile {
    pub(super) fn wire(&self) -> DiscordSettings {
        DiscordSettings {
            owner: self.owner.clone(),
            token: match &self.token {
                Secret::Inline(_) => TokenSource::Inline,
                Secret::File { file } => TokenSource::File {
                    path: file.display().to_string(),
                },
                Secret::Env { env } => TokenSource::Env { name: env.clone() },
            },
        }
    }

    /// The account the table names, its token read now.
    fn account(&self) -> Result<Account, String> {
        let owner = self.owner.parse().map_err(|error| format!("{error}"))?;
        let token = self
            .token
            .resolve()
            .map_err(|error| format!("token: {error}"))?;
        Ok(Account { token, owner })
    }
}

/// A Discord application, and the user whose messages it accepts.
#[derive(Clone)]
pub(crate) struct Account {
    pub(crate) token: SecretString,
    pub(crate) owner: Owner,
}

impl PartialEq for Account {
    fn eq(&self, other: &Self) -> bool {
        self.owner == other.owner && self.token.expose_secret() == other.token.expose_secret()
    }
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// One connection attempt, until `closing` or until it fails.
pub(crate) type Connection = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// How the server connects a bot's account: Discord itself, or a stand-in.
pub(crate) trait Connector: fmt::Debug + Send + Sync {
    /// Connects `account`, sending `events` what it reports and carrying out
    /// `commands`.
    fn connect(
        &self,
        account: Account,
        events: mpsc::UnboundedSender<Event>,
        commands: mpsc::UnboundedReceiver<Command>,
        closing: CancellationToken,
    ) -> Connection;
}

/// Connects through Discord's gateway.
#[derive(Debug)]
pub(crate) struct Discord;

impl Connector for Discord {
    fn connect(
        &self,
        account: Account,
        events: mpsc::UnboundedSender<Event>,
        commands: mpsc::UnboundedReceiver<Command>,
        closing: CancellationToken,
    ) -> Connection {
        Box::pin(async move {
            viz_platform::discord::connect(&account.token, account.owner, events, commands, closing)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

/// The connections' owner, for others to ask.
pub(crate) struct Platforms {
    asks: mpsc::UnboundedSender<Ask>,
}

/// What the owner is asked.
pub(crate) enum Ask {
    /// How each bot's connection is doing, its settings read first.
    Connections {
        reply: oneshot::Sender<BTreeMap<BotHandle, DiscordConnection>>,
    },
}

impl Platforms {
    pub(in crate::workspace) fn new() -> (Self, mpsc::UnboundedReceiver<Ask>) {
        let (asks, inbox) = mpsc::unbounded_channel();
        (Self { asks }, inbox)
    }

    /// How each bot's connection is doing; none while the server stops.
    pub(crate) async fn connections(&self) -> BTreeMap<BotHandle, DiscordConnection> {
        let (reply, connections) = oneshot::channel();
        if self.asks.send(Ask::Connections { reply }).is_err() {
            return BTreeMap::new();
        }
        connections.await.unwrap_or_default()
    }
}

/// A bot's connection, as its owner keeps it.
enum Link {
    /// Its task runs until the guard drops.
    Running {
        account: Account,
        generation: u64,
        connection: DiscordConnection,
        _stop: DropGuard,
    },
    /// Its table names no usable account.
    Unusable { error: String },
}

impl Link {
    fn connection(&self) -> DiscordConnection {
        match self {
            Self::Running { connection, .. } => connection.clone(),
            Self::Unusable { error } => DiscordConnection::Failed {
                error: error.clone(),
            },
        }
    }
}

/// What a connection's task tells the owner, tagged with its bot and
/// generation, so a replaced connection's late reports are ignored.
struct Report {
    bot: BotHandle,
    generation: u64,
    kind: ReportKind,
}

enum ReportKind {
    Event(Event),
    Failed { error: String },
}

/// The connections the owner runs, and what it needs to start more.
struct Links {
    by_bot: BTreeMap<BotHandle, Link>,
    generations: u64,
    reports: mpsc::UnboundedSender<Report>,
    connector: Arc<dyn Connector>,
}

impl Workspace {
    /// Keeps each bot's Discord connection, and answers `asks`, until the
    /// server closes.
    pub(in crate::workspace) async fn run_platforms(
        self: Arc<Self>,
        connector: Arc<dyn Connector>,
        mut asks: mpsc::UnboundedReceiver<Ask>,
    ) {
        let (reports, mut inbox) = mpsc::unbounded_channel();
        let mut links = Links {
            by_bot: BTreeMap::new(),
            generations: 0,
            reports,
            connector,
        };
        loop {
            self.reconcile_links(&mut links).await;
            let tick = tokio::time::sleep(POLL);
            tokio::pin!(tick);
            loop {
                tokio::select! {
                    () = self.closing.cancelled() => return,
                    () = &mut tick => break,
                    Some(ask) = asks.recv() => match ask {
                        Ask::Connections { reply } => {
                            self.reconcile_links(&mut links).await;
                            let connections = links
                                .by_bot
                                .iter()
                                .map(|(bot, link)| (bot.clone(), link.connection()))
                                .collect();
                            if reply.send(connections).is_err() {
                                tracing::debug!("a connections request was dropped");
                            }
                        }
                    },
                    Some(report) = inbox.recv() => self.report(&mut links, report).await,
                }
            }
        }
    }

    /// Starts, restarts and stops connections to match bots' settings now.
    async fn reconcile_links(self: &Arc<Self>, links: &mut Links) {
        let settings = match self.bots.settings().await {
            Ok(settings) => settings,
            Err(error) => {
                tracing::warn!(%error, "reading bots' settings for their connections");
                return;
            }
        };
        let mut wanted = BTreeMap::new();
        for (bot, settings) in settings {
            if let Some(discord) = settings.discord {
                wanted.insert(bot, discord.account());
            }
        }
        links.by_bot.retain(|bot, _| wanted.contains_key(bot));
        for (bot, account) in wanted {
            let account = match account {
                Ok(account) => account,
                Err(error) => {
                    links.by_bot.insert(bot, Link::Unusable { error });
                    continue;
                }
            };
            if let Some(Link::Running {
                account: running, ..
            }) = links.by_bot.get(&bot)
                && *running == account
            {
                continue;
            }
            let link = self.start_link(links, bot.clone(), account);
            links.by_bot.insert(bot, link);
        }
    }

    fn start_link(self: &Arc<Self>, links: &mut Links, bot: BotHandle, account: Account) -> Link {
        links.generations += 1;
        let generation = links.generations;
        let stop = self.closing.child_token();
        let task = LinkTask {
            workspace: Arc::clone(self),
            connector: Arc::clone(&links.connector),
            account: account.clone(),
            bot,
            generation,
            reports: links.reports.clone(),
            stop: stop.clone(),
        };
        let changes = [self.subscribe(), self.subscribe()];
        self.jobs.spawn(task.run(changes));
        Link::Running {
            account,
            generation,
            connection: DiscordConnection::Connecting,
            _stop: stop.drop_guard(),
        }
    }

    async fn report(&self, links: &mut Links, report: Report) {
        let Some(Link::Running {
            generation,
            connection,
            ..
        }) = links.by_bot.get_mut(&report.bot)
        else {
            return;
        };
        if *generation != report.generation {
            return;
        }
        match report.kind {
            ReportKind::Event(Event::Connected) => *connection = DiscordConnection::Connected,
            ReportKind::Failed { error } => *connection = DiscordConnection::Failed { error },
            ReportKind::Event(Event::Message(message)) => {
                self.receive_direct_message(&report.bot, message).await;
            }
            ReportKind::Event(Event::Reaction(reaction)) => {
                let message = reaction.message.clone();
                if let Err(error) = self.receive_reaction(&report.bot, reaction).await {
                    tracing::warn!(%error, bot = %report.bot, %message, "receiving a reaction");
                }
            }
        }
    }
}

/// One bot's connection and its deliveries, run as its own task.
struct LinkTask {
    workspace: Arc<Workspace>,
    connector: Arc<dyn Connector>,
    account: Account,
    bot: BotHandle,
    generation: u64,
    reports: mpsc::UnboundedSender<Report>,
    stop: CancellationToken,
}

impl LinkTask {
    /// Keeps the connection, sends the bot's outbox through it, and shows the
    /// bot typing while it answers, until `stop`. Each of `changes` is
    /// subscribed before what it wakes is first read.
    async fn run(self, changes: [broadcast::Receiver<Change>; 2]) {
        let [delivery_changes, typing_changes] = changes;
        let (current, deliveries) = watch::channel(None);
        let typing = deliveries.clone();
        tokio::join!(
            self.connect(&current),
            self.workspace
                .deliver(&self.bot, delivery_changes, deliveries, &self.stop),
            self.workspace
                .keep_typing(&self.bot, typing_changes, typing, &self.stop),
        );
    }

    /// Connects, and connects again after each failure, until `stop`,
    /// publishing each connection's commands as `current`.
    async fn connect(&self, current: &watch::Sender<Option<mpsc::UnboundedSender<Command>>>) {
        let mut pause = FIRST_PAUSE;
        loop {
            let (events, mut inbox) = mpsc::unbounded_channel();
            let (commands, orders) = mpsc::unbounded_channel();
            current.send_replace(Some(commands));
            let mut connection =
                self.connector
                    .connect(self.account.clone(), events, orders, self.stop.clone());
            let ended = loop {
                tokio::select! {
                    ended = &mut connection => break ended,
                    Some(event) = inbox.recv() => {
                        if event == Event::Connected {
                            pause = FIRST_PAUSE;
                        }
                        self.report(ReportKind::Event(event));
                    }
                }
            };
            current.send_replace(None);
            while let Ok(event) = inbox.try_recv() {
                self.report(ReportKind::Event(event));
            }
            if self.stop.is_cancelled() {
                return;
            }
            let error = ended
                .err()
                .unwrap_or_else(|| "the connection ended".to_owned());
            tracing::warn!(bot = %self.bot, %error, "a Discord connection failed");
            self.report(ReportKind::Failed { error });
            tokio::select! {
                () = self.stop.cancelled() => return,
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    fn report(&self, kind: ReportKind) {
        let sent = self.reports.send(Report {
            bot: self.bot.clone(),
            generation: self.generation,
            kind,
        });
        if sent.is_err() {
            tracing::debug!(bot = %self.bot, "a connection reported after its owner stopped");
        }
    }
}

impl Workspace {
    /// Queues `message` from `bot`'s owner in `bot`'s home, once however
    /// often the platform repeats it. A message that cannot be queued is
    /// logged and dropped; the platform does not resend it.
    async fn receive_direct_message(&self, bot: &BotHandle, message: DirectMessage) {
        let id = message.id.clone();
        if let Err(error) = self.queue_direct_message(bot, message).await {
            tracing::warn!(%error, %bot, message = %id, "receiving a direct message");
        }
    }

    async fn queue_direct_message(
        &self,
        bot: &BotHandle,
        message: DirectMessage,
    ) -> Result<(), Error> {
        let home = self.bot_home(bot.clone()).await?;
        let DirectMessage {
            id,
            channel,
            text,
            attachments,
        } = message;
        // Stored before the transaction that queues the run; one this
        // message never needed, being a repeat, is collected unreferenced.
        let prompt = self.stage_attachments(Prompt::new(text), attachments).await;
        let bot = bot.to_string();
        let id = id.to_string();
        let channel = channel.to_string();
        self.db
            .write(async move |tx| {
                let seen = sqlx::query_scalar!(
                    "SELECT 1 AS \"seen: i64\" FROM discord_messages
                     WHERE bot = ?1 AND message = ?2",
                    bot,
                    id
                )
                .fetch_optional(&mut **tx)
                .await?;
                if seen.is_some() {
                    return Ok(());
                }
                sqlx::query!(
                    "INSERT INTO discord_messages (bot, message, channel) VALUES (?1, ?2, ?3)",
                    bot,
                    id,
                    channel
                )
                .execute(&mut **tx)
                .await?;
                let run = runs::enqueue_message(tx, home, &prompt).await?;
                let run_key = run.stored();
                sqlx::query!(
                    "INSERT INTO discord_destinations (run, bot, message) VALUES (?1, ?2, ?3)",
                    run_key,
                    bot,
                    id
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
    }
}

impl Workspace {
    /// Adds `attachments` to `prompt` as stored blobs, and a note for each
    /// one that did not come in, so the bot knows it was sent.
    async fn stage_attachments(&self, mut prompt: Prompt, attachments: Vec<Attachment>) -> Prompt {
        for attachment in attachments {
            let missed = match attachment {
                Attachment::Received { name, mime, bytes } => {
                    match self.put_blob(name.clone(), mime.clone(), bytes).await {
                        Ok(stored) => {
                            prompt.append_attachment(PromptAttachment {
                                id: stored.reference.blob,
                                name,
                                mime,
                            });
                            continue;
                        }
                        Err(error) => (name, viz_rpc::report(&error)),
                    }
                }
                Attachment::Missed { name, reason } => (name, reason),
            };
            let (name, reason) = missed;
            prompt.append_paragraph(&format!(
                "(The owner attached {name}, which did not come in: {reason}.)"
            ));
        }
        prompt
    }
}

/// Whether a bot's home is answering a direct message.
enum Answering {
    /// It has no home yet.
    Homeless,
    /// Its home is not running a message's work.
    Idle { home: ThreadId },
    /// Its home is running work that answers a message in `channel`.
    In { home: ThreadId, channel: String },
}

impl Workspace {
    /// Shows `bot` typing in a DM while its home works on answering it,
    /// until `stop`. `changes` is subscribed before the first look.
    async fn keep_typing(
        &self,
        bot: &BotHandle,
        mut changes: broadcast::Receiver<Change>,
        current: Current,
        stop: &CancellationToken,
    ) {
        loop {
            let answering = match self.answering(bot).await {
                Ok(answering) => answering,
                Err(error) => {
                    tracing::warn!(%error, %bot, "reading whether a bot is answering");
                    tokio::select! {
                        () = stop.cancelled() => return,
                        () = tokio::time::sleep(TYPING) => continue,
                    }
                }
            };
            let (wake, refresh) = match answering {
                Answering::Homeless => (Work::Dreams, None),
                Answering::Idle { home } => (Work::Thread(home), None),
                Answering::In { home, channel } => {
                    show_typing(&current, bot, channel);
                    (Work::Thread(home), Some(TYPING))
                }
            };
            let wakes = [wake];
            let refreshed = async {
                match refresh {
                    Some(pause) => tokio::time::sleep(pause).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = stop.cancelled() => return,
                () = Change::next_touching(&mut changes, &wakes) => {}
                () = refreshed => {}
            }
        }
    }

    async fn answering(&self, bot: &BotHandle) -> Result<Answering, Error> {
        let bot = bot.to_string();
        let row = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT t.id AS home,
                            (SELECT m.channel FROM runs r
                             JOIN discord_destinations d ON d.run = r.id
                             JOIN discord_messages m ON m.bot = d.bot AND m.message = d.message
                             WHERE r.thread = t.id AND r.status = 'running'
                             LIMIT 1) AS \"channel?: String\"
                     FROM threads t WHERE t.bot = ?1",
                    bot
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?;
        let Some(row) = row else {
            return Ok(Answering::Homeless);
        };
        let home = ThreadId::from_stored(&row.home)?;
        Ok(row
            .channel
            .map_or(Answering::Idle { home }, |channel| Answering::In {
                home,
                channel,
            }))
    }
}

/// Shows `bot` typing in `channel` through its connection, if it has one.
fn show_typing(current: &Current, bot: &BotHandle, channel: String) {
    let Some(connection) = current.borrow().clone() else {
        return;
    };
    let channel = ChannelId::new(channel);
    if connection.send(Command::Typing { channel }).is_err() {
        tracing::debug!(%bot, "typing after the connection ended");
    }
}
