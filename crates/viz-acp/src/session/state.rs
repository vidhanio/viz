//! Collects session reports and routes ordered updates to the active or idle
//! fold.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    mem,
};

use agent_client_protocol::schema::MaybeUndefined;
use tokio::sync::{oneshot, watch};
use viz_protocol::ConfigOption;

use crate::{
    ObservedUpdate,
    lifecycle::OpenedSession,
    options::{Desired, normalize, with_legacy_modes},
    schema::{
        AvailableCommand, AvailableCommandInput, ContentBlock, SessionConfigOption,
        SessionModeState, SessionNotification, SessionUpdate, UsageUpdate,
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

#[derive(Default)]
struct Queue(VecDeque<ObservedUpdate>);

impl Queue {
    fn push(&mut self, mut update: ObservedUpdate) {
        if let Some(last) = self.0.back_mut()
            && try_coalesce(last, &mut update)
        {
            return;
        }
        if self.full() {
            self.0.pop_front();
        }
        self.0.push_back(update);
    }

    fn full(&self) -> bool {
        self.0.len() == UPDATE_CAPACITY
    }

    fn drain(&mut self) -> Vec<ObservedUpdate> {
        self.0.drain(..).collect()
    }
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
    options: Vec<ConfigOption>,
    opened: Option<Desired>,
    modes: Option<SessionModeState>,
    mode_update: Option<crate::schema::SessionModeId>,
    commands: Vec<Command>,
    usage: Option<UsageUpdate>,
    turn_usage: Option<UsageUpdate>,
    title: Option<String>,
    /// Session-level state changed since the running turn last published.
    dirty: bool,
    prompting: bool,
    prompt: Queue,
    idle: Queue,
    /// Tool calls whose last report left them pending or in progress. A turn
    /// can report on a call an earlier turn opened.
    open_tools: HashSet<String>,
}

pub enum SessionCommand {
    Bind(Box<OpenedSession>, bool, oneshot::Sender<()>),
    Snapshot(oneshot::Sender<SessionSnapshot>),
    Options(oneshot::Sender<Vec<ConfigOption>>),
    HasIdle(oneshot::Sender<bool>),
    Begin(
        QueueKind,
        oneshot::Sender<(Vec<ObservedUpdate>, Option<u64>)>,
    ),
    Drain(QueueKind, oneshot::Sender<Vec<ObservedUpdate>>),
    EndPrompt(oneshot::Sender<Option<UsageUpdate>>),
    Report(Box<SessionUpdate>, oneshot::Sender<()>),
    Prepare(
        Box<super::drive::Batch>,
        oneshot::Sender<super::drive::Batch>,
    ),
}

#[derive(Clone, Copy)]
pub enum QueueKind {
    Idle,
    Prompt,
}

pub struct SessionSink {
    state: State,
    images: bool,
    changes: watch::Sender<()>,
    updates: watch::Sender<()>,
}

impl SessionSink {
    pub fn new(changes: watch::Sender<()>, updates: watch::Sender<()>) -> Self {
        Self {
            state: State::default(),
            images: false,
            changes,
            updates,
        }
    }

    pub fn command(&mut self, command: SessionCommand, host: &crate::local_io::Host) {
        let state = &mut self.state;
        match command {
            SessionCommand::Bind(opened, images, reply) => {
                state.bind(*opened);
                self.images = images;
                let _ = reply.send(());
            }
            SessionCommand::Snapshot(reply) => {
                let _ = reply.send(state.snapshot(self.images));
            }
            SessionCommand::Options(reply) => {
                let _ = reply.send(state.options());
            }
            SessionCommand::HasIdle(reply) => {
                let _ = reply.send(!state.idle.0.is_empty());
            }
            SessionCommand::Begin(kind, reply) => {
                if matches!(kind, QueueKind::Prompt) {
                    state.prompting = true;
                    state.turn_usage = None;
                }
                let _ = reply.send((
                    state.idle.drain(),
                    state.usage.as_ref().map(|usage| usage.used),
                ));
            }
            SessionCommand::Drain(kind, reply) => {
                let _ = reply.send(match kind {
                    QueueKind::Idle => state.idle.drain(),
                    QueueKind::Prompt => state.prompt.drain(),
                });
            }
            SessionCommand::EndPrompt(reply) => {
                state.prompting = false;
                let _ = reply.send(state.turn_usage.take());
            }
            SessionCommand::Report(report, reply) => {
                state.apply_report(*report);
                state.dirty = true;
                self.changes.send_replace(());
                let _ = reply.send(());
            }
            SessionCommand::Prepare(batch, reply) => {
                let mut batch = *batch;
                state.prepare(&mut batch, host);
                batch.snapshot = mem::take(&mut state.dirty).then(|| state.snapshot(self.images));
                let _ = reply.send(batch);
            }
        }
    }

    pub const fn prompt_boundary(&mut self) {
        self.state.prompting = false;
    }

    pub fn can_read(&self) -> bool {
        !self.state.prompting || !self.state.prompt.full()
    }

    pub fn deliver(
        &mut self,
        notification: SessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        let state = &mut self.state;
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
        let queue = match (delivery, state.prompting) {
            (TurnDelivery::ActiveOrIdle | TurnDelivery::ActiveTurnOnly, true) => {
                Some(&mut state.prompt)
            }
            (TurnDelivery::ActiveOrIdle, false) => {
                signal = true;
                Some(&mut state.idle)
            }
            _ => None,
        };
        if let Some(queue) = queue {
            let was_empty = queue.0.is_empty();
            queue.push(ObservedUpdate {
                update: notification.update,
                observed_at,
            });
            if was_empty {
                self.updates.send_replace(());
            }
        }
        if signal {
            self.changes.send_replace(());
        }
        true
    }
}

impl State {
    pub(super) fn set_tool_open(&mut self, id: &str, open: bool) {
        if open {
            self.open_tools.insert(id.to_owned());
        } else {
            self.open_tools.remove(id);
        }
    }

    pub(super) fn is_tool_open(&self, id: &str) -> bool {
        self.open_tools.contains(id)
    }

    pub(super) fn session_id(&self) -> &str {
        self.session_id.as_deref().expect("bound ACP session")
    }

    fn bind(&mut self, opened: OpenedSession) {
        let session_id = opened.id.0.to_string();
        if let Some(updates) = mem::take(&mut self.opening).remove(&session_id) {
            for update in updates {
                self.apply_report(update);
            }
        }
        self.session_id = Some(session_id);
        if let Some(mut modes) = opened.modes {
            if let Some(current_id) = self.mode_update.take() {
                modes.current_mode_id = current_id;
            }
            self.modes = Some(modes);
        }
        if let Some(options) = opened.options {
            set_options(self, options);
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        with_legacy_modes(self.options.clone(), self.modes.as_ref())
    }

    fn snapshot(&self, images: bool) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id().to_owned(),
            options: self.options(),
            commands: self.commands.clone(),
            modes: self.modes.clone(),
            images,
            usage: self.usage.clone(),
            title: self.title.clone(),
            opened: self.opened.clone().unwrap_or_default(),
        }
    }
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
        | SessionUpdate::PlanUpdate(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_) => (false, TurnDelivery::ActiveOrIdle),
        SessionUpdate::UsageUpdate(_) => (true, TurnDelivery::ActiveTurnOnly),
        SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::CurrentModeUpdate(_) => (true, TurnDelivery::None),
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
                let before = self.title.clone();
                patch(&mut self.title, update.title);
                return self.title != before;
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                if let Some(modes) = &mut self.modes {
                    modes.current_mode_id = update.current_mode_id;
                } else {
                    self.mode_update = Some(update.current_mode_id);
                }
            }
            SessionUpdate::UsageUpdate(update) => {
                if self.prompting {
                    self.turn_usage = Some(update.clone());
                }
                self.usage = Some(update);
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

fn set_options(state: &mut State, options: Vec<SessionConfigOption>) {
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
