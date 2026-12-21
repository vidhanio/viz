//! Async projections derived from the pure reducer: read-only bot timer
//! requests refreshed on selection, context opening, and thread/workspace
//! transitions.

use viz_app::{
    EnvId, FleetState, ThreadKey,
    protocol::{ThreadStatus, Timer},
};

use super::App;
use crate::Effect;

/// Freshness signal for one active bot thread's timer projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BotTimerStamp {
    connected: bool,
    instance: Option<String>,
    workspace_rev: u64,
    thread_rev: u64,
    status: Option<ThreadStatus>,
}

type BotTimerKey = (EnvId, String);
type ActiveBotTimer = (BotTimerKey, BotTimerStamp);

impl App {
    pub(super) fn refresh_bot_timers(
        &mut self,
        fleet: &FleetState,
        effects: &mut Vec<Effect>,
        force: bool,
    ) {
        let Some(key) = self.active().cloned() else {
            self.bot_timers_active = None;
            return;
        };
        let Some(bot) = bot_handle(fleet, &key) else {
            self.bot_timers_active = None;
            return;
        };
        let Some((timer_key, stamp)) = active_bot_timer_stamp(fleet, &key, &bot) else {
            return;
        };
        let selection_changed = self.bot_timers_active.as_ref() != Some(&timer_key);
        self.bot_timers_active = Some(timer_key.clone());
        if self.bot_timers_pending.contains_key(&timer_key) {
            return;
        }
        if !force && !selection_changed && self.bot_timers_stamps.get(&timer_key) == Some(&stamp) {
            return;
        }
        let _previous = self.bot_timers_pending.insert(timer_key.clone(), stamp);
        effects.push(Effect::LoadBotTimers {
            env: timer_key.0,
            bot: timer_key.1,
        });
    }

    pub(crate) fn bot_timers<'a>(&'a self, env: &EnvId, bot: &str) -> &'a [Timer] {
        self.bot_timers
            .get(&(env.clone(), bot.to_owned()))
            .map_or(&[], Vec::as_slice)
    }
}

fn active_bot_timer_stamp(
    fleet: &FleetState,
    key: &ThreadKey,
    bot: &str,
) -> Option<ActiveBotTimer> {
    let env = fleet.env(&key.env)?;
    let view = fleet.thread(key);
    let status = view
        .map(|view| view.detail().summary.status)
        .or_else(|| fleet.summary(key).map(|summary| summary.status));
    let stamp = BotTimerStamp {
        connected: env.is_connected(),
        instance: env.hello().map(|hello| hello.server_instance_id.clone()),
        workspace_rev: env.workspace_rev(),
        thread_rev: view.map_or(0, viz_client::ThreadView::thread_rev),
        status,
    };
    Some(((key.env.clone(), bot.to_owned()), stamp))
}

pub fn bot_handle(fleet: &FleetState, key: &ThreadKey) -> Option<String> {
    fleet
        .thread(key)
        .map(|view| view.detail().summary.bot.clone())
        .unwrap_or_default()
        .or_else(|| fleet.summary(key).and_then(|summary| summary.bot.clone()))
}
