//! Live ACP update normalization, tool and terminal tracking, and coalesced
//! update queues.
//!
//! The normalizer is the session state owned by the connection actor task. It
//! filters updates for the bound session, folds session-level reports, tracks
//! open tools and terminals, and buffers turn output until the turn driver
//! drains or prepares it.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    mem,
};

use agent_client_protocol::schema::MaybeUndefined;
use base64::Engine as _;
use tokio::sync::{mpsc, oneshot, watch};
use viz_protocol::{
    ConfigOption, Exit, NoticeSeverity, SessionNotice, SlashCommand, StopReason, SubagentInfo,
    SubagentState, Terminal,
};

use super::bound_session::{BoundMeta, SessionSnapshot};
use crate::{
    Body, LiveTurn, ObservedUpdate, Output, Sighting,
    client::OpenedSession,
    options::{Desired, normalize},
    schema::{
        self, AvailableCommand, AvailableCommandInput, ContentBlock, IdleStateUpdate,
        SessionConfigOption, SessionUpdate, StateUpdate, SubagentUpdate, TerminalOutputChunk,
        TerminalUpdate, UpdateSessionNotification, UsageUpdate,
    },
    work::Work,
};

fn send_reply<T>(reply: oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        tracing::trace!("session caller dropped its reply");
    }
}

/// Maximum number of updates queued for a turn or idle session.
pub(super) const UPDATE_CAPACITY: usize = 256;
/// Adjacent text chunks coalesce up to one transcript segment before taking a
/// second queue slot.
const COALESCE_TEXT_BYTES: usize = 4096;
const OPENING_BYTES: usize = 32 * 1024 * 1024;

/// Whether a queued update arrived after the harness took the current prompt
/// (`prompt_written` on v1, `prompt_accepted` on v2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTiming {
    /// Buffered while idle or arrived before the prompt was taken; published
    /// to the transcript, never evidence that the current prompt executed.
    BeforePromptTaken,
    /// Arrived after the harness took the current prompt.
    AfterPromptTaken,
}

/// An update queued by the normalizer together with its prompt-taking timing.
pub struct QueuedUpdate {
    pub(super) update: ObservedUpdate,
    pub(super) timing: UpdateTiming,
}

#[derive(Default)]
struct Queue(VecDeque<QueuedUpdate>);

impl Queue {
    fn push(&mut self, mut update: QueuedUpdate) {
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

    fn drain(&mut self) -> Vec<QueuedUpdate> {
        self.0.drain(..).collect()
    }
}

fn try_coalesce(last: &mut QueuedUpdate, next: &mut QueuedUpdate) -> bool {
    if last.timing != next.timing {
        return false;
    }
    let last = &mut last.update;
    let next = &mut next.update;
    let (previous, incoming) = match (&mut last.update, &mut next.update) {
        (
            SessionUpdate::AgentMessageChunk(previous),
            SessionUpdate::AgentMessageChunk(incoming),
        )
        | (
            SessionUpdate::AgentThoughtChunk(previous),
            SessionUpdate::AgentThoughtChunk(incoming),
        ) if previous.message_id == incoming.message_id => {
            (&mut previous.content, &incoming.content)
        }
        (
            SessionUpdate::CompactionSummaryChunk(previous),
            SessionUpdate::CompactionSummaryChunk(incoming),
        ) if previous.compaction_id == incoming.compaction_id => {
            (&mut previous.content, &incoming.content)
        }
        (
            SessionUpdate::SessionMessageChunk(previous),
            SessionUpdate::SessionMessageChunk(incoming),
        ) if previous.message_id == incoming.message_id => {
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

/// How an ACP session notification routes into turn transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnDelivery {
    /// Session metadata only; never enters a turn or idle queue.
    None,
    /// Telemetry, terminal output, and state reports that wake a running
    /// turn; never queued while idle, so they cannot open an unprompted
    /// continuation run on their own.
    ActiveTurnOnly,
    /// Agent transcript output routed to the active turn or buffered as idle
    /// autonomous continuation activity.
    ActiveOrIdle,
}

/// Whether `update` emits transcript content (prose, tool calls, plans,
/// compactions, or session messages) as opposed to control or session state.
pub(super) const fn emits_content(update: &SessionUpdate) -> bool {
    matches!(classify(update).1, TurnDelivery::ActiveOrIdle)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
const fn classify(update: &SessionUpdate) -> (bool, TurnDelivery) {
    match update {
        SessionUpdate::AgentMessageChunk(_)
        | SessionUpdate::AgentThoughtChunk(_)
        | SessionUpdate::AgentMessage(_)
        | SessionUpdate::AgentThought(_)
        | SessionUpdate::ToolCallUpdate(_)
        | SessionUpdate::ToolCallContentChunk(_)
        | SessionUpdate::PlanUpdate(_)
        | SessionUpdate::PlanRemoved(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_)
        | SessionUpdate::SessionMessage(_)
        | SessionUpdate::SessionMessageChunk(_) => (false, TurnDelivery::ActiveOrIdle),
        SessionUpdate::UsageUpdate(_)
        | SessionUpdate::StateUpdate(_)
        | SessionUpdate::TerminalUpdate(_)
        | SessionUpdate::TerminalOutputChunk(_) => (true, TurnDelivery::ActiveTurnOnly),
        SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::SubagentUpdate(_) => (true, TurnDelivery::None),
        // User messages echo what viz sent; ACP may add other kinds.
        _ => (false, TurnDelivery::None),
    }
}

/// What the harness last said it is doing in the foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Foreground {
    /// No state reported, or a state this client does not know.
    #[default]
    Unknown,
    Running,
    RequiresAction,
    Idle,
}

impl Foreground {
    pub(super) const fn busy(self) -> bool {
        matches!(self, Self::Running | Self::RequiresAction)
    }
}

/// Where a prompt's turn is in the harness's state reports. A turn ends at
/// the first idle report after the harness accepted the prompt and ran it.
#[derive(Debug)]
enum PromptPhase {
    /// No running report since the prompt began; an idle report now is left
    /// over from before it, unless the prompt was already accepted.
    Unobserved,
    Active,
    /// Went idle before the acceptance arrived.
    Idle(IdleStateUpdate),
}

/// The prompt whose turn the session is routing updates to.
struct PromptTurn {
    /// The harness has the prompt, so an idle report can end its turn: a v2
    /// harness accepted it, or a v1 prompt was written.
    taken: bool,
    phase: PromptPhase,
    ended: oneshot::Sender<IdleStateUpdate>,
}

/// The latest state of one terminal, as the harness reported it.
#[derive(Debug, Default)]
struct TerminalRecord {
    output: Vec<u8>,
    truncated: bool,
    exit: Option<Exit>,
}

impl TerminalRecord {
    fn append(&mut self, bytes: &[u8]) {
        self.output.extend_from_slice(bytes);
        let excess = self.output.len().saturating_sub(TERMINAL_OUTPUT_BYTES);
        if excess > 0 {
            self.output.drain(..excess);
            self.truncated = true;
        }
    }

    fn snapshot(&self, id: &str) -> Terminal {
        Terminal {
            id: id.to_owned(),
            output: String::from_utf8_lossy(&self.output).into_owned(),
            truncated: self.truncated,
            exit: self.exit.clone(),
        }
    }
}

/// Retained output per terminal, like a host terminal's tail.
const TERMINAL_OUTPUT_BYTES: usize = 1024 * 1024;
/// Exited terminals kept for calls that report them later.
const EXITED_TERMINALS: usize = 16;

/// Decodes a terminal update's base64 bytes.
fn terminal_bytes(data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .inspect_err(|error| {
            tracing::debug!(
                error = error as &dyn std::error::Error,
                "dropping terminal output that is not base64"
            );
        })
        .ok()
}

/// Session state the reader task updates as notifications arrive.
#[derive(Default)]
pub struct State {
    /// Updates for other sessions of the process are ignored once the session
    /// is known.
    session_id: Option<String>,
    opening: HashMap<String, Vec<SessionUpdate>>,
    opening_bytes: usize,
    options: Vec<ConfigOption>,
    opened: Option<Desired>,
    commands: Vec<SlashCommand>,
    usage: Option<UsageUpdate>,
    turn_usage: Option<UsageUpdate>,
    title: Option<String>,
    subagents: Vec<SubagentInfo>,
    work: Work,
    /// Session-level state changed since the running turn last published.
    dirty: bool,
    /// The message a v2 harness accepted the running prompt as, until the
    /// turn publishes it.
    accepted: Option<String>,
    foreground: Foreground,
    /// The prompt whose turn is running, which takes the session's output.
    turn: Option<PromptTurn>,
    prompt: Queue,
    idle: Queue,
    /// Tool calls whose last report left them pending or in progress. A turn
    /// can report on a call an earlier turn opened.
    open_tools: HashSet<String>,
    /// Every tool call the session reported.
    seen_tools: HashSet<String>,
    terminals: HashMap<String, TerminalRecord>,
    /// Exited terminals, oldest first.
    exited: VecDeque<String>,
    /// The terminals each tool call's content links.
    tool_terminals: HashMap<String, Vec<String>>,
    /// A history replay being collected.
    replay: Option<Replay>,
}

/// The user messages a history replay has shown so far.
struct Replay {
    ids: HashSet<String>,
    done: oneshot::Sender<HashSet<String>>,
}

impl Replay {
    /// Notes a replayed update, returning the ids once the replay completes.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only user messages and the completion marker matter to a replay"
    )]
    fn see(&mut self, update: &SessionUpdate) -> bool {
        match update {
            SessionUpdate::UserMessage(message) => {
                self.ids.insert(message.message_id.0.to_string());
                false
            }
            SessionUpdate::UserMessageChunk(chunk) => {
                self.ids.insert(chunk.message_id.0.to_string());
                false
            }
            SessionUpdate::ReplayComplete(_) => true,
            _ => false,
        }
    }
}

/// Pending output and current context usage when a turn starts.
pub struct BeginTurn {
    pub updates: Vec<ObservedUpdate>,
    pub usage: Option<u64>,
}

pub enum SessionCommand {
    Bind(Box<OpenedSession>, Box<BoundMeta>, oneshot::Sender<()>),
    Snapshot(oneshot::Sender<SessionSnapshot>),
    Options(oneshot::Sender<Vec<ConfigOption>>),
    HasIdle(oneshot::Sender<bool>),
    Begin(Begin, oneshot::Sender<BeginTurn>),
    Drain(QueueKind, oneshot::Sender<Vec<QueuedUpdate>>),
    EndPrompt(oneshot::Sender<Option<UsageUpdate>>),
    Report(Box<SessionUpdate>, oneshot::Sender<()>),
    Prepare(Box<Batch>, oneshot::Sender<Batch>),
    /// Starts collecting a history replay, which then reaches no turn, or
    /// abandons one.
    Replay(
        Option<oneshot::Sender<HashSet<String>>>,
        oneshot::Sender<()>,
    ),
}

#[derive(Clone, Copy)]
pub enum QueueKind {
    Idle,
    Prompt,
}

/// A turn starting: a followed turn, or a prompt's, which hears of its idle
/// report through the sender.
pub enum Begin {
    Follow,
    Prompt(oneshot::Sender<IdleStateUpdate>),
}

pub struct SessionSink {
    state: State,
    meta: BoundMeta,
    changes: watch::Sender<()>,
    updates: watch::Sender<()>,
    notices: Option<mpsc::Sender<SessionNotice>>,
}

impl SessionSink {
    pub fn new(
        changes: watch::Sender<()>,
        updates: watch::Sender<()>,
        notices: Option<mpsc::Sender<SessionNotice>>,
    ) -> Self {
        Self {
            state: State::default(),
            meta: BoundMeta::default(),
            changes,
            updates,
            notices,
        }
    }

    pub fn command(&mut self, command: SessionCommand) {
        let state = &mut self.state;
        match command {
            SessionCommand::Bind(opened, meta, reply) => {
                state.bind(*opened);
                self.meta = *meta;
                send_reply(reply, ());
            }
            SessionCommand::Snapshot(reply) => {
                send_reply(reply, state.snapshot(&self.meta));
            }
            SessionCommand::Options(reply) => {
                send_reply(reply, state.options());
            }
            SessionCommand::HasIdle(reply) => {
                send_reply(reply, !state.idle.0.is_empty());
            }
            SessionCommand::Begin(kind, reply) => {
                send_reply(reply, state.begin(kind));
            }
            SessionCommand::Drain(kind, reply) => {
                send_reply(
                    reply,
                    match kind {
                        QueueKind::Idle => state.idle.drain(),
                        QueueKind::Prompt => state.prompt.drain(),
                    },
                );
            }
            SessionCommand::EndPrompt(reply) => {
                state.turn = None;
                send_reply(reply, state.turn_usage.take());
            }
            SessionCommand::Report(report, reply) => {
                state.apply_report(*report);
                state.dirty = true;
                self.changes.send_replace(());
                send_reply(reply, ());
            }
            SessionCommand::Replay(done, reply) => {
                state.replay = done.map(|done| Replay {
                    ids: HashSet::new(),
                    done,
                });
                send_reply(reply, ());
            }
            SessionCommand::Prepare(batch, reply) => {
                let mut batch = *batch;
                state.prepare(&mut batch);
                batch.snapshot = mem::take(&mut state.dirty).then(|| state.snapshot(&self.meta));
                batch.accepted = state.accepted.take();
                send_reply(reply, batch);
            }
        }
    }

    /// Stops routing output to the prompt's turn, which is over.
    pub fn prompt_boundary(&mut self) {
        self.state.turn = None;
    }

    /// A v1 prompt is on the harness's pipe. Its answer ends the turn, so the
    /// turn takes an idle report from here; nothing confirms the harness took
    /// the prompt.
    pub fn prompt_written(&mut self) {
        self.prompt_taken();
    }

    /// A v2 harness inserted the running prompt as `message`: the evidence a
    /// recovery can rely on, published with the turn's next batch.
    pub fn prompt_accepted(&mut self, message: String) {
        if self.state.turn.is_none() {
            return;
        }
        self.state.accepted = Some(message);
        self.changes.send_replace(());
        self.prompt_taken();
    }

    fn prompt_taken(&mut self) {
        let Some(turn) = &mut self.state.turn else {
            return;
        };
        turn.taken = true;
        if matches!(turn.phase, PromptPhase::Idle(_))
            && let Some(turn) = self.state.turn.take()
            && let PromptPhase::Idle(idle) = turn.phase
        {
            send_reply(turn.ended, idle);
        }
    }

    pub fn can_read(&self) -> bool {
        self.state.turn.is_none() || !self.state.prompt.full()
    }

    /// Applies a session-level report without routing it to a turn.
    pub fn observe(&mut self, notification: UpdateSessionNotification) {
        if self.state.session_id.as_deref() == Some(notification.session_id.0.as_ref()) {
            self.state.apply_report(notification.update);
        }
    }

    pub fn deliver(
        &mut self,
        notification: UpdateSessionNotification,
        observed_at: i64,
        frame_bytes: usize,
    ) -> bool {
        let state = &mut self.state;
        let (report, delivery) = classify(&notification.update);
        match &state.session_id {
            Some(id) if id.as_str() != notification.session_id.0.as_ref() => return true,
            None if report => return state.buffer_opening(notification, frame_bytes),
            None => return true,
            Some(_) => {}
        }
        if state.replaying(&notification.update) {
            return true;
        }
        if let SessionUpdate::Notice(notice) = notification.update {
            if let Some(notices) = &self.notices
                && notices.try_send(map_notice(notice)).is_err()
            {
                tracing::debug!("dropping live ACP notice; receiver full or closed");
            }
            return true;
        }
        if report {
            state.dirty |= state.apply_report(notification.update.clone());
        }
        let sighting = state.sight(&notification.update);
        if let SessionUpdate::ToolCallUpdate(update) = &notification.update
            && state.work.tool(update)
        {
            state.dirty = true;
            self.changes.send_replace(());
        }
        let signal =
            (state.dirty && report) || matches!(notification.update, SessionUpdate::StateUpdate(_));
        if let SessionUpdate::StateUpdate(update) = &notification.update {
            state.track_prompt(update);
        }
        let queued = state.enqueue(
            delivery,
            ObservedUpdate {
                update: notification.update,
                observed_at,
                sighting,
            },
        );
        if queued.woke_queue {
            self.updates.send_replace(());
        }
        if signal || queued.idle_activity {
            self.changes.send_replace(());
        }
        true
    }
}

struct Enqueued {
    woke_queue: bool,
    idle_activity: bool,
}

impl State {
    fn enqueue(&mut self, delivery: TurnDelivery, update: ObservedUpdate) -> Enqueued {
        let timing = if self.turn.as_ref().is_some_and(|turn| turn.taken) {
            UpdateTiming::AfterPromptTaken
        } else {
            UpdateTiming::BeforePromptTaken
        };
        let (queue, idle_activity) = match (delivery, self.turn.is_some()) {
            (TurnDelivery::ActiveOrIdle | TurnDelivery::ActiveTurnOnly, true) => {
                (&mut self.prompt, false)
            }
            (TurnDelivery::ActiveOrIdle, false) => (&mut self.idle, true),
            _ => {
                return Enqueued {
                    woke_queue: false,
                    idle_activity: false,
                };
            }
        };
        let woke_queue = queue.0.is_empty();
        queue.push(QueuedUpdate { update, timing });
        Enqueued {
            woke_queue,
            idle_activity,
        }
    }

    /// Whether `update` belongs to a history replay, which reaches no turn.
    fn replaying(&mut self, update: &SessionUpdate) -> bool {
        let Some(replay) = &mut self.replay else {
            return false;
        };
        if replay.see(update)
            && let Some(replay) = self.replay.take()
        {
            send_reply(replay.done, replay.ids);
        }
        true
    }

    /// Starts filling a turn from updates buffered while no turn ran. The
    /// caller owns the returned batch and must apply all of it to that turn.
    fn begin(&mut self, begin: Begin) -> BeginTurn {
        if let Begin::Prompt(ended) = begin {
            self.turn = Some(PromptTurn {
                taken: false,
                phase: PromptPhase::Unobserved,
                ended,
            });
            self.turn_usage = None;
            self.accepted = None;
        }
        BeginTurn {
            updates: self
                .idle
                .drain()
                .into_iter()
                .map(|queued| queued.update)
                .collect(),
            usage: self.usage.as_ref().map(|usage| usage.used),
        }
    }

    /// Keeps a report that arrived before the session was bound, returning
    /// `false` once the buffer overflows.
    fn buffer_opening(&mut self, notification: UpdateSessionNotification, bytes: usize) -> bool {
        self.opening_bytes += bytes;
        if self.opening_bytes > OPENING_BYTES {
            return false;
        }
        self.opening
            .entry(notification.session_id.0.to_string())
            .or_default()
            .push(notification.update);
        true
    }

    /// Readies a batch for publishing: terminal output filled into its
    /// calls, and the harness's foreground state.
    fn prepare(&mut self, batch: &mut Batch) {
        self.track_tools(&batch.entries, &mut batch.reopened);
        let lookup = |id: &str| self.terminals.get(id).map(|record| record.snapshot(id));
        for output in &mut batch.entries {
            match output {
                Output::Entry { entry, .. } => {
                    if let Body::Tool(tool) = &mut entry.body {
                        crate::tool::fill_terminals(tool, lookup);
                    }
                }
                Output::ToolPatch(patch) => {
                    let terminals = self
                        .tool_terminals
                        .get(&patch.id)
                        .into_iter()
                        .flatten()
                        .filter_map(|id| lookup(id))
                        .collect();
                    patch.fields.set_terminals(terminals);
                }
            }
        }
        if let Some(live) = &mut batch.live {
            for entry in &mut live.entries {
                if let Body::Tool(tool) = &mut entry.body {
                    crate::tool::fill_terminals(tool, lookup);
                }
            }
        }
        batch.foreground = self.foreground;
    }

    /// Whether a tool report is the session's first for its call, recording
    /// the terminals its content links.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only tool reports name tool calls; other and future kinds are not sightings"
    )]
    fn sight(&mut self, update: &SessionUpdate) -> Sighting {
        let (id, content) = match update {
            SessionUpdate::ToolCallUpdate(update) => (
                &update.tool_call_id,
                match &update.content {
                    MaybeUndefined::Value(content) => content.iter().collect(),
                    MaybeUndefined::Null | MaybeUndefined::Undefined => Vec::new(),
                },
            ),
            SessionUpdate::ToolCallContentChunk(chunk) => {
                (&chunk.tool_call_id, vec![&chunk.content])
            }
            _ => return Sighting::Known,
        };
        let id = id.0.to_string();
        for item in content {
            if let schema::ToolCallContent::Terminal(terminal) = item {
                let linked = self.tool_terminals.entry(id.clone()).or_default();
                let terminal = terminal.terminal_id.0.to_string();
                if !linked.contains(&terminal) {
                    linked.push(terminal);
                }
            }
        }
        if self.seen_tools.insert(id) {
            Sighting::New
        } else {
            Sighting::Known
        }
    }

    /// Ends the prompt's turn at its idle report.
    fn track_prompt(&mut self, update: &StateUpdate) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        match update {
            StateUpdate::Running(_) | StateUpdate::RequiresAction(_) => {
                turn.phase = PromptPhase::Active;
            }
            StateUpdate::Idle(idle) => match (&turn.phase, turn.taken) {
                (PromptPhase::Active | PromptPhase::Unobserved, true) => {
                    if let Some(turn) = self.turn.take() {
                        send_reply(turn.ended, idle.clone());
                    }
                }
                (PromptPhase::Active | PromptPhase::Idle(_), false) => {
                    turn.phase = PromptPhase::Idle(idle.clone());
                }
                (PromptPhase::Unobserved, false) | (PromptPhase::Idle(_), true) => {}
            },
            StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => {}
        }
    }

    fn apply_terminal(&mut self, update: TerminalUpdate) {
        let id = update.terminal_id.0.to_string();
        let record = self.terminals.entry(id.clone()).or_default();
        if let MaybeUndefined::Value(output) = update.output
            && let Some(bytes) = terminal_bytes(&output.data)
        {
            record.output.clear();
            record.truncated = false;
            record.append(&bytes);
        }
        if let MaybeUndefined::Value(status) = update.exit_status {
            let exited = record.exit.is_none();
            record.exit = Some(Exit {
                code: status.exit_code,
                signal: status.signal,
            });
            if exited {
                self.exited.push_back(id);
                if self.exited.len() > EXITED_TERMINALS
                    && let Some(oldest) = self.exited.pop_front()
                {
                    self.terminals.remove(&oldest);
                }
            }
        }
    }

    fn append_terminal(&mut self, chunk: &TerminalOutputChunk) {
        if let Some(bytes) = terminal_bytes(&chunk.data) {
            self.terminals
                .entry(chunk.terminal_id.0.to_string())
                .or_default()
                .append(&bytes);
        }
    }

    /// Records which calls are open in the session, which outlives turns, and
    /// keeps `reopened` to the calls from earlier turns that this turn reported
    /// on and that are still open. A report without a status leaves a call as
    /// it was.
    fn track_tools(&mut self, entries: &[Output], reopened: &mut HashSet<String>) {
        for output in entries {
            match output {
                Output::Entry { entry, .. } => {
                    if let Body::Tool(tool) = &entry.body {
                        self.set_tool_open(&tool.id, !tool.status.is_settled());
                    }
                }
                Output::ToolPatch(patch) => {
                    if let Some(status) = patch.status() {
                        self.set_tool_open(&patch.id, !status.is_settled());
                    }
                    if self.is_tool_open(&patch.id) {
                        reopened.insert(patch.id.clone());
                    } else {
                        reopened.remove(&patch.id);
                    }
                }
            }
        }
    }

    fn set_tool_open(&mut self, id: &str, open: bool) {
        if open {
            self.open_tools.insert(id.to_owned());
        } else {
            self.open_tools.remove(id);
        }
    }

    fn is_tool_open(&self, id: &str) -> bool {
        self.open_tools.contains(id)
    }

    fn session_id(&self) -> &str {
        self.session_id.as_deref().expect("bound ACP session")
    }

    fn bind(&mut self, opened: OpenedSession) {
        let session_id = opened.id.clone();
        if let Some(updates) = mem::take(&mut self.opening).remove(&session_id) {
            for update in updates {
                self.apply_report(update);
            }
        }
        self.session_id = Some(session_id);
        if let Some(options) = opened.options {
            self.set_options(options);
        }
        if !opened.commands.is_empty() {
            self.commands = opened.commands.iter().map(command).collect();
        }
    }

    fn options(&self) -> Vec<ConfigOption> {
        self.options.clone()
    }

    fn snapshot(&self, meta: &BoundMeta) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id().to_owned(),
            options: self.options(),
            commands: self.commands.clone(),
            images: meta.attachments.images,
            audio: meta.attachments.audio,
            can_fork: meta.can_fork,
            agent_info: meta.agent_info.clone(),
            usage: self.usage.clone(),
            title: self.title.clone(),
            subagents: self.subagents.clone(),
            work: self.work.clone(),
            opened: self.opened.clone().unwrap_or_default(),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    fn apply_report(&mut self, update: SessionUpdate) -> bool {
        match update {
            SessionUpdate::ConfigOptionUpdate(update) => self.set_options(update.config_options),
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.commands = update.available_commands.iter().map(command).collect();
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                let before = self.title.clone();
                patch(&mut self.title, update.title);
                return self.title != before;
            }
            SessionUpdate::StateUpdate(update) => {
                let changed = self.work.state(&update);
                self.foreground = match update {
                    StateUpdate::Running(_) => Foreground::Running,
                    StateUpdate::RequiresAction(_) => Foreground::RequiresAction,
                    StateUpdate::Idle(_) => Foreground::Idle,
                    StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => Foreground::Unknown,
                };
                return changed;
            }
            SessionUpdate::TerminalUpdate(update) => {
                let changed = self.work.terminal(&update);
                self.apply_terminal(update);
                return changed;
            }
            SessionUpdate::TerminalOutputChunk(chunk) => {
                self.append_terminal(&chunk);
                return false;
            }
            SessionUpdate::UsageUpdate(update) => {
                if self.turn.is_some() {
                    self.turn_usage = Some(update.clone());
                }
                self.usage = Some(update);
            }
            SessionUpdate::SubagentUpdate(update) => {
                return self.apply_subagent_update(update);
            }
            // ACP may add notifications with no session-level state.
            _ => return false,
        }
        true
    }

    fn apply_subagent_update(&mut self, update: SubagentUpdate) -> bool {
        let session_id = update.session_id.0.to_string();
        let (index, inserted) = if let Some(index) = self
            .subagents
            .iter()
            .position(|existing| existing.session_id == session_id)
        {
            (index, false)
        } else {
            self.subagents.push(SubagentInfo {
                session_id,
                title: None,
                description: None,
                state: None,
                can_cancel: false,
                cwd: None,
            });
            (self.subagents.len() - 1, true)
        };
        let entry = &mut self.subagents[index];
        let before = (!inserted).then(|| entry.clone());
        patch(&mut entry.title, update.title);
        patch(&mut entry.description, update.description);
        match update.capabilities {
            MaybeUndefined::Value(capabilities) => entry.can_cancel = capabilities.cancel.is_some(),
            MaybeUndefined::Null => entry.can_cancel = false,
            MaybeUndefined::Undefined => {}
        }
        match update.state {
            MaybeUndefined::Value(state) => entry.state = Some(map_subagent_state(state)),
            MaybeUndefined::Null => entry.state = None,
            MaybeUndefined::Undefined => {}
        }
        match update.cwd {
            MaybeUndefined::Value(cwd) => {
                entry.cwd = Some(cwd.into_inner().to_string_lossy().into_owned());
            }
            MaybeUndefined::Null => entry.cwd = None,
            MaybeUndefined::Undefined => {}
        }
        before.is_none_or(|previous| previous != *entry)
    }

    fn set_options(&mut self, options: Vec<SessionConfigOption>) {
        let options = normalize(options);
        self.opened.get_or_insert_with(|| {
            options
                .iter()
                .map(|option| (option.id.clone(), option.value()))
                .collect()
        });
        self.options = options;
    }
}

fn map_subagent_state(state: StateUpdate) -> SubagentState {
    match state {
        StateUpdate::Running(_) => SubagentState::Running,
        StateUpdate::Idle(idle) => SubagentState::Idle {
            stop_reason: idle.stop_reason.map(stop_reason),
        },
        StateUpdate::RequiresAction(_) => SubagentState::RequiresAction,
        StateUpdate::Unknown(_) | StateUpdate::Other(_) | _ => SubagentState::Unknown,
    }
}

/// The stop reason viz records for one the harness reported.
pub(super) fn stop_reason(reason: schema::StopReason) -> StopReason {
    match reason {
        schema::StopReason::EndTurn => StopReason::EndTurn,
        schema::StopReason::MaxTokens => StopReason::MaxTokens,
        schema::StopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
        schema::StopReason::Refusal => StopReason::Refusal,
        schema::StopReason::Cancelled => StopReason::Cancelled,
        schema::StopReason::Error(_) => StopReason::Error,
        schema::StopReason::Other(other) => StopReason::Other(other.stop_reason),
        _ => StopReason::Other("unknown".to_owned()),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP NoticeSeverity is non-exhaustive; unknown or custom severities map to Info"
)]
fn map_notice(notice: schema::Notice) -> SessionNotice {
    let severity = match notice.severity {
        schema::NoticeSeverity::Warning => NoticeSeverity::Warning,
        schema::NoticeSeverity::Error => NoticeSeverity::Error,
        // `Info` and future/custom ACP severities map to `Info`.
        _ => NoticeSeverity::Info,
    };
    SessionNotice {
        severity,
        title: notice.title,
        description: notice.description,
    }
}

fn patch<T>(value: &mut Option<T>, update: MaybeUndefined<T>) {
    match update {
        MaybeUndefined::Value(new) => *value = Some(new),
        MaybeUndefined::Null => *value = None,
        MaybeUndefined::Undefined => {}
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; other commands and inputs carry no hint"
)]
fn command(command: &AvailableCommand) -> SlashCommand {
    let hint = match &command {
        AvailableCommand::Command(command) => match &command.input {
            Some(AvailableCommandInput::Text(input)) => Some(input.hint.clone()),
            _ => None,
        },
        _ => None,
    };
    SlashCommand {
        name: command.name().to_owned(),
        description: command.description().to_owned(),
        hint,
    }
}

pub struct Batch {
    pub(super) entries: Vec<Output>,
    pub(super) live: Option<LiveTurn>,
    pub(super) reopened: HashSet<String>,
    pub(super) snapshot: Option<SessionSnapshot>,
    pub(super) accepted: Option<String>,
    pub(super) foreground: Foreground,
}

impl Batch {
    /// Whether this batch carries emitted transcript entries or live prose,
    /// as opposed to only a session snapshot or acceptance marker.
    pub(super) fn contents_emitted(&self) -> bool {
        !self.entries.is_empty()
            || self
                .live
                .as_ref()
                .is_some_and(|live| !live.entries.is_empty())
    }
}
