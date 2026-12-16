mod config;
mod discord;
mod home;
mod timers;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
    pin::Pin,
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use viz_config::{ConfigRoot, StateRoot};
use viz_protocol::{BotInfo, PermissionPolicy, Prompt, ThreadId, Timer, TimerId, TurnOrigin};

use self::{
    config::{Declaration, Declarations, Instructions},
    home::BotHome,
};
pub use self::{
    discord::{DISCORD_MESSAGE_CHARS, chunks, deliver_answer},
    timers::{TIMER_INTERVAL, parse_recurrence},
};
use crate::{
    store::{NewThread, Store, StoreError},
    threads::{BotSeed, Threads, ThreadsError, TurnFinished, TurnInput, TurnTyping, TypingGuard},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Threads(#[from] ThreadsError),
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
}

/// Loads the configured per-bot permission policy defaults before the thread
/// actor is built.
///
/// # Errors
/// Returns [`Error`] when the `[bots]` table cannot be read or a handle is
/// invalid.
pub fn permissions(explicit: Option<&Path>) -> Result<BTreeMap<String, PermissionPolicy>, Error> {
    Ok(Declarations::load(explicit)?
        .iter()
        .filter_map(|(handle, declaration)| Some((handle.to_owned(), declaration.permissions?)))
        .collect())
}

impl Bots {
    /// Loads bots, prepares homes, ensures home threads, and syncs schedules.
    /// `name`, `harness`, and `model` are creation defaults for new threads.
    ///
    /// # Errors
    /// Returns [`Error`] when config, files, credentials, store, schedules, or
    /// home thread creation fail.
    pub async fn open(
        explicit: Option<&Path>,
        state: &StateRoot,
        store: Store,
        threads: &Threads,
    ) -> Result<Self, Error> {
        let declarations = Declarations::load(explicit)?;
        let root = ConfigRoot::resolve(explicit)?;
        let existing = store.list_threads().await?;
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
                None => create_home_thread(threads, handle, declaration, &home).await?,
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
        };
        sync_schedules(&bots.store, &declarations, now_ms()).await?;
        Ok(bots)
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

    /// Validates a `bot.remind` request before inserting its timer.
    ///
    /// # Errors
    /// Returns [`Error`] when `bot` is unknown or `recurrence` is not
    /// five-field cron.
    pub fn validate_reminder(&self, bot: &str, recurrence: Option<&str>) -> Result<(), Error> {
        if !self.by_handle.contains_key(bot) {
            return Err(Error::bot(bot, "not configured"));
        }
        if let Some(expression) = recurrence {
            parse_recurrence(expression).map_err(|error| {
                Error::bot(bot, format!("invalid recurrence {expression:?}: {error}"))
            })?;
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
            self.fire_timer(threads, timer, now_ms).await;
        }
        Ok(())
    }

    /// Runs the 30-second timer loop and finished-turn handling until shutdown.
    pub async fn run(
        self,
        threads: Threads,
        mut finished: mpsc::UnboundedReceiver<TurnFinished>,
        shutdown: CancellationToken,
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
                );
            }
        }
        let mut ticks = tokio::time::interval(TIMER_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticks.tick() => if let Err(error) = self.tick(&threads, now_ms()).await {
                    tracing::warn!(%error, "firing bot timers");
                },
                Some(event) = finished.recv() => self.handle_finished(&event).await,
            }
        }
    }

    fn bot_by_thread(&self, thread: &ThreadId) -> Option<(&str, &Bot)> {
        self.by_handle
            .iter()
            .find(|(_, bot)| &bot.thread == thread)
            .map(|(handle, bot)| (handle.as_str(), bot))
    }

    async fn fire_timer(&self, threads: &Threads, timer: Timer, now_ms: i64) {
        let Some(thread) = self.by_handle.get(&timer.bot).map(|bot| bot.thread.clone()) else {
            tracing::warn!(bot = %timer.bot, "timer has no configured bot");
            return;
        };
        let Some(recurrence) = timer.recurrence.as_deref() else {
            self.fire_turn(threads, thread, &timer, None).await;
            return;
        };
        let cron = match parse_recurrence(recurrence) {
            Ok(cron) => cron,
            Err(error) => {
                tracing::warn!(%error, timer = %timer.id, "invalid timer recurrence");
                self.skip_timer(&timer, None).await;
                return;
            }
        };
        let next = timers::next_due(&cron, now_ms);
        if now_ms.saturating_sub(timer.due_at) > timers::STALE_AFTER_MS {
            self.skip_timer(&timer, next).await;
        } else {
            self.fire_turn(threads, thread, &timer, next).await;
        }
    }

    async fn fire_turn(
        &self,
        threads: &Threads,
        thread: ThreadId,
        timer: &Timer,
        next_due_at: Option<i64>,
    ) {
        match self.store.advance_timer(timer, next_due_at).await {
            Ok(true) => {
                let input = TurnInput {
                    prompt: Prompt {
                        text: timer.prompt.clone(),
                        attachments: Vec::new(),
                    },
                    origin: TurnOrigin::Timer,
                    reply_to: timer.reply_to.clone(),
                };
                if let Err(error) = threads.send(thread, input).await {
                    tracing::warn!(%error, bot = %timer.bot, "queueing timer turn");
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, bot = %timer.bot, "firing timer"),
        }
    }

    async fn skip_timer(&self, timer: &Timer, next_due_at: Option<i64>) {
        if let Err(error) = self.store.advance_timer(timer, next_due_at).await {
            tracing::warn!(%error, timer = %timer.id, "advancing timer");
        }
    }

    async fn handle_finished(&self, finished: &TurnFinished) {
        let Some((handle, bot)) = self.bot_by_thread(&finished.thread_id) else {
            return;
        };
        let message = format!("Home turn {}", finished.turn.id);
        if let Err(error) = bot.home.commit(&message).await {
            tracing::warn!(%error, bot = %handle, "committing bot home");
        }
        if let (Some(channel), Some(answer), Some(discord)) = (
            finished.reply_to.as_deref(),
            finished.answer.as_deref(),
            bot.discord.as_ref(),
        ) && let Err(error) = deliver_answer(&discord.http, channel, answer).await
        {
            tracing::warn!(%error, bot = %handle, "delivering Discord answer");
        }
    }
}

impl BotSeed for Bots {
    fn briefing(
        &self,
        thread: ThreadId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + '_>> {
        Box::pin(async move {
            Self::seed(self, &thread)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl TurnTyping for Bots {
    fn guard(&self, thread: &ThreadId, reply_to: &str) -> Option<Box<dyn TypingGuard>> {
        let bot = self.by_handle.values().find(|bot| &bot.thread == thread)?;
        bot.discord.as_ref()?.typing(reply_to)
    }
}

async fn create_home_thread(
    threads: &Threads,
    handle: &str,
    declaration: &Declaration,
    home: &BotHome,
) -> Result<ThreadId, Error> {
    let cwd = home.path().display().to_string();
    let repo = viz_git::Repository::main_root(home.path())
        .await
        .map_err(|error| Error::bot(handle, format!("resolving home repository: {error}")))?
        .map_or_else(|| cwd.clone(), |root| root.display().to_string());
    let mut thread = NewThread::new(cwd, repo);
    thread.title = declaration
        .name
        .clone()
        .unwrap_or_else(|| handle.to_owned());
    thread.harness.clone_from(&declaration.harness);
    thread.model.clone_from(&declaration.model);
    thread.bot = Some(handle.to_owned());
    thread.permissions = declaration.permissions;
    Ok(threads.launch(thread, None).await?.summary.id)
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
                id: TimerId::for_schedule(handle, &schedule.name),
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
        if timer.id.is_schedule() && !desired.contains(&timer.id) {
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
