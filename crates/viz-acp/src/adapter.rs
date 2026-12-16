//! The one task that owns a session's normalization state and turns ACP
//! traffic into [`HarnessEvent`]s, in the order the harness sent it.

use std::{
    collections::{HashMap, VecDeque},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use agent_client_protocol::{
    JsonRpcResponse,
    schema::MaybeUndefined,
    v1::{
        Responder,
        schema::{
            CompactionId, CompactionStatus, CompactionUpdate, ContentChunk,
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
            ElicitationMode, MessageId, Notice, PromptResponse, RequestPermissionRequest,
            RequestPermissionResponse, SessionConfigOption, SessionUpdate, StopReason, ToolCall,
            ToolCallId, ToolCallUpdate, UsageUpdate,
        },
    },
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    DeltaKind, EntryId, HarnessOption, NoticeLevel, RequestId, SlashCommand, ToolStatus,
    TurnOutcome, Usage,
};

use crate::{
    Error, PendingQuestion,
    convert::{CappedTool, Text as _, ToViz},
    question::{Form, Permission},
};

/// The stream of everything a session reports.
///
/// It ends after [`HarnessEvent::Exited`], or once the session is dropped.
pub type Events = mpsc::Receiver<HarnessEvent>;

/// Events waiting for the session's reader before snapshots coalesce.
const EVENT_QUEUE: usize = 64;

/// What a tool or plan still running at the end of its turn reports.
const UNFINISHED: &str = "The turn ended before this finished.";

/// Something a harness session reported, as `viz-protocol` data.
///
/// Transcript events carry an adapter-minted [`EntryId`]: deltas with the same
/// id extend one block, and a tool keeps its id across every report so its
/// entry updates in place.
///
/// While the reader is behind, a queued snapshot is replaced by a newer one
/// and queued deltas for one block are joined; nothing moves past a
/// question or a boundary, and neither is ever merged or dropped.
#[derive(Debug)]
pub enum HarnessEvent {
    /// Text appended to block `entry`.
    Delta {
        /// Block being extended.
        entry: EntryId,
        /// Prose or reasoning; never [`DeltaKind::ToolOutput`].
        kind: DeltaKind,
        /// Appended text.
        chunk: String,
    },
    /// A tool call's full current state. It is finished once its status is
    /// no longer [`Running`](ToolStatus::Running).
    Tool {
        /// The tool's entry.
        entry: EntryId,
        /// Current state.
        call: viz_protocol::ToolCall,
    },
    /// The harness is blocked until the question is answered.
    Question(PendingQuestion),
    /// The harness withdrew the question with this id, or the turn asking it
    /// was cancelled; it no longer takes an answer.
    Withdrawn(RequestId),
    /// Context and cost metrics changed.
    Usage(Usage),
    /// The session's configurable options.
    Options(Vec<HarnessOption>),
    /// The session's slash commands.
    Commands(Vec<SlashCommand>),
    /// The harness titled the session.
    Title(String),
    /// The harness compacted its context.
    Compaction {
        /// The compaction's entry.
        entry: EntryId,
        /// What the compacted context was summarized as.
        summary: String,
    },
    /// A non-fatal failure worth keeping in the transcript.
    Error {
        /// The error's entry.
        entry: EntryId,
        /// What went wrong.
        message: String,
    },
    /// A message for the user that does not belong in the transcript.
    Notice {
        /// Severity.
        level: NoticeLevel,
        /// Text.
        message: String,
    },
    /// The running turn ended. Every accepted prompt ends with exactly one,
    /// after all of its turn's other events.
    TurnDone {
        /// How it ended.
        end: TurnEnd,
        /// Metrics at the end of the turn.
        usage: Usage,
    },
    /// The harness process is gone and the session must be reopened. A turn
    /// it interrupted has already ended as failed. Nothing follows.
    Exited {
        /// How it ended, with the tail of its stderr.
        message: String,
    },
}

impl HarnessEvent {
    /// Whether nothing queued after this event may move before it.
    const fn is_boundary(event: &Self) -> bool {
        matches!(
            event,
            Self::Question(_) | Self::Withdrawn(_) | Self::TurnDone { .. } | Self::Exited { .. }
        )
    }
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    /// The model finished its answer.
    Completed,
    /// The turn was cancelled.
    Cancelled,
    /// The turn ended in an error.
    Failed {
        /// What went wrong.
        message: String,
    },
}

impl TurnEnd {
    /// The terminal status to record for the turn.
    #[must_use]
    pub const fn outcome(&self) -> TurnOutcome {
        match self {
            Self::Completed => TurnOutcome::Completed,
            Self::Cancelled => TurnOutcome::Cancelled,
            Self::Failed { .. } => TurnOutcome::Failed,
        }
    }

    /// The error to record for the turn, if it failed.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { message } => Some(message),
            Self::Completed | Self::Cancelled => None,
        }
    }

    fn from_response(result: Result<PromptResponse, agent_client_protocol::Error>) -> Self {
        let stop = match result {
            Ok(response) => response.stop_reason,
            Err(error) => {
                return Self::Failed {
                    message: error.to_string(),
                };
            }
        };
        let message = match stop {
            StopReason::Cancelled => return Self::Cancelled,
            StopReason::MaxTokens => "the model reached its output token limit",
            StopReason::MaxTurnRequests => "the harness reached its request limit for one turn",
            StopReason::Refusal => "the model refused to continue",
            StopReason::EndTurn | _ => return Self::Completed,
        };
        Self::Failed {
            message: message.to_owned(),
        }
    }
}

/// Whether a session takes a prompt. The session starts turns and the
/// adapter ends them, each with one atomic transition, so a prompt is either
/// refused or ends with exactly one [`HarnessEvent::TurnDone`].
#[derive(Debug, Clone)]
pub struct Gate(Arc<AtomicU8>);

impl Gate {
    const EXITED: u8 = 2;
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;

    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(Self::IDLE)))
    }

    /// Starts a turn.
    pub fn start(&self) -> Result<(), Error> {
        let started = (self.0).compare_exchange(
            Self::IDLE,
            Self::RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        match started {
            Ok(_) => Ok(()),
            Err(Self::RUNNING) => Err(Error::Busy),
            Err(_) => Err(Error::Exited),
        }
    }

    /// Ends the running turn, unless the gate has closed.
    fn finish(&self) {
        // Failing means the gate closed, which outlasts the turn.
        let _closed = (self.0).compare_exchange(
            Self::RUNNING,
            Self::IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Refuses all further prompts, returning whether a turn was running.
    fn close(&self) -> bool {
        self.0.swap(Self::EXITED, Ordering::AcqRel) == Self::RUNNING
    }
}

/// How the session came to be, which decides what its token counters mean.
#[derive(Debug, Clone, Copy)]
pub enum Origin {
    /// A new session: its counters start at zero.
    Created,
    /// A restored session: its counters include turns viz did not see.
    Restored,
}

/// How far the session has opened.
#[derive(Debug, Clone, Copy)]
pub enum Stage {
    /// Setting up. Nobody can answer a question yet, so questions are
    /// cancelled.
    Opening,
    /// `session/load` is replaying history viz already has, so transcript
    /// updates are dropped too.
    Replaying,
    /// Open.
    Ready(Origin),
}

/// What the connection and session hand the adapter, in arrival order.
#[derive(Debug)]
pub enum Inbound {
    /// A `session/update` notification.
    Update(SessionUpdate),
    /// The session reached a new stage of opening.
    Stage(Stage),
    /// Options from a setup or `set_config_option` response.
    Options(Vec<SessionConfigOption>),
    /// A `session/request_permission` request.
    Permission(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    ),
    /// An `elicitation/create` request.
    Elicitation(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    ),
    /// The session cancelled the running turn.
    Cancel,
    /// A question no longer takes an answer.
    Withdrawn(RequestId),
    /// The running prompt's response.
    TurnDone(Result<PromptResponse, agent_client_protocol::Error>),
    /// Something to tell the user.
    Notice(NoticeLevel, String),
    /// The harness process ended.
    Exited(String),
}

/// The adapter's inbox. Sending after the adapter stopped is a no-op: by then
/// nobody reads the session's events.
///
/// Unbounded so the ACP dispatch loop never waits on a slow reader; the
/// adapter drains it without blocking and coalesces replaceable snapshots
/// before handing events to the bounded stream.
#[derive(Debug, Clone)]
pub struct Inbox(mpsc::UnboundedSender<Inbound>);

impl Inbox {
    pub fn send(&self, message: Inbound) {
        if self.0.send(message).is_err() {
            tracing::trace!("harness message dropped: the session's adapter has stopped");
        }
    }
}

/// Events the reader has not taken yet.
#[derive(Debug, Default)]
struct Outbox(VecDeque<HarnessEvent>);

impl Outbox {
    /// Queues `event`, folding it into the queued event it extends or
    /// replaces without crossing a question or a boundary.
    fn push(&mut self, event: HarnessEvent) {
        let Some(index) = self.fold_into(&event) else {
            self.0.push_back(event);
            return;
        };
        match (&mut self.0[index], event) {
            (HarnessEvent::Delta { chunk, .. }, HarnessEvent::Delta { chunk: more, .. }) => {
                chunk.push_str(&more);
            }
            (queued, event) => *queued = event,
        }
    }

    /// The queued event `event` extends or replaces, if one is reachable.
    fn fold_into(&self, event: &HarnessEvent) -> Option<usize> {
        if HarnessEvent::is_boundary(event) {
            return None;
        }
        for (index, queued) in self.0.iter().enumerate().rev() {
            if HarnessEvent::is_boundary(queued) {
                break;
            }
            let replaces = match (queued, event) {
                (
                    HarnessEvent::Delta { entry: left, .. },
                    HarnessEvent::Delta { entry: right, .. },
                )
                | (
                    HarnessEvent::Tool { entry: left, .. },
                    HarnessEvent::Tool { entry: right, .. },
                ) => left == right,
                (HarnessEvent::Usage(_), HarnessEvent::Usage(_))
                | (HarnessEvent::Options(_), HarnessEvent::Options(_))
                | (HarnessEvent::Commands(_), HarnessEvent::Commands(_))
                | (HarnessEvent::Title(_), HarnessEvent::Title(_)) => true,
                _ => false,
            };
            if replaces {
                return Some(index);
            }
        }
        None
    }
}

/// The text or thought block deltas currently extend.
#[derive(Debug)]
struct Block {
    kind: DeltaKind,
    entry: EntryId,
    message: Option<MessageId>,
}

#[derive(Debug)]
struct Tracked {
    entry: EntryId,
    tool: CappedTool,
}

/// The turn's plan, as last reported.
#[derive(Debug)]
struct Planned {
    entry: EntryId,
    call: viz_protocol::ToolCall,
}

#[derive(Debug)]
struct Compacting {
    entry: EntryId,
    summary: String,
}

/// A session's cumulative token counters, as ACP reports them.
#[derive(Debug, Clone, Copy, Default)]
struct Tokens {
    input: u64,
    output: u64,
    cached_read: Option<u64>,
}

impl Tokens {
    /// The tokens spent since `before`.
    fn since(self, before: Self) -> Self {
        Self {
            input: self.input.saturating_sub(before.input),
            output: self.output.saturating_sub(before.output),
            cached_read: (self.cached_read.zip(before.cached_read))
                .map(|(now, before)| now.saturating_sub(before)),
        }
    }
}

/// Normalization state for one session.
#[derive(Debug)]
pub struct Adapter {
    events: mpsc::Sender<HarnessEvent>,
    outbox: Outbox,
    /// Where question tasks report withdrawals, without keeping it open.
    inbox: mpsc::WeakUnboundedSender<Inbound>,
    gate: Gate,
    stage: Stage,
    block: Option<Block>,
    tools: HashMap<ToolCallId, Tracked>,
    plan: Option<Planned>,
    compactions: HashMap<CompactionId, Compacting>,
    /// Context and cost; token counts are per turn, so only in `TurnDone`.
    usage: Usage,
    /// Token counters at the end of the last turn, when known.
    baseline: Option<Tokens>,
    /// Cancelled with the running turn, which cancels its questions.
    questions: CancellationToken,
}

impl Adapter {
    /// Starts the adapter task, returning its inbox and the event stream.
    pub fn spawn(gate: Gate) -> (Inbox, Events) {
        let (inbound, inbox) = mpsc::unbounded_channel();
        let (events, stream) = mpsc::channel(EVENT_QUEUE);
        let adapter = Self {
            events,
            outbox: Outbox::default(),
            inbox: inbound.downgrade(),
            gate,
            stage: Stage::Opening,
            block: None,
            tools: HashMap::new(),
            plan: None,
            compactions: HashMap::new(),
            usage: Usage::default(),
            baseline: None,
            questions: CancellationToken::new(),
        };
        tokio::spawn(adapter.run(inbox));
        (Inbox(inbound), stream)
    }

    /// Takes in harness traffic as it arrives, never waiting on the reader,
    /// and hands queued events over as the reader has room.
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Inbound>) {
        loop {
            let message = tokio::select! {
                permit = self.events.reserve(), if !self.outbox.0.is_empty() => {
                    match permit {
                        Ok(permit) => {
                            if let Some(event) = self.outbox.0.pop_front() {
                                permit.send(event);
                            }
                        }
                        Err(_closed) => self.outbox.0.clear(),
                    }
                    continue;
                }
                message = inbox.recv() => message,
            };
            let Some(message) = message else { break };
            if self.handle(message).is_break() {
                break;
            }
        }
        while let Some(event) = self.outbox.0.pop_front() {
            if self.events.send(event).await.is_err() {
                break;
            }
        }
    }

    /// Queues `event` for the reader, unless it stopped reading.
    fn emit(&mut self, event: HarnessEvent) {
        if !self.events.is_closed() {
            self.outbox.push(event);
        }
    }

    fn handle(&mut self, message: Inbound) -> ControlFlow<()> {
        match message {
            Inbound::Update(update) => self.update(update),
            Inbound::Stage(stage) => {
                if let Stage::Ready(origin) = stage {
                    self.baseline = match origin {
                        Origin::Created => Some(Tokens::default()),
                        Origin::Restored => None,
                    };
                }
                self.stage = stage;
            }
            Inbound::Options(options) => self.options(&options),
            Inbound::Permission(request, responder) => self.permission(request, responder),
            Inbound::Elicitation(request, responder) => self.elicitation(request, responder),
            Inbound::Cancel => self.cancel_questions(),
            Inbound::Withdrawn(id) => self.emit(HarnessEvent::Withdrawn(id)),
            Inbound::TurnDone(result) => self.turn_done(result),
            Inbound::Notice(level, message) => self.emit(HarnessEvent::Notice { level, message }),
            Inbound::Exited(message) => {
                self.cancel_questions();
                if self.gate.close() {
                    let failed = TurnEnd::Failed {
                        message: message.clone(),
                    };
                    self.end_turn(failed, None);
                }
                self.emit(HarnessEvent::Exited { message });
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    /// Cancels every open question, so its waiting task can wind down.
    fn cancel_questions(&mut self) {
        self.questions.cancel();
        self.questions = CancellationToken::new();
    }

    fn update(&mut self, update: SessionUpdate) {
        let live = matches!(
            update,
            SessionUpdate::ConfigOptionUpdate(_) | SessionUpdate::AvailableCommandsUpdate(_)
        );
        if matches!(self.stage, Stage::Replaying) && !live {
            return;
        }
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => self.chunk(DeltaKind::Text, &chunk),
            SessionUpdate::AgentThoughtChunk(chunk) => self.chunk(DeltaKind::Thought, &chunk),
            SessionUpdate::ToolCall(call) => {
                let entry = (self.tools.remove(&call.tool_call_id))
                    .map_or_else(EntryId::new, |tracked| tracked.entry);
                self.track(entry, call);
            }
            SessionUpdate::ToolCallUpdate(update) => self.tool_update(update),
            SessionUpdate::Plan(plan) => {
                self.block = None;
                let entry = (self.plan.take()).map_or_else(EntryId::new, |plan| plan.entry);
                let call = plan.to_viz();
                self.emit(HarnessEvent::Tool {
                    entry: entry.clone(),
                    call: call.clone(),
                });
                self.plan = Some(Planned { entry, call });
            }
            SessionUpdate::AvailableCommandsUpdate(update) => {
                let commands = update.available_commands.iter().map(ToViz::to_viz);
                self.emit(HarnessEvent::Commands(commands.collect()));
            }
            SessionUpdate::ConfigOptionUpdate(update) => self.options(&update.config_options),
            SessionUpdate::SessionInfoUpdate(info) => {
                if let MaybeUndefined::Value(title) = info.title {
                    self.emit(HarnessEvent::Title(title));
                }
            }
            SessionUpdate::UsageUpdate(update) => self.usage_update(update),
            SessionUpdate::Notice(notice) => self.notice(notice),
            SessionUpdate::CompactionUpdate(update) => self.compaction(update),
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                if let Some(text) = chunk.content.text() {
                    self.compacting(chunk.compaction_id).summary.push_str(text);
                }
            }
            // The user's own prompt, legacy modes, and subagents are not
            // reported; viz records prompts itself.
            SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::PlanUpdate(_)
            | SessionUpdate::PlanRemoved(_)
            | SessionUpdate::CurrentModeUpdate(_)
            | SessionUpdate::SubagentUpdate(_)
            | SessionUpdate::SessionMessage(_)
            | SessionUpdate::SessionMessageChunk(_)
            | _ => {}
        }
    }

    fn usage_update(&mut self, update: UsageUpdate) {
        self.usage.context_used = Some(update.used);
        self.usage.context_size = Some(update.size);
        if let Some(cost) = update.cost.filter(|cost| cost.currency == "USD") {
            self.usage.cost_usd = Some(cost.amount);
        }
        self.emit(HarnessEvent::Usage(self.usage.clone()));
    }

    fn notice(&mut self, notice: Notice) {
        let message = match notice.description {
            Some(description) => format!("{}: {description}", notice.title),
            None => notice.title,
        };
        self.emit(HarnessEvent::Notice {
            level: notice.severity.to_viz(),
            message,
        });
    }

    /// Extends the current block, or starts one when the kind or message
    /// changes.
    fn chunk(&mut self, kind: DeltaKind, chunk: &ContentChunk) {
        let Some(text) = chunk.content.text() else {
            return;
        };
        let entry = match &self.block {
            Some(block)
                if block.kind == kind
                    && (block.message.is_none()
                        || chunk.message_id.is_none()
                        || block.message == chunk.message_id) =>
            {
                block.entry.clone()
            }
            Some(_) | None => {
                let entry = EntryId::new();
                self.block = Some(Block {
                    kind,
                    entry: entry.clone(),
                    message: chunk.message_id.clone(),
                });
                entry
            }
        };
        self.emit(HarnessEvent::Delta {
            entry,
            kind,
            chunk: text.to_owned(),
        });
    }

    fn track(&mut self, entry: EntryId, call: ToolCall) {
        let id = call.tool_call_id.clone();
        let tool = CappedTool::new(call);
        self.report(id, Tracked { entry, tool });
    }

    fn tool_update(&mut self, update: ToolCallUpdate) {
        let Some(mut tracked) = self.tools.remove(&update.tool_call_id) else {
            // Some harnesses report a call first through an update.
            match ToolCall::try_from(update) {
                Ok(call) => self.track(EntryId::new(), call),
                Err(error) => tracing::debug!(%error, "ignored update for an unknown tool call"),
            }
            return;
        };
        tracked.tool.update(update.fields);
        self.report(update.tool_call_id, tracked);
    }

    /// Emits a tool's current state and keeps it for the next report.
    fn report(&mut self, id: ToolCallId, tracked: Tracked) {
        self.block = None;
        self.emit(HarnessEvent::Tool {
            entry: tracked.entry.clone(),
            call: tracked.tool.to_viz(),
        });
        self.tools.insert(id, tracked);
    }

    fn compacting(&mut self, id: CompactionId) -> &mut Compacting {
        self.compactions.entry(id).or_insert_with(|| Compacting {
            entry: EntryId::new(),
            summary: String::new(),
        })
    }

    fn compaction(&mut self, update: CompactionUpdate) {
        let compacting = self.compacting(update.compaction_id.clone());
        if let MaybeUndefined::Value(summary) = &update.summary {
            compacting.summary = summary.iter().filter_map(|block| block.text()).collect();
        }
        let event = match update.status {
            CompactionStatus::Completed => HarnessEvent::Compaction {
                entry: compacting.entry.clone(),
                summary: compacting.summary.clone(),
            },
            CompactionStatus::Failed => HarnessEvent::Error {
                entry: compacting.entry.clone(),
                message: match update.error {
                    MaybeUndefined::Value(error) => format!("compaction failed: {error}"),
                    MaybeUndefined::Undefined | MaybeUndefined::Null => {
                        "compaction failed".to_owned()
                    }
                },
            },
            CompactionStatus::InProgress
            | CompactionStatus::Cancelled
            | CompactionStatus::Other(_)
            | _ => return,
        };
        self.block = None;
        self.compactions.remove(&update.compaction_id);
        self.emit(event);
    }

    fn options(&mut self, options: &[SessionConfigOption]) {
        let options = options.iter().map(ToViz::to_viz).collect();
        self.emit(HarnessEvent::Options(options));
    }

    fn permission(
        &mut self,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) {
        let title = (request.tool_call.fields.title.clone())
            .or_else(|| {
                let tracked = self.tools.get(&request.tool_call.tool_call_id)?;
                Some(tracked.tool.title().to_owned())
            })
            .unwrap_or_else(|| "this action".to_owned());
        let permission = Permission::new(request.options);
        let (pending, answer) = PendingQuestion::permission(permission, &title);
        self.ask(pending, answer, responder, Permission::cancelled);
    }

    fn elicitation(
        &mut self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) {
        let ElicitationMode::Form(form) = request.mode else {
            // viz advertises only form elicitation.
            let declined = CreateElicitationResponse::new(ElicitationAction::Decline);
            Self::respond(responder, declined);
            return;
        };
        let form = Form::new(form.requested_schema);
        let (pending, answer) = PendingQuestion::form(form, request.message);
        self.ask(pending, answer, responder, Form::cancelled);
    }

    /// Emits `pending` and answers the harness once it is answered, dropped,
    /// withdrawn by the harness, or cancelled with its turn, without holding
    /// up later events. Before the session is open nobody can answer, so the
    /// question is cancelled at once.
    fn ask<T: JsonRpcResponse + Send + 'static>(
        &mut self,
        pending: PendingQuestion,
        answer: oneshot::Receiver<T>,
        responder: Responder<T>,
        cancelled: fn() -> T,
    ) {
        if !matches!(self.stage, Stage::Ready(_)) {
            let message = format!(
                "the harness asked \"{}\" before the session was open; the question was cancelled",
                pending.question().message
            );
            self.emit(HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                message,
            });
            Self::respond(responder, cancelled());
            return;
        }
        let id = pending.question().id.clone();
        let turn = self.questions.clone();
        let inbox = self.inbox.clone();
        let harness = responder.cancellation();
        self.emit(HarnessEvent::Question(pending));
        tokio::spawn(async move {
            let withdraw = || {
                if let Some(inbox) = inbox.upgrade() {
                    Inbox(inbox).send(Inbound::Withdrawn(id));
                }
                cancelled()
            };
            let response = tokio::select! {
                answer = answer => answer.unwrap_or_else(|_dropped| cancelled()),
                () = turn.cancelled() => withdraw(),
                () = harness.cancelled() => withdraw(),
            };
            Self::respond(responder, response);
        });
    }

    fn respond<T: JsonRpcResponse>(responder: Responder<T>, response: T) {
        if let Err(error) = responder.respond(response) {
            tracing::debug!(%error, "could not answer the harness");
        }
    }

    fn turn_done(&mut self, result: Result<PromptResponse, agent_client_protocol::Error>) {
        if let Err(error) = &result
            && agent_client_protocol::is_incoming_transport_closed(error)
        {
            // The harness is gone: `Exited` ends the turn with its report.
            return;
        }
        let tokens = result.as_ref().ok().and_then(|response| {
            let usage = response.usage.as_ref()?;
            Some(Tokens {
                input: usage.input_tokens,
                output: usage.output_tokens,
                cached_read: usage.cached_read_tokens,
            })
        });
        self.end_turn(TurnEnd::from_response(result), tokens);
    }

    /// Settles what the turn left running, then reports its end with the
    /// tokens it spent, when they are known.
    fn end_turn(&mut self, end: TurnEnd, tokens: Option<Tokens>) {
        for Tracked { entry, tool } in std::mem::take(&mut self.tools).into_values() {
            if tool.running() {
                let mut call = tool.to_viz();
                Self::settle(&mut call);
                self.emit(HarnessEvent::Tool { entry, call });
            }
        }
        if let Some(Planned { entry, mut call }) = self.plan.take()
            && call.status == ToolStatus::Running
        {
            Self::settle(&mut call);
            self.emit(HarnessEvent::Tool { entry, call });
        }
        self.block = None;
        self.compactions.clear();
        let spent = (tokens.zip(self.baseline)).map(|(now, before)| now.since(before));
        self.baseline = tokens;
        let usage = Usage {
            input_tokens: spent.map(|spent| spent.input),
            output_tokens: spent.map(|spent| spent.output),
            cached_read_tokens: spent.and_then(|spent| spent.cached_read),
            ..self.usage.clone()
        };
        self.gate.finish();
        self.emit(HarnessEvent::TurnDone { end, usage });
    }

    /// Marks a tool or plan its turn left running as failed, saying why.
    fn settle(call: &mut viz_protocol::ToolCall) {
        call.status = ToolStatus::Failed;
        call.output = Some(match call.output.take() {
            Some(output) if !output.is_empty() => format!("{output}\n\n{UNFINISHED}"),
            Some(_) | None => UNFINISHED.to_owned(),
        });
    }
}
