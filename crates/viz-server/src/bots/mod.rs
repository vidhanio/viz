mod config;
mod discord;
mod home;
mod timers;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use tokio::{sync::mpsc, time::Instant};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_config::{ConfigRoot, StateRoot};
use viz_protocol::{BotInfo, ThreadId, Timer, TurnId, TurnOutcome};

use self::{
    config::{Declaration, Declarations, Instructions},
    home::BotHome,
};
pub use self::{
    discord::{TypingGuard, deliver_answer},
    home::BotHomes,
    timers::{TIMER_INTERVAL, parse_recurrence},
};
use crate::{
    catalog::{HarnessCatalog, SettingsError},
    store::{CreateKind, NewThread, Store, StoreError, ThreadCreate},
    threads::{ChildFinished, ThreadLifecycleEvent, Threads},
};

/// One deliverable Discord reply, already filtered and bounded.
#[derive(Debug, Clone)]
pub struct DiscordReply {
    pub handle: String,
    pub channel: String,
    pub answer: String,
}

const DELIVERY_CAPACITY: usize = 64;

enum BotWork {
    TurnEnded {
        turn_id: TurnId,
        settled: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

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
    timer_origin: Instant,
}

impl Bots {
    /// Loads bots, prepares homes, ensures home threads, and syncs schedules.
    /// `name`, `harness`, and `settings` are creation defaults for new home
    /// threads.
    ///
    /// # Errors
    /// Returns [`Error`] when config, files, credentials, store, schedules, or
    /// home thread creation fail.
    #[expect(
        clippy::too_many_lines,
        reason = "bot startup validates declarations, prepares homes, and wires Discord bridges"
    )]
    pub async fn open(
        explicit: Option<&Path>,
        state: &StateRoot,
        store: Store,
        catalog: &HarnessCatalog,
        startup_deadline: Instant,
    ) -> Result<(Self, mpsc::Receiver<DiscordReply>), Error> {
        let declarations = Declarations::load(explicit)?;
        let root = ConfigRoot::resolve(explicit)?;
        let existing = store.list_threads().await?;
        let (replies, events) = mpsc::channel(DELIVERY_CAPACITY);
        let mut by_handle = BTreeMap::new();
        let mut active_handles = BTreeSet::new();
        for (handle, declaration) in declarations.iter() {
            let home = BotHome::new(state, handle);
            let thread = if let Some(summary) = existing
                .iter()
                .find(|summary| summary.bot.as_deref() == Some(handle))
            {
                // Existing homes keep their stored settings intact; turn
                // claim validates them instead of creation-time defaults.
                home.prepare()
                    .await
                    .map_err(io_error(handle, "creating home directory"))?;
                summary.id.clone()
            } else {
                match catalog
                    .resolve_before(
                        declaration.harness.as_deref(),
                        &declaration.settings,
                        startup_deadline,
                    )
                    .await
                {
                    Ok(_resolved) => {}
                    Err(error @ SettingsError::Invalid { .. }) => {
                        return Err(Error::bot(handle, error.to_string()));
                    }
                    Err(error) => {
                        tracing::warn!(
                            bot = handle,
                            %error,
                            "skipping bot home creation: harness is not ready"
                        );
                        continue;
                    }
                }
                home.prepare()
                    .await
                    .map_err(io_error(handle, "creating home directory"))?;
                create_home_thread(&store, handle, declaration, &home).await?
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
            active_handles.insert(handle.to_owned());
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
            replies,
            timer_origin: Instant::now(),
        };
        sync_schedules(&bots.store, &declarations, &active_handles, now_ms()).await?;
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

    /// Bot home briefings for thread actors.
    #[must_use]
    pub fn homes(&self) -> BotHomes {
        BotHomes::new(
            self.root.clone(),
            self.by_handle.iter().map(|(handle, bot)| {
                (
                    bot.thread.clone(),
                    handle.clone(),
                    bot.home.clone(),
                    bot.instructions.clone(),
                )
            }),
        )
    }

    fn typing_guard(&self, thread: &ThreadId, reply_to: Option<&str>) -> Option<TypingGuard> {
        let reply_to = reply_to?;
        self.bot_by_thread(thread)
            .and_then(|(_, bot)| bot.discord.as_ref())
            .and_then(|discord| discord.typing(reply_to))
    }

    /// Queues a completed Discord reply when one is deliverable.
    fn finished(
        &self,
        thread: &ThreadId,
        outcome: TurnOutcome,
        answer: Option<&str>,
        reply_to: Option<&str>,
    ) {
        if outcome != TurnOutcome::Completed {
            return;
        }
        let Some((handle, bot)) = self.bot_by_thread(thread) else {
            return;
        };
        if bot.discord.is_none() {
            return;
        }
        let (Some(reply_to), Some(answer)) = (reply_to, answer) else {
            return;
        };
        if !discord::has_message(answer) {
            return;
        }
        match self.replies.try_send(DiscordReply {
            handle: handle.to_owned(),
            channel: reply_to.to_owned(),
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

    async fn commit_home(
        &self,
        handle: &str,
        turn_id: &TurnId,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let Some(bot) = self.by_handle.get(handle) else {
            return Ok(());
        };
        bot.home
            .commit(&format!("Home turn {turn_id}"), cancel)
            .await
            .map_err(|error| Error::bot(handle, format!("committing home: {error}")))?;
        Ok(())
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
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the daemon hands the bot runtime its threads handle, delivery channel, bus, and task tracking"
    )]
    pub async fn run(
        self,
        threads: Threads,
        mut replies: mpsc::Receiver<DiscordReply>,
        lifecycle: mpsc::UnboundedReceiver<ThreadLifecycleEvent>,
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
        let mut workers = BTreeMap::new();
        for (handle, bot) in &self.by_handle {
            let (sender, receiver) = mpsc::unbounded_channel();
            workers.insert(bot.thread.clone(), sender);
            let bots = self.clone();
            let greeting = handle.clone();
            let worker_shutdown = shutdown.clone();
            tasks.spawn(async move {
                bots.worker(greeting, receiver, worker_shutdown).await;
            });
        }
        let subscriber = self.clone();
        let subscriber_shutdown = shutdown.clone();
        let subscriber_threads = threads.clone();
        let subscriber_tasks = tasks.clone();
        tasks.spawn(async move {
            subscriber
                .consume_bus(
                    lifecycle,
                    workers,
                    subscriber_threads,
                    subscriber_tasks,
                    subscriber_shutdown,
                )
                .await;
        });
        let mut ticks =
            tokio::time::interval_at(self.timer_origin + TIMER_INTERVAL, TIMER_INTERVAL);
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

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "one bus loop handles typing, Discord replies, home commits, and subagent wakeups in order"
    )]
    async fn consume_bus(
        self,
        mut events: mpsc::UnboundedReceiver<ThreadLifecycleEvent>,
        workers: BTreeMap<ThreadId, mpsc::UnboundedSender<BotWork>>,
        threads: Threads,
        tasks: TaskTracker,
        shutdown: CancellationToken,
    ) {
        let mut typing: std::collections::HashMap<(ThreadId, TurnId), TypingGuard> =
            std::collections::HashMap::new();
        loop {
            let event = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                event = events.recv() => event,
            };
            match event {
                Some(ThreadLifecycleEvent::TurnStarted {
                    thread_id,
                    turn_id,
                    reply_to,
                }) => {
                    if let Some(guard) = self.typing_guard(&thread_id, reply_to.as_deref()) {
                        let _previous = typing.insert((thread_id, turn_id), guard);
                    }
                }
                Some(ThreadLifecycleEvent::TurnEnded {
                    thread_id,
                    turn_id,
                    outcome,
                    answer,
                    error,
                    reply_to,
                    settled,
                }) => {
                    drop(typing.remove(&(thread_id.clone(), turn_id.clone())));
                    if let Some(error) = error.as_deref() {
                        tracing::debug!(%error, %thread_id, "turn ended with error");
                    }
                    self.finished(&thread_id, outcome, answer.as_deref(), reply_to.as_deref());
                    let settled = match workers.get(&thread_id) {
                        Some(worker) => {
                            match worker.send(BotWork::TurnEnded { turn_id, settled }) {
                                Err(mpsc::error::SendError(BotWork::TurnEnded {
                                    settled, ..
                                })) => settled,
                                Ok(()) => None,
                            }
                        }
                        None => settled,
                    };
                    if let Some(settled) = settled {
                        let _resolved = settled.send(());
                    }
                }
                Some(ThreadLifecycleEvent::Halted { thread_id }) => {
                    typing.retain(|(typing_thread, _), _| typing_thread != &thread_id);
                }
                Some(ThreadLifecycleEvent::ChildFinished {
                    child_thread_id,
                    outcome,
                    answer,
                    error,
                }) => match self.store.child_link(child_thread_id).await {
                    Ok(Some(link)) if workers.contains_key(&link.parent_id) => {
                        let result = ChildFinished {
                            child: link.child,
                            title: link.title,
                            outcome,
                            answer,
                            error,
                        };
                        tasks.spawn(record_child_task(threads.clone(), link.parent_id, result));
                    }
                    Ok(Some(_) | None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "resolving subagent link for wakeup");
                    }
                },
                None => break,
            }
        }
    }

    async fn worker(
        self,
        handle: String,
        mut work: mpsc::UnboundedReceiver<BotWork>,
        shutdown: CancellationToken,
    ) {
        loop {
            let next = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                next = work.recv() => next,
            };
            let Some(next) = next else { break };
            match next {
                BotWork::TurnEnded { turn_id, settled } => {
                    let result = self.commit_home(&handle, &turn_id, &shutdown).await;
                    if let Some(settled) = settled {
                        let _resolved = settled.send(());
                    }
                    if let Err(error) = result
                        && !shutdown.is_cancelled()
                    {
                        tracing::warn!(%error, bot = %handle, "committing bot home");
                    }
                }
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

async fn record_child_task(threads: Threads, parent_id: ThreadId, result: ChildFinished) {
    if let Err(error) = threads.record_task_result(parent_id.clone(), result).await {
        tracing::warn!(%error, thread = %parent_id, "recording subagent task result");
    }
}

async fn create_home_thread(
    store: &Store,
    handle: &str,
    declaration: &Declaration,
    home: &BotHome,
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
    thread.settings.clone_from(&declaration.settings);
    thread.bot = Some(handle.to_owned());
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
    active_handles: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let mut timers = Vec::new();
    for (handle, declaration) in declarations.iter() {
        if !active_handles.contains(handle) {
            continue;
        }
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
