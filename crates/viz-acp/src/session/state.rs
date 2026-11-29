//! Collects session reports and routes ordered updates to the active or idle
//! fold.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    mem,
    sync::{Arc, Mutex, MutexGuard},
};

use agent_client_protocol::schema::MaybeUndefined;
use tokio::sync::{Notify, watch};
use viz_protocol::ConfigOption;

use super::Session;
use crate::{
    ObservedUpdate, UpdateSink,
    options::{Desired, normalize, with_legacy_modes},
    schema::{
        AvailableCommand, AvailableCommandInput, ContentBlock, PlanId, PlanUpdateContent,
        SessionConfigOption, SessionModeState, SessionNotification, SessionUpdate, SubagentUpdate,
        UsageUpdate,
    },
    settings::Command,
};

/// The session state viz persists and shows, as last reported by the runner.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub options: Vec<ConfigOption>,
    /// Legacy modes reported separately from config options.
    pub modes: Option<SessionModeState>,
    /// Current version of each ID-addressed plan.
    pub plans: HashMap<PlanId, PlanUpdateContent>,
    /// Last reported state of each child session.
    pub subagents: BTreeMap<String, SubagentUpdate>,
    /// The agent's last reported activity timestamp.
    pub updated_at: Option<String>,
    /// Current prompt suggestions, when the harness has supplied them.
    pub suggestions: Option<crate::schema::PromptSuggestionsUpdate>,
    pub commands: Vec<Command>,
    /// Whether the runner takes image prompts.
    pub images: bool,
    pub usage: Option<UsageUpdate>,
    /// The runner's own title for the session, unnormalized.
    pub title: Option<String>,
    /// The values the runner first reported in this process, the catalog's
    /// baseline for unseen options.
    pub opened: Desired,
}

/// Maximum number of updates queued for a turn or idle session.
pub(super) const UPDATE_CAPACITY: usize = 256;
/// Adjacent text chunks coalesce up to one transcript segment before taking a
/// second queue slot.
const COALESCE_TEXT_BYTES: usize = 4096;
const OPENING_BYTES: usize = 32 * 1024 * 1024;

struct QueueState {
    items: VecDeque<ObservedUpdate>,
    senders: usize,
    receiver_closed: bool,
}

struct QueueInner {
    state: Mutex<QueueState>,
    not_empty: Notify,
    not_full: Notify,
}

impl QueueInner {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().expect("ACP update queue lock poisoned")
    }
}

pub(super) struct UpdateSender {
    inner: Arc<QueueInner>,
}

impl Clone for UpdateSender {
    fn clone(&self) -> Self {
        self.inner.lock().senders += 1;
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for UpdateSender {
    fn drop(&mut self) {
        let notify = {
            let mut state = self.inner.lock();
            state.senders -= 1;
            state.senders == 0
        };
        if notify {
            self.inner.not_empty.notify_waiters();
        }
    }
}

impl UpdateSender {
    async fn send(&self, mut update: ObservedUpdate) {
        loop {
            let notified = self.inner.not_full.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.enqueue(update, false) {
                None => return,
                Some(pending) => update = pending,
            }
            notified.await;
        }
    }

    /// Idle updates share stdout with control replies. The worker awaiting a
    /// reply cannot drain this queue, so a full idle queue replaces its oldest
    /// update after attempting to coalesce the new update into its tail.
    fn send_idle(&self, update: ObservedUpdate) {
        let _ = self.enqueue(update, true);
    }

    fn enqueue(&self, mut update: ObservedUpdate, replace_oldest: bool) -> Option<ObservedUpdate> {
        let mut state = self.inner.lock();
        if state.receiver_closed {
            return None;
        }
        if let Some(last) = state.items.back_mut()
            && try_coalesce(last, &mut update)
        {
            return None;
        }
        if state.items.len() == UPDATE_CAPACITY {
            if !replace_oldest {
                return Some(update);
            }
            state.items.pop_front();
        }
        state.items.push_back(update);
        drop(state);
        self.inner.not_empty.notify_one();
        None
    }
}

pub(super) struct UpdateReceiver {
    inner: Arc<QueueInner>,
}

impl Drop for UpdateReceiver {
    fn drop(&mut self) {
        {
            let mut state = self.inner.lock();
            state.receiver_closed = true;
            state.items.clear();
        }
        self.inner.not_full.notify_waiters();
    }
}

impl UpdateReceiver {
    pub(super) fn is_empty(&self) -> bool {
        self.inner.lock().items.is_empty()
    }

    pub(super) fn drain(&self, into: &mut Vec<ObservedUpdate>) {
        let drained = {
            let mut state = self.inner.lock();
            if state.items.is_empty() {
                false
            } else {
                into.extend(state.items.drain(..));
                true
            }
        };
        if drained {
            self.inner.not_full.notify_waiters();
        }
    }

    pub(super) async fn recv(&self) -> Option<ObservedUpdate> {
        loop {
            let notified = self.inner.not_empty.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.inner.lock();
                if let Some(item) = state.items.pop_front() {
                    drop(state);
                    self.inner.not_full.notify_one();
                    return Some(item);
                }
                if state.senders == 0 {
                    return None;
                }
            }
            notified.await;
        }
    }
}

pub(super) fn update_channel() -> (UpdateSender, UpdateReceiver) {
    let inner = Arc::new(QueueInner {
        state: Mutex::new(QueueState {
            items: VecDeque::new(),
            senders: 1,
            receiver_closed: false,
        }),
        not_empty: Notify::new(),
        not_full: Notify::new(),
    });
    (
        UpdateSender {
            inner: Arc::clone(&inner),
        },
        UpdateReceiver { inner },
    )
}

fn try_coalesce(last: &mut ObservedUpdate, next: &mut ObservedUpdate) -> bool {
    let (previous, incoming) = match (&mut last.update, &mut next.update) {
        (
            SessionUpdate::AgentMessageChunk(previous),
            SessionUpdate::AgentMessageChunk(incoming),
        )
        | (
            SessionUpdate::AgentThoughtChunk(previous),
            SessionUpdate::AgentThoughtChunk(incoming),
        ) => (&mut previous.content, &incoming.content),
        (
            SessionUpdate::CompactionSummaryChunk(previous),
            SessionUpdate::CompactionSummaryChunk(incoming),
        ) if previous.compaction_id == incoming.compaction_id => {
            (&mut previous.content, &incoming.content)
        }
        (SessionUpdate::UsageUpdate(previous), SessionUpdate::UsageUpdate(incoming)) => {
            mem::swap(previous, incoming);
            last.observed_at = next.observed_at;
            return true;
        }
        _ => return false,
    };
    if let (ContentBlock::Text(previous), ContentBlock::Text(incoming)) = (previous, incoming)
        && previous.text.len().saturating_add(incoming.text.len()) <= COALESCE_TEXT_BYTES
    {
        previous.text.push_str(&incoming.text);
        last.observed_at = next.observed_at;
        return true;
    }
    false
}

/// Session state the reader task updates as notifications arrive.
#[derive(Default)]
pub(super) struct State {
    /// Updates for other sessions of the process are ignored once the session
    /// is known.
    session_id: Option<String>,
    opening: HashMap<String, Vec<SessionUpdate>>,
    opening_bytes: usize,
    pub(super) options: Vec<ConfigOption>,
    plans: HashMap<PlanId, PlanUpdateContent>,
    subagents: BTreeMap<String, SubagentUpdate>,
    updated_at: Option<String>,
    opened: Option<Desired>,
    pub(super) modes: Option<SessionModeState>,
    mode_update: Option<crate::schema::SessionModeId>,
    suggestions: Option<crate::schema::PromptSuggestionsUpdate>,
    commands: Vec<Command>,
    usage: Option<UsageUpdate>,
    pub(super) turn_usage: Option<UsageUpdate>,
    pub(super) title: Option<String>,
    /// Session-level state changed since the running turn last published.
    pub(super) dirty: bool,
    pub(super) turn: Option<UpdateSender>,
    /// Installed after opening so session/load replay is discarded.
    idle: Option<UpdateSender>,
}

impl State {
    pub(super) fn bind(
        &mut self,
        session_id: &str,
        modes: Option<SessionModeState>,
        options: Option<Vec<SessionConfigOption>>,
    ) -> UpdateReceiver {
        self.session_id = Some(session_id.to_owned());
        self.opening_bytes = 0;
        let mut opening = mem::take(&mut self.opening);
        if let Some(updates) = opening.remove(session_id) {
            for update in updates {
                let _ = self.apply_report(update);
            }
        }
        let (sender, idle) = update_channel();
        self.idle = Some(sender);
        if let Some(mut modes) = modes {
            if let Some(current_id) = self.mode_update.take() {
                modes.current_mode_id = current_id;
            }
            self.modes = Some(modes);
        }
        if let Some(options) = options {
            set_options(self, options);
        }
        idle
    }
}

impl Session {
    #[must_use]
    pub fn snapshot(&self) -> SessionSnapshot {
        let state = lock(&self.state);
        SessionSnapshot {
            session_id: self.id.clone(),
            options: options_with_mode(&state),
            commands: state.commands.clone(),
            modes: state.modes.clone(),
            plans: state.plans.clone(),
            subagents: state.subagents.clone(),
            updated_at: state.updated_at.clone(),
            suggestions: state.suggestions.clone(),
            images: self.agent.capabilities().image,
            usage: state.usage.clone(),
            title: state.title.clone(),
            opened: state.opened.clone().unwrap_or_default(),
        }
    }

    /// Signals session-level changes and queued idle transcript content.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Whether unsolicited transcript updates are buffered.
    #[must_use]
    pub fn has_idle_updates(&self) -> bool {
        !self.idle.is_empty()
    }

    #[must_use]
    pub fn idle_updates(&self) -> Vec<ObservedUpdate> {
        let mut updates = Vec::new();
        self.idle.drain(&mut updates);
        updates
    }

    pub async fn next_idle_update(&self) -> Option<ObservedUpdate> {
        tokio::select! {
            biased;
            update = self.idle.recv() => update,
            _ = self.agent.closed() => None,
        }
    }

    /// Latest reported context-window usage (`used` tokens) for seeding
    /// compaction deltas at turn start.
    #[must_use]
    pub fn latest_usage(&self) -> Option<u64> {
        lock(&self.state).usage.as_ref().map(|usage| usage.used)
    }

    /// The snapshot for a publish: `Some` when session state changed since the
    /// last one.
    #[must_use]
    pub fn take_snapshot(&self) -> Option<SessionSnapshot> {
        let dirty = mem::take(&mut lock(&self.state).dirty);
        dirty.then(|| self.snapshot())
    }
}

pub struct SessionSink {
    state: Arc<Mutex<State>>,
    changes: Arc<watch::Sender<()>>,
}

impl SessionSink {
    pub(crate) async fn deliver(
        &self,
        notification: SessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        let (target, signal) = {
            let mut state = lock(&self.state);
            let (report, delivery) = classify(&notification.update);
            match &state.session_id {
                Some(id) if id.as_str() != notification.session_id.0.as_ref() => return true,
                None => {
                    if report {
                        state.opening_bytes += frame_bytes;
                        if state.opening_bytes > OPENING_BYTES {
                            return false;
                        }
                        state
                            .opening
                            .entry(notification.session_id.0.to_string())
                            .or_default()
                            .push(notification.update);
                    }
                    return true;
                }
                Some(_) => {}
            }
            if report {
                state.dirty |= state.apply_report(notification.update.clone());
            }
            let mut signal = state.dirty && report;
            let mut target = None;
            match delivery {
                TurnDelivery::None => {}
                TurnDelivery::ActiveTurnOnly => {
                    if let Some(turn) = &state.turn {
                        target = Some((
                            turn.clone(),
                            ObservedUpdate {
                                update: notification.update,
                                observed_at,
                            },
                        ));
                    }
                }
                TurnDelivery::ActiveOrIdle => {
                    let update = ObservedUpdate {
                        update: notification.update,
                        observed_at,
                    };
                    if let Some(turn) = &state.turn {
                        target = Some((turn.clone(), update));
                    } else if let Some(idle) = &state.idle {
                        idle.send_idle(update);
                        signal = true;
                    }
                }
            }
            drop(state);
            (target, signal)
        };
        if signal {
            self.changes.send_replace(());
        }
        if let Some((sender, update)) = target {
            sender.send(update).await;
        }
        true
    }
}

pub(super) fn update_sink(
    state: &Arc<Mutex<State>>,
    changes: &Arc<watch::Sender<()>>,
) -> UpdateSink {
    UpdateSink::Session(SessionSink {
        state: Arc::clone(state),
        changes: Arc::clone(changes),
    })
}

/// How an ACP session notification routes into turn transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnDelivery {
    /// Session metadata only; never enters a turn or idle queue.
    None,
    /// Telemetry (`UsageUpdate`) needed by an active turn's compaction math;
    /// never queued while idle so trailing usage updates cannot open an
    /// unprompted continuation run.
    ActiveTurnOnly,
    /// Agent transcript output routed to the active turn or buffered as idle
    /// autonomous continuation activity.
    ActiveOrIdle,
}

const fn classify(update: &SessionUpdate) -> (bool, TurnDelivery) {
    match update {
        SessionUpdate::AgentMessageChunk(_)
        | SessionUpdate::AgentThoughtChunk(_)
        | SessionUpdate::ToolCall(_)
        | SessionUpdate::ToolCallUpdate(_)
        | SessionUpdate::Plan(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_) => (false, TurnDelivery::ActiveOrIdle),
        SessionUpdate::PlanUpdate(_) => (true, TurnDelivery::ActiveOrIdle),
        SessionUpdate::UsageUpdate(_) => (true, TurnDelivery::ActiveTurnOnly),
        SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::CurrentModeUpdate(_)
        | SessionUpdate::PromptSuggestionsUpdate(_)
        | SessionUpdate::PlanRemoved(_)
        | SessionUpdate::SubagentUpdate(_) => (true, TurnDelivery::None),
        _ => (false, TurnDelivery::None),
    }
}

/// Whether a replayed update represents agent turn output rather than session
/// metadata or user input.
pub const fn is_replay_agent_update(update: &SessionUpdate) -> bool {
    matches!(classify(update).1, TurnDelivery::ActiveOrIdle)
}

impl State {
    fn apply_report(&mut self, update: SessionUpdate) -> bool {
        match update {
            SessionUpdate::ConfigOptionUpdate(update) => set_options(self, update.config_options),
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.commands = update.available_commands.into_iter().map(command).collect();
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                patch(&mut self.title, update.title);
                patch(&mut self.updated_at, update.updated_at);
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                if let Some(modes) = &mut self.modes {
                    modes.current_mode_id = update.current_mode_id;
                } else {
                    self.mode_update = Some(update.current_mode_id);
                }
            }
            SessionUpdate::PromptSuggestionsUpdate(update) => self.suggestions = Some(update),
            SessionUpdate::UsageUpdate(update) => {
                if self.turn.is_some() {
                    self.turn_usage = Some(update.clone());
                }
                self.usage = Some(update);
            }
            SessionUpdate::PlanUpdate(update) => {
                let id = match &update.plan {
                    PlanUpdateContent::Items(plan) => &plan.plan_id,
                    PlanUpdateContent::Markdown(plan) => &plan.plan_id,
                    _ => return false,
                };
                self.plans.insert(id.clone(), update.plan);
            }
            SessionUpdate::PlanRemoved(update) => {
                return self.plans.remove(&update.plan_id).is_some();
            }
            SessionUpdate::SubagentUpdate(update) => {
                self.subagents
                    .insert(update.session_id.0.to_string(), update);
            }
            _ => return false,
        }
        true
    }
}

fn patch<T>(value: &mut Option<T>, update: MaybeUndefined<T>) {
    match update {
        MaybeUndefined::Value(new) => *value = Some(new),
        MaybeUndefined::Null => *value = None,
        MaybeUndefined::Undefined => {}
    }
}

pub(super) fn options_with_mode(state: &State) -> Vec<ConfigOption> {
    with_legacy_modes(state.options.clone(), state.modes.as_ref())
}

pub(super) fn set_options(state: &mut State, options: Vec<SessionConfigOption>) {
    let options = normalize(options);
    state.opened.get_or_insert_with(|| {
        options
            .iter()
            .map(|option| (option.id.clone(), option.value.clone()))
            .collect()
    });
    state.options = options;
}

fn command(command: AvailableCommand) -> Command {
    let hint = match command.input {
        Some(AvailableCommandInput::Unstructured(input)) => Some(input.hint),
        _ => None,
    };
    let skill = command
        .meta
        .as_ref()
        .and_then(|meta| meta.get("jetbrains"))
        .and_then(|jetbrains| jetbrains.get("air"))
        .filter(|air| air.get("kind").and_then(serde_json::Value::as_str) == Some("skill"))
        .map(|air| crate::settings::Skill {
            path: air
                .get("skillPath")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        });
    Command {
        skill,
        meta: command.meta,
        name: command.name,
        description: command.description,
        hint,
    }
}

pub(super) fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("ACP session state lock poisoned")
}
