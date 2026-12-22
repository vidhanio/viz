//! Deferred bot home admission after the daemon boot grace window.

use std::collections::BTreeSet;

use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{Event, ThreadId, Timer};

use super::{
    Bot, Bots, Error, Threads, Workers,
    config::{Declaration, Instructions, Schedule},
    create_home_thread, discord,
    home::BotHome,
    now_ms, parse_recurrence, timers,
};
use crate::store::Store;

/// A new bot home that could not finish catalog admission inside the boot
/// grace budget and is admitted asynchronously once discovery completes.
#[derive(Debug, Clone)]
pub(super) struct PendingBot {
    pub(super) handle: String,
    pub(super) declaration: Declaration,
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker spawning wires the bot runtime, thread, shared workers, shutdown, and tracker"
)]
pub(super) fn spawn_worker(
    bots: &Bots,
    handle: String,
    thread: ThreadId,
    workers: &Workers,
    shutdown: &CancellationToken,
    tasks: &TaskTracker,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    {
        let mut map = workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _previous = map.insert(thread, sender);
    }
    let bots = bots.clone();
    let worker_shutdown = shutdown.clone();
    tasks.spawn(async move {
        bots.worker(handle, receiver, worker_shutdown).await;
    });
}

impl Bots {
    #[expect(
        clippy::too_many_arguments,
        reason = "deferred admission carries its declaration, runtime handles, shutdown, and task tracker"
    )]
    pub(super) fn spawn_pending(
        &self,
        pending: PendingBot,
        threads: Threads,
        workers: Workers,
        shutdown: CancellationToken,
        tasks: TaskTracker,
    ) {
        let bots = self.clone();
        tasks.clone().spawn(async move {
            bots.admit_pending(pending, threads, workers, shutdown, tasks)
                .await;
        });
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "deferred admission resolves, validates, creates the home, then wires runtime tasks"
    )]
    async fn admit_pending(
        &self,
        pending: PendingBot,
        threads: Threads,
        workers: Workers,
        shutdown: CancellationToken,
        tasks: TaskTracker,
    ) {
        let PendingBot {
            handle,
            declaration,
        } = pending;
        let resolved = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = self
                .catalog
                .resolve(declaration.harness.as_deref(), &declaration.settings) => result,
        };
        if let Err(error) = resolved {
            tracing::warn!(
                bot = %handle,
                %error,
                "deferred bot home admission failed; no home was created"
            );
            return;
        }
        if shutdown.is_cancelled() {
            return;
        }
        let instructions = match &declaration.instructions {
            Some(Instructions::Text(text)) => Some(text.clone()),
            Some(Instructions::File { file }) => match self.root.instructions(file) {
                Ok(text) => Some(text),
                Err(error) => {
                    tracing::warn!(bot = %handle, %error, "reading deferred bot instructions");
                    return;
                }
            },
            None => None,
        };
        let discord = match declaration
            .discord
            .as_ref()
            .map(|settings| discord::Bridge::new(&handle, settings))
            .transpose()
        {
            Ok(bridge) => bridge.flatten(),
            Err(error) => {
                tracing::warn!(bot = %handle, %error, "configuring deferred bot Discord");
                return;
            }
        };
        let home = BotHome::new(&self.state, &handle);
        if let Err(error) = home.prepare().await {
            tracing::warn!(bot = %handle, %error, "creating deferred bot home directory");
            return;
        }
        let created = match create_home_thread(&self.store, &handle, &declaration, &home).await {
            Ok(created) => created,
            Err(error) => {
                tracing::warn!(bot = %handle, %error, "creating deferred bot home thread");
                return;
            }
        };
        let thread_id = created.summary.id.clone();
        let bot = Bot {
            name: declaration.name.clone().unwrap_or_else(|| handle.clone()),
            home: home.clone(),
            thread: thread_id.clone(),
            discord,
        };
        self.by_handle.send_modify(|by_handle| {
            let _previous = by_handle.insert(handle.clone(), bot.clone());
        });
        self.homes
            .insert(thread_id.clone(), handle.clone(), home, instructions);
        spawn_worker(
            self,
            handle.clone(),
            thread_id.clone(),
            &workers,
            &shutdown,
            &tasks,
        );
        threads.publish(Event::ThreadSummaryUpserted(created.summary));
        threads.publish(Event::WorkspaceInvalidated);
        if let Some(discord) = &bot.discord {
            discord.start(
                discord::Target {
                    bot: handle.clone(),
                    thread: thread_id.clone(),
                    threads: threads.clone(),
                },
                shutdown.clone(),
                &tasks,
            );
        }
        if let Err(error) =
            upsert_bot_schedules(&self.store, &handle, &declaration.schedule, now_ms()).await
        {
            tracing::warn!(bot = %handle, %error, "syncing deferred bot schedules");
        }
    }
}

fn schedule_error(handle: &str, schedule: &Schedule, message: impl std::fmt::Display) -> Error {
    Error::bot(handle, format!("schedule {:?}: {message}", schedule.name))
}

fn collect_schedule_timers(
    handle: &str,
    schedules: &[Schedule],
    now_ms: i64,
    desired: &mut BTreeSet<viz_protocol::TimerId>,
) -> Result<Vec<Timer>, Error> {
    let mut timers = Vec::new();
    for schedule in schedules {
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
    Ok(timers)
}

pub(super) fn validate_schedules(declarations: &super::config::Declarations) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let now = now_ms();
    for (handle, declaration) in declarations.iter() {
        let _timers = collect_schedule_timers(handle, &declaration.schedule, now, &mut desired)?;
    }
    Ok(())
}

pub(super) async fn sync_schedules(
    store: &Store,
    declarations: &super::config::Declarations,
    active_handles: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let mut timers = Vec::new();
    for (handle, declaration) in declarations.iter() {
        if !active_handles.contains(handle) {
            continue;
        }
        timers.extend(collect_schedule_timers(
            handle,
            &declaration.schedule,
            now_ms,
            &mut desired,
        )?);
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

pub(super) async fn upsert_bot_schedules(
    store: &Store,
    handle: &str,
    schedules: &[Schedule],
    now_ms: i64,
) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let timers = collect_schedule_timers(handle, schedules, now_ms, &mut desired)?;
    for timer in timers {
        store.upsert_timer(timer).await?;
    }
    Ok(())
}
