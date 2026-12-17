//! Turns ACP traffic into [`HarnessEvent`]s in the order the harness sent it.
use std::{
    collections::HashMap,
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
            ElicitationMode, MessageId, Notice, Plan, PromptResponse, RequestPermissionRequest,
            RequestPermissionResponse, SessionConfigOption, SessionUpdate, StopReason, ToolCall,
            ToolCallId, ToolCallUpdate, UsageUpdate,
        },
    },
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AccessMode, DeltaKind, EntryId, HarnessOption, NoticeLevel, RequestId, SlashCommand,
    ToolStatus, TurnOutcome, Usage,
};

use crate::{
    Error, PendingQuestion,
    convert::{Text as _, ToViz, ToolProjection},
    question::{Form, Permission},
};
/// The stream of everything a session reports; bounded and FIFO.
pub type Events = mpsc::Receiver<HarnessEvent>;
const EVENT_BUDGET: usize = 64;
const TERMINAL_EVENTS: usize = 2;
const INBOX_BUDGET: usize = 128;
const UNFINISHED: &str = "The turn ended before this finished.";
const OVERLOAD: &str =
    "the session stopped because its event reader fell behind; reopen the session and retry";
/// Something a harness session reported, as `viz-protocol` data.
#[derive(Debug)]
pub enum HarnessEvent {
    /// Text appended to block `entry`.
    Delta {
        entry: EntryId,
        kind: DeltaKind,
        chunk: String,
    },
    /// A tool call's full current state.
    Tool {
        entry: EntryId,
        call: viz_protocol::ToolCall,
    },
    /// The harness is blocked until the question is answered.
    Question(PendingQuestion),
    /// The question with this id no longer takes an answer.
    Withdrawn(RequestId),
    Usage(Usage),
    Options(Vec<HarnessOption>),
    Commands(Vec<SlashCommand>),
    Title(String),
    Compaction {
        entry: EntryId,
        summary: String,
    },
    Error {
        entry: EntryId,
        message: String,
    },
    Notice {
        level: NoticeLevel,
        message: String,
    },
    /// The running turn ended; an accepted prompt ends with exactly one.
    TurnDone {
        end: TurnEnd,
        usage: Usage,
    },
    /// The harness is gone; an interrupted turn already ended as failed.
    Exited {
        message: String,
    },
}
/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Cancelled,
    Failed { message: String },
}
impl TurnEnd {
    #[must_use]
    pub const fn outcome(&self) -> TurnOutcome {
        match self {
            Self::Completed => TurnOutcome::Completed,
            Self::Cancelled => TurnOutcome::Cancelled,
            Self::Failed { .. } => TurnOutcome::Failed,
        }
    }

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
#[derive(Debug, Clone)]
pub struct Gate(Arc<AtomicU8>);
impl Gate {
    const EXITED: u8 = 2;
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;

    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(Self::IDLE)))
    }

    pub fn start(&self) -> Result<(), Error> {
        match (self.0).compare_exchange(
            Self::IDLE,
            Self::RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(Self::RUNNING) => Err(Error::Busy),
            Err(_) => Err(Error::Exited),
        }
    }

    fn finish(&self) {
        self.0.store(Self::IDLE, Ordering::Release);
    }

    fn close(&self) -> bool {
        self.0.swap(Self::EXITED, Ordering::AcqRel) == Self::RUNNING
    }
}
#[derive(Debug, Clone, Copy)]
pub enum Origin {
    Created,
    Restored,
}
#[derive(Debug, Clone, Copy)]
pub enum Stage {
    Opening,
    Replaying,
    Ready(Origin),
}
#[derive(Debug)]
pub enum Inbound {
    Update(SessionUpdate),
    Stage(Stage),
    Options(Vec<SessionConfigOption>),
    Permission(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    ),
    Elicitation(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    ),
    /// A turn started under this access mode.
    TurnStarted(AccessMode),
    Cancel,
    Withdrawn(RequestId),
    Resolved(RequestId),
    TurnDone(Result<PromptResponse, agent_client_protocol::Error>),
    Notice(NoticeLevel, String),
    Exited(String),
}
#[derive(Debug, Clone)]
pub struct Inbox {
    tx: mpsc::Sender<Inbound>,
    overload: CancellationToken,
}
impl Inbox {
    pub fn send(&self, message: Inbound) {
        Self::deliver(&self.tx, &self.overload, message);
    }

    fn deliver(tx: &mpsc::Sender<Inbound>, overload: &CancellationToken, message: Inbound) {
        if overload.is_cancelled() {
            return;
        }
        match tx.try_send(message) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => overload.cancel(),
        }
    }
}
#[derive(Debug, Clone)]
struct WeakInbox {
    tx: mpsc::WeakSender<Inbound>,
    overload: CancellationToken,
}
impl WeakInbox {
    fn send(&self, message: Inbound) {
        if let Some(tx) = self.tx.upgrade() {
            Inbox::deliver(&tx, &self.overload, message);
        }
    }
}
#[derive(Debug)]
struct Block {
    kind: DeltaKind,
    entry: EntryId,
    message: Option<MessageId>,
}
#[derive(Debug)]
struct Tracked {
    entry: EntryId,
    tool: ToolProjection,
}
/// A tool report: a full `tool_call` snapshot or a `tool_call_update`.
#[derive(Debug)]
enum ToolReport {
    Snapshot(ToolCall),
    Update(ToolCallUpdate),
}
impl ToolReport {
    fn id(&self) -> ToolCallId {
        match self {
            Self::Snapshot(call) => call.tool_call_id.clone(),
            Self::Update(update) => update.tool_call_id.clone(),
        }
    }
}
#[derive(Debug)]
struct Compacting {
    entry: EntryId,
    summary: String,
}
#[derive(Debug, Clone, Copy)]
struct Tokens {
    input: u64,
    output: u64,
    cached_read: Option<u64>,
}
impl Tokens {
    const ZERO: Self = Self {
        input: 0,
        output: 0,
        cached_read: Some(0),
    };

    fn since(self, before: Self) -> Option<Self> {
        let cached_read = match (self.cached_read, before.cached_read) {
            (Some(now), Some(before)) => Some(now.checked_sub(before)?),
            _ => None,
        };
        Some(Self {
            input: self.input.checked_sub(before.input)?,
            output: self.output.checked_sub(before.output)?,
            cached_read,
        })
    }
}
#[derive(Debug)]
pub struct Adapter {
    events: mpsc::Sender<HarnessEvent>,
    inbox: mpsc::WeakSender<Inbound>,
    overload: CancellationToken,
    stop: CancellationToken,
    gate: Gate,
    stage: Stage,
    block: Option<Block>,
    tools: HashMap<ToolCallId, Tracked>,
    plan: Option<Tracked>,
    compactions: HashMap<CompactionId, Compacting>,
    usage: Usage,
    baseline: Option<Tokens>,
    turn_cancel: Option<CancellationToken>,
    open_questions: Vec<RequestId>,
    /// How permission requests are answered: the latest turn's access, and
    /// read-only before the first turn.
    access: AccessMode,
    done: bool,
}
impl Adapter {
    pub fn spawn(gate: Gate, stop: CancellationToken) -> (Inbox, Events) {
        let (inbound, inbox) = mpsc::channel(INBOX_BUDGET);
        let (events, stream) = mpsc::channel(EVENT_BUDGET + TERMINAL_EVENTS);
        let overload = CancellationToken::new();
        let adapter = Self {
            events,
            inbox: inbound.downgrade(),
            overload: overload.clone(),
            stop,
            gate,
            stage: Stage::Opening,
            block: None,
            tools: HashMap::new(),
            plan: None,
            compactions: HashMap::new(),
            usage: Usage::default(),
            baseline: None,
            turn_cancel: None,
            open_questions: Vec::new(),
            access: AccessMode::ReadOnly,
            done: false,
        };
        tokio::spawn(adapter.run(inbox));
        (
            Inbox {
                tx: inbound,
                overload,
            },
            stream,
        )
    }

    async fn run(mut self, mut inbox: mpsc::Receiver<Inbound>) {
        loop {
            let message = tokio::select! {
                biased;
                () = self.overload.cancelled() => {
                    self.fail(OVERLOAD.to_owned());
                    break;
                }
                message = inbox.recv() => message,
            };
            let Some(message) = message else { break };
            if self.handle(message).is_break() || self.done {
                break;
            }
        }
    }

    fn emit(&mut self, event: HarnessEvent) {
        if self.done {
            return;
        }
        if self.events.is_closed()
            || self.events.capacity() <= TERMINAL_EVENTS
            || self.events.try_send(event).is_err()
        {
            self.fail(OVERLOAD.to_owned());
        }
    }

    fn force_send(&self, event: HarnessEvent) {
        if self.events.try_send(event).is_err() {
            tracing::trace!("terminal event dropped: the reader is gone");
        }
    }

    fn terminate(&mut self, message: String, interrupted: bool) {
        self.done = true;
        if interrupted {
            self.force_send(HarnessEvent::TurnDone {
                end: TurnEnd::Failed {
                    message: message.clone(),
                },
                usage: self.usage_now(None),
            });
        }
        self.force_send(HarnessEvent::Exited { message });
    }

    fn fail(&mut self, message: String) {
        if self.done {
            return;
        }
        self.stop.cancel();
        if let Some(turn) = self.turn_cancel.take() {
            turn.cancel();
        }
        self.open_questions.clear();
        let interrupted = self.gate.close();
        self.terminate(message, interrupted);
    }

    fn handle(&mut self, message: Inbound) -> ControlFlow<()> {
        match message {
            Inbound::Update(update) => self.update(update),
            Inbound::Stage(stage) => {
                if let Stage::Ready(origin) = stage {
                    self.baseline = match origin {
                        Origin::Created => Some(Tokens::ZERO),
                        Origin::Restored => None,
                    };
                }
                self.stage = stage;
            }
            Inbound::Options(options) => self.options(&options),
            Inbound::Permission(request, responder) => self.permission(request, responder),
            Inbound::Elicitation(request, responder) => self.elicitation(request, responder),
            Inbound::TurnStarted(access) => {
                self.access = access;
                self.turn_cancel = Some(CancellationToken::new());
            }
            Inbound::Cancel => {
                if self.turn_cancel.is_some() {
                    self.withdraw_questions();
                }
            }
            Inbound::Withdrawn(id) => self.withdrawn(id),
            Inbound::Resolved(id) => self.open_questions.retain(|open| open != &id),
            Inbound::TurnDone(result) => self.turn_done(result),
            Inbound::Notice(level, message) => self.emit(HarnessEvent::Notice { level, message }),
            Inbound::Exited(message) => {
                self.exited(message);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    fn withdrawn(&mut self, id: RequestId) {
        let Some(index) = self.open_questions.iter().position(|open| open == &id) else {
            return;
        };
        self.open_questions.remove(index);
        self.emit(HarnessEvent::Withdrawn(id));
    }

    fn withdraw_questions(&mut self) {
        if let Some(turn) = &self.turn_cancel {
            turn.cancel();
        }
        for id in std::mem::take(&mut self.open_questions) {
            self.emit(HarnessEvent::Withdrawn(id));
            if self.done {
                break;
            }
        }
    }

    fn settle_unfinished(&mut self) {
        for Tracked { entry, tool } in std::mem::take(&mut self.tools).into_values() {
            if tool.running() {
                let mut call = tool.snapshot();
                Self::settle(&mut call);
                self.emit(HarnessEvent::Tool { entry, call });
                if self.done {
                    return;
                }
            }
        }
        if let Some(Tracked { entry, tool }) = self.plan.take()
            && tool.running()
        {
            let mut call = tool.snapshot();
            Self::settle(&mut call);
            self.emit(HarnessEvent::Tool { entry, call });
        }
        self.block = None;
        self.compactions.clear();
    }

    fn exited(&mut self, message: String) {
        self.withdraw_questions();
        if self.done {
            return;
        }
        self.settle_unfinished();
        if self.done {
            return;
        }
        let interrupted = self.gate.close();
        self.terminate(message, interrupted);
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
                let _entry = self.ingest_tool(ToolReport::Snapshot(call), None);
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let _entry = self.ingest_tool(ToolReport::Update(update), None);
            }
            SessionUpdate::Plan(plan) => self.plan_update(&plan),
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

    fn plan_update(&mut self, plan: &Plan) {
        self.block = None;
        let entry = self
            .plan
            .take()
            .map_or_else(EntryId::new, |tracked| tracked.entry);
        let tracked = Tracked {
            entry,
            tool: ToolProjection::plan(plan),
        };
        let call = tracked.tool.snapshot();
        self.emit(HarnessEvent::Tool {
            entry: tracked.entry.clone(),
            call,
        });
        self.plan = Some(tracked);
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

    /// Applies a tool report at its id, creating the entry on first sight and
    /// emitting the updated snapshot. Returns the entry id, or `None` for an
    /// update of an unknown call whose title is still missing.
    fn ingest_tool(&mut self, report: ToolReport, fallback_title: Option<&str>) -> Option<EntryId> {
        let id = report.id();
        let tracked = match (self.tools.remove(&id), report) {
            (Some(mut tracked), ToolReport::Update(update)) => {
                tracked.tool.update(update.fields);
                tracked
            }
            (Some(tracked), ToolReport::Snapshot(call)) => Tracked {
                entry: tracked.entry,
                tool: ToolProjection::new(call),
            },
            (None, ToolReport::Snapshot(call)) => Tracked {
                entry: EntryId::new(),
                tool: ToolProjection::new(call),
            },
            (None, ToolReport::Update(mut update)) => {
                if update.fields.title.is_none() {
                    update.fields.title = fallback_title.map(str::to_owned);
                }
                let call = match ToolCall::try_from(update) {
                    Ok(call) => call,
                    Err(error) => {
                        tracing::debug!(%error, "ignored update for an unknown tool call");
                        return None;
                    }
                };
                Tracked {
                    entry: EntryId::new(),
                    tool: ToolProjection::new(call),
                }
            }
        };
        let entry = tracked.entry.clone();
        let call = tracked.tool.snapshot();
        self.block = None;
        self.emit(HarnessEvent::Tool {
            entry: entry.clone(),
            call,
        });
        self.tools.insert(id, tracked);
        Some(entry)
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

    /// Answers a permission request from the thread's access mode, noting
    /// each rejection so the transcript shows why the harness was refused.
    fn permission(
        &mut self,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) {
        let tool_call = request.tool_call;
        let tracked = self.tools.get(&tool_call.tool_call_id);
        let title = tool_call
            .fields
            .title
            .clone()
            .or_else(|| tracked.map(|tracked| tracked.tool.title().to_owned()))
            .unwrap_or_else(|| "this action".to_owned());
        let kind = tool_call
            .fields
            .kind
            .or_else(|| tracked.and_then(|tracked| tracked.tool.acp_kind()));
        let permission = Permission::new(request.options, kind);
        if self.active_turn().is_some() {
            let _entry = self.ingest_tool(ToolReport::Update(tool_call), Some(&title));
        }
        if !permission.allowed(self.access) {
            self.emit(HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                message: format!("rejected {title}: this thread is read-only"),
            });
        }
        Self::respond(responder, permission.response(self.access));
    }

    fn elicitation(
        &mut self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) {
        let ElicitationMode::Form(form) = request.mode else {
            let declined = CreateElicitationResponse::new(ElicitationAction::Decline);
            Self::respond(responder, declined);
            return;
        };
        let form = Form::new(form.requested_schema);
        let (pending, answer) = PendingQuestion::form(form, request.message);
        self.ask(pending, answer, responder, Form::cancelled);
    }

    /// A cancellation token for the running, uncancelled turn, if any.
    fn active_turn(&self) -> Option<CancellationToken> {
        self.turn_cancel
            .as_ref()
            .filter(|token| !token.is_cancelled())
            .cloned()
    }

    fn ask<T: JsonRpcResponse + Send + 'static>(
        &mut self,
        pending: PendingQuestion,
        answer: oneshot::Receiver<T>,
        responder: Responder<T>,
        cancelled: fn() -> T,
    ) {
        let Some(turn) = self.active_turn() else {
            let reason = if !matches!(self.stage, Stage::Ready(_)) {
                "before the session was open"
            } else if self
                .turn_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                "after the turn was cancelled"
            } else {
                "outside a running turn"
            };
            let message = format!(
                "the harness asked \"{}\" {reason}; the question was cancelled",
                pending.question().message()
            );
            self.emit(HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                message,
            });
            Self::respond(responder, cancelled());
            return;
        };
        let id = pending.question().id().clone();
        self.emit(HarnessEvent::Question(pending));
        if self.done {
            Self::respond(responder, cancelled());
            return;
        }
        self.open_questions.push(id.clone());
        let inbox = WeakInbox {
            tx: self.inbox.clone(),
            overload: self.overload.clone(),
        };
        let harness = responder.cancellation();
        tokio::spawn(async move {
            let response = tokio::select! {
                biased;
                () = harness.cancelled() => {
                    inbox.send(Inbound::Withdrawn(id.clone()));
                    cancelled()
                }
                () = turn.cancelled() => cancelled(),
                answer = answer => {
                    inbox.send(Inbound::Resolved(id.clone()));
                    answer.unwrap_or_else(|_dropped| cancelled())
                }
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

    fn usage_now(&self, spent: Option<Tokens>) -> Usage {
        Usage {
            input_tokens: spent.map(|tokens| tokens.input),
            output_tokens: spent.map(|tokens| tokens.output),
            cached_read_tokens: spent.and_then(|tokens| tokens.cached_read),
            ..self.usage.clone()
        }
    }

    fn end_turn(&mut self, end: TurnEnd, tokens: Option<Tokens>) {
        self.withdraw_questions();
        if self.done {
            return;
        }
        self.settle_unfinished();
        if self.done {
            return;
        }
        let spent = tokens
            .zip(self.baseline)
            .and_then(|(now, before)| now.since(before));
        self.baseline = tokens;
        let usage = self.usage_now(spent);
        if self.events.is_closed() || self.events.capacity() <= TERMINAL_EVENTS {
            self.fail(OVERLOAD.to_owned());
            return;
        }
        self.turn_cancel = None;
        self.gate.finish();
        if self
            .events
            .try_send(HarnessEvent::TurnDone { end, usage })
            .is_err()
        {
            self.done = true;
            self.gate.close();
            self.stop.cancel();
        }
    }

    fn settle(call: &mut viz_protocol::ToolCall) {
        call.status = ToolStatus::Failed;
        call.output = Some(match call.output.take() {
            Some(output) if !output.is_empty() => format!("{output}\n\n{UNFINISHED}"),
            Some(_) | None => UNFINISHED.to_owned(),
        });
    }
}
