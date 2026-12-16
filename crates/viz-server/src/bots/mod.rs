mod config;
mod discord;
mod home;
mod timers;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_config::{ConfigRoot, StateRoot};
use viz_protocol::{BotInfo, PermissionPolicy, ThreadId, Timer, TurnStatus, TurnSummary};

use self::{
    config::{Declaration, Declarations, Instructions},
    home::BotHome,
};
pub use self::{
    discord::{TypingGuard, deliver_answer},
    timers::{TIMER_INTERVAL, parse_recurrence},
};
use crate::{
    store::{CreateKind, NewThread, Store, StoreError, ThreadCreate},
    threads::{Harnesses, Threads},
};

/// One deliverable Discord reply, already filtered and bounded.
#[derive(Debug, Clone)]
pub struct DiscordReply {
    pub handle: String,
    pub channel: String,
    pub answer: String,
}

const DELIVERY_CAPACITY: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Bot(String),
}

impl Error {
    pub(super) fn bot(handle: &str, message: impl Into<String>) -> Self {
        Self::Bot(format!("bot {handle:?}: {}", message.into()))
    }
}

#[derive(Debug, Clone)]
struct Bot {
    name: String,
    permissions: Option<PermissionPolicy>,
    home: BotHome,
    thread: ThreadId,
    instructions: Option<String>,
    discord: Option<discord::Bridge>,
}

#[derive(Debug, Clone)]
pub struct Bots {
    by_handle: BTreeMap<String, Bot>,
    root: ConfigRoot,
    store: Store,
    replies: mpsc::Sender<DiscordReply>,
}

impl Bots {
    /// Loads bots, prepares homes, ensures home threads, and syncs schedules.
    /// `name`, `harness`, `model`, and `permissions` are creation defaults for
    /// new home threads.
    ///
    /// # Errors
    /// Returns [`Error`] when config, files, credentials, store, schedules, or
    /// home thread creation fail.
    pub async fn open(
        explicit: Option<&Path>,
        state: &StateRoot,
        store: Store,
        harnesses: &Harnesses,
    ) -> Result<(Self, mpsc::Receiver<DiscordReply>), Error> {
        let declarations = Declarations::load(explicit)?;
        let root = ConfigRoot::resolve(explicit)?;
        let existing = store.list_threads().await?;
        let (replies, events) = mpsc::channel(DELIVERY_CAPACITY);
        let mut by_handle = BTreeMap::new();
        for (handle, declaration) in declarations.iter() {
            let home = BotHome::new(state, handle);
            home.prepare()
                .await
                .map_err(io_error(handle, "creating home directory"))?;
            let thread = match existing
                .iter()
                .find(|summary| summary.bot.as_deref() == Some(handle))
            {
                Some(summary) => summary.id.clone(),
                None => create_home_thread(&store, handle, declaration, &home, harnesses).await?,
            };
            let instructions = match &declaration.instructions {
                Some(Instructions::Text(text)) => Some(text.clone()),
                Some(Instructions::File { file }) => Some(
                    root.instructions(file)
                        .map_err(io_error(handle, "reading instructions"))?,
                ),
                None => None,
            };
            let discord = declaration
                .discord
                .as_ref()
                .map(|settings| discord::Bridge::new(handle, settings))
                .transpose()?
                .flatten();
            by_handle.insert(
                handle.to_owned(),
                Bot {
                    name: declaration
                        .name
                        .clone()
                        .unwrap_or_else(|| handle.to_owned()),
                    permissions: declaration.permissions,
                    home,
                    thread,
                    instructions,
                    discord,
                },
            );
        }
        let bots = Self {
            by_handle,
            root,
            store,
            replies,
        };
        sync_schedules(&bots.store, &declarations, now_ms()).await?;
        Ok((bots, events))
    }

    /// Configured bots and their live Discord connection state.
    #[must_use]
    pub fn catalog(&self) -> Vec<BotInfo> {
        self.by_handle
            .iter()
            .map(|(handle, bot)| BotInfo {
                handle: handle.clone(),
                name: bot.name.clone(),
                home_thread: bot.thread.clone(),
                avatar: None,
                discord_connected: bot.discord.as_ref().is_some_and(discord::Bridge::connected),
            })
            .collect()
    }

    /// Declared permission policy for `handle`, if any.
    #[must_use]
    pub fn permission(&self, handle: &str) -> Option<PermissionPolicy> {
        self.by_handle.get(handle).and_then(|bot| bot.permissions)
    }

    /// Whether `thread` is the configured home of a bot.
    #[must_use]
    pub fn is_home(&self, thread: &ThreadId) -> bool {
        self.bot_by_thread(thread).is_some()
    }

    /// The Discord typing guard for `thread`'s reply channel, if connected.
    #[must_use]
    pub fn typing(&self, thread: &ThreadId, reply_to: &str) -> Option<TypingGuard> {
        self.bot_by_thread(thread)
            .and_then(|(_, bot)| bot.discord.as_ref())
            .and_then(|discord| discord.typing(reply_to))
    }

    /// Returns the fresh-session seed for bot home `thread`, if any.
    ///
    /// # Errors
    /// Returns [`Error`] when an existing bot file cannot be read.
    pub async fn seed(&self, thread: &ThreadId) -> Result<Option<String>, Error> {
        let Some((handle, bot)) = self.bot_by_thread(thread) else {
            return Ok(None);
        };
        bot.home
            .seed(handle, &self.root, bot.instructions.as_deref())
            .await
            .map(Some)
            .map_err(io_error(handle, "reading session seed"))
    }

    /// Commits a home thread's dirty files, if it is a configured bot home.
    ///
    /// # Errors
    /// Returns [`Error`] when the home repository cannot be committed.
    pub async fn commit_home(
        &self,
        thread: &ThreadId,
        turn: &TurnSummary,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let Some((handle, bot)) = self.bot_by_thread(thread) else {
            return Ok(());
        };
        bot.home
            .commit(&format!("Home turn {}", turn.id), cancel)
            .await
            .map(|_commit| ())
            .map_err(|error| Error::bot(handle, format!("committing home: {error}")))
    }

    /// Queues a completed Discord reply when one is deliverable.
    pub fn finished(&self, turn: &TurnSummary, reply_to: Option<&str>, answer: Option<&str>) {
        let Some((handle, bot)) = self.bot_by_thread(&turn.thread_id) else {
            return;
        };
        if bot.discord.is_none() {
            return;
        }
        let Some((channel, answer)) = delivery_message(turn, reply_to, answer) else {
            return;
        };
        match self.replies.try_send(DiscordReply {
            handle: handle.to_owned(),
            channel: channel.to_owned(),
            answer: answer.to_owned(),
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(bot = %handle, "Discord delivery queue full; dropping reply");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("finished Discord reply without a delivery consumer");
            }
        }
    }

    /// Cancels a dynamic reminder, refusing config-managed schedules.
    ///
    /// # Errors
    /// Returns [`Error`] when `id` names a config-managed schedule or the
    /// store cannot delete it.
    pub async fn cancel_reminder(&self, id: viz_protocol::TimerId) -> Result<bool, Error> {
        if timers::is_schedule(&id) {
            return Err(Error::Bot(
                "config-managed schedules cannot be cancelled".to_owned(),
            ));
        }
        Ok(self.store.delete_timer(id).await?)
    }

    /// Validates a `bot.remind` request before inserting its timer.
    ///
    /// # Errors
    /// Returns [`Error`] when `bot` is unknown, `recurrence` is not five-field
    /// cron, or `reply_to` is not a nonzero Discord channel id.
    pub fn validate_reminder(
        &self,
        bot: &str,
        recurrence: Option<&str>,
        reply_to: Option<&str>,
    ) -> Result<(), Error> {
        if !self.by_handle.contains_key(bot) {
            return Err(Error::bot(bot, "not configured"));
        }
        if let Some(expression) = recurrence {
            parse_recurrence(expression).map_err(|error| {
                Error::bot(bot, format!("invalid recurrence {expression:?}: {error}"))
            })?;
        }
        if let Some(channel) = reply_to {
            discord::validate_channel(bot, channel)?;
        }
        Ok(())
    }

    /// Fires due timers through the thread actor: one-shots fire once even
    /// overdue, while recurring timers fire when only slightly late and skip
    /// missed occurrences.
    ///
    /// # Errors
    /// Returns [`Error`] when the store cannot read due timers.
    pub async fn tick(&self, threads: &Threads, now_ms: i64) -> Result<(), Error> {
        for timer in self.store.due_timers(now_ms).await? {
            self.fire_due(threads, timer, now_ms).await;
        }
        Ok(())
    }

    /// Runs the timer loop and one asynchronous Discord delivery consumer.
    pub async fn run(
        self,
        threads: Threads,
        mut replies: mpsc::Receiver<DiscordReply>,
        shutdown: CancellationToken,
        tasks: TaskTracker,
    ) {
        for (handle, bot) in &self.by_handle {
            if let Some(discord) = &bot.discord {
                discord.start(
                    discord::Target {
                        bot: handle.clone(),
                        thread: bot.thread.clone(),
                        threads: threads.clone(),
                    },
                    shutdown.clone(),
                    &tasks,
                );
            }
        }
        let delivery = self.clone();
        let delivery_shutdown = shutdown.clone();
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    () = delivery_shutdown.cancelled() => break,
                    Some(reply) = replies.recv() => delivery.deliver(reply, &delivery_shutdown).await,
                }
            }
        });
        let mut ticks = tokio::time::interval(TIMER_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticks.tick() => if let Err(error) = self.tick(&threads, now_ms()).await {
                    tracing::warn!(%error, "firing bot timers");
                },
            }
        }
    }

    fn bot_by_thread(&self, thread: &ThreadId) -> Option<(&str, &Bot)> {
        self.by_handle
            .iter()
            .find(|(_, bot)| &bot.thread == thread)
            .map(|(handle, bot)| (handle.as_str(), bot))
    }

    async fn fire_due(&self, threads: &Threads, timer: Timer, now_ms: i64) {
        let Some(thread) = self.by_handle.get(&timer.bot).map(|bot| bot.thread.clone()) else {
            tracing::warn!(bot = %timer.bot, "timer has no configured bot");
            return;
        };
        let next_due_at = match timer.recurrence.as_deref() {
            None => None,
            Some(expression) => match parse_recurrence(expression) {
                Ok(cron) => {
                    let next = timers::next_due(&cron, now_ms);
                    if now_ms.saturating_sub(timer.due_at) > timers::STALE_AFTER_MS {
                        if let Err(error) = self.store.advance_timer(&timer, next).await {
                            tracing::warn!(%error, timer = %timer.id, "skipping stale timer");
                        }
                        return;
                    }
                    next
                }
                Err(error) => {
                    tracing::warn!(%error, timer = %timer.id, "invalid timer recurrence");
                    if let Err(error) = self.store.advance_timer(&timer, None).await {
                        tracing::warn!(%error, timer = %timer.id, "skipping invalid timer");
                    }
                    return;
                }
            },
        };
        if let Err(error) = threads.fire_timer(thread, timer.clone(), next_due_at).await {
            tracing::warn!(%error, bot = %timer.bot, "firing timer");
        }
    }

    async fn deliver(&self, reply: DiscordReply, shutdown: &CancellationToken) {
        let Some(bot) = self.by_handle.get(&reply.handle) else {
            return;
        };
        let Some(discord) = bot.discord.as_ref() else {
            return;
        };
        let delivery = deliver_answer(&discord.http, &reply.channel, &reply.answer);
        tokio::select! {
            () = shutdown.cancelled() => {}
            result = delivery => if let Err(error) = result {
                tracing::warn!(%error, bot = %reply.handle, "delivering Discord answer");
            }
        }
    }
}

/// The Discord reply for a completed turn, if a destination and message exist.
#[must_use]
pub fn delivery_message<'a>(
    turn: &TurnSummary,
    reply_to: Option<&'a str>,
    answer: Option<&'a str>,
) -> Option<(&'a str, &'a str)> {
    if turn.status != TurnStatus::Completed {
        return None;
    }
    let answer = answer?;
    if !discord::has_message(answer) {
        return None;
    }
    Some((reply_to?, answer))
}

async fn create_home_thread(
    store: &Store,
    handle: &str,
    declaration: &Declaration,
    home: &BotHome,
    harnesses: &Harnesses,
) -> Result<ThreadId, Error> {
    let path = tokio::fs::canonicalize(home.path())
        .await
        .map_err(|error| Error::bot(handle, format!("resolving home directory: {error}")))?;
    let cwd = path.display().to_string();
    let repo = viz_git::Repository::main_root(&path)
        .await
        .map_err(|error| Error::bot(handle, format!("resolving home repository: {error}")))?
        .map_or_else(
            || cwd.clone(),
            |root| {
                std::fs::canonicalize(&root)
                    .unwrap_or(root)
                    .display()
                    .to_string()
            },
        );
    let mut thread = NewThread::new(cwd, repo);
    thread.title = declaration
        .name
        .clone()
        .unwrap_or_else(|| handle.to_owned());
    thread.harness.clone_from(&declaration.harness);
    thread.model.clone_from(&declaration.model);
    thread.bot = Some(handle.to_owned());
    thread.permissions = Some(
        declaration
            .permissions
            .or_else(|| harnesses.permission(declaration.harness.as_deref()))
            .unwrap_or_default(),
    );
    let created = store
        .create_thread(ThreadCreate {
            thread,
            attachments: Vec::new(),
            prompt: None,
            turn_id: None,
            origin: viz_protocol::TurnOrigin::User,
            kind: CreateKind::Thread,
        })
        .await?;
    match created {
        crate::store::ThreadCreated::Created { thread, .. } => Ok(thread.summary.id),
        crate::store::ThreadCreated::Existing(_)
        | crate::store::ThreadCreated::ExistingChild(_) => {
            Err(StoreError::Conflict("bot home thread already exists".to_owned()).into())
        }
    }
}

fn schedule_error(
    handle: &str,
    schedule: &config::Schedule,
    message: impl std::fmt::Display,
) -> Error {
    Error::bot(handle, format!("schedule {:?}: {message}", schedule.name))
}

async fn sync_schedules(
    store: &Store,
    declarations: &Declarations,
    now_ms: i64,
) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let mut timers = Vec::new();
    for (handle, declaration) in declarations.iter() {
        for schedule in &declaration.schedule {
            if schedule.name.trim().is_empty() {
                return Err(Error::bot(handle, "schedule name must not be empty"));
            }
            if schedule.prompt.trim().is_empty() {
                return Err(schedule_error(handle, schedule, "prompt must not be empty"));
            }
            let cron = parse_recurrence(&schedule.cron)
                .map_err(|error| schedule_error(handle, schedule, &error))?;
            let due_at = timers::next_due(&cron, now_ms)
                .ok_or_else(|| schedule_error(handle, schedule, "no future occurrence"))?;
            let timer = Timer {
                id: timers::schedule_timer_id(handle, &schedule.name),
                bot: handle.to_owned(),
                due_at,
                recurrence: Some(schedule.cron.clone()),
                prompt: schedule.prompt.clone(),
                reply_to: None,
            };
            if !desired.insert(timer.id.clone()) {
                return Err(schedule_error(handle, schedule, "declared twice"));
            }
            timers.push(timer);
        }
    }
    for timer in timers {
        store.upsert_timer(timer).await?;
    }
    for timer in store.list_timers(None).await? {
        if timers::is_schedule(&timer.id) && !desired.contains(&timer.id) {
            store.delete_timer(timer.id).await?;
        }
    }
    Ok(())
}

fn io_error(handle: &str, action: &'static str) -> impl FnOnce(std::io::Error) -> Error {
    let handle = handle.to_owned();
    move |source| Error::bot(&handle, format!("{action}: {source}"))
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
