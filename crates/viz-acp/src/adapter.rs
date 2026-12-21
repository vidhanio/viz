//! Turns ACP traffic into [`HarnessEvent`]s in the order the harness sent it.
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
};

use agent_client_protocol::{
    JsonRpcResponse,
    schema::MaybeUndefined,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, CompactionId, CompactionStatus, CompactionUpdate, ContentChunk,
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
            ElicitationMode, Notice, PromptResponse, RequestPermissionRequest,
            RequestPermissionResponse, SessionConfigOption, SessionId, SessionUpdate, ToolCall,
            ToolCallId, UsageUpdate,
        },
    },
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    DeltaKind, EntryId, HarnessOption, NoticeLevel, RequestId, SlashCommand, ToolStatus, Usage,
};

use crate::{
    PendingQuestion,
    convert::{
        Block, CancelTarget, Compacting, Text as _, ToViz, Tokens, ToolProjection, ToolReport,
        Tracked,
    },
    question::{Form, Permission},
    turn::{CancelMode, Gate, Inbox, TurnEnd, WeakInbox},
};
/// The stream of everything a session reports; bounded and FIFO.
pub type Events = mpsc::Receiver<HarnessEvent>;
const EVENT_BUDGET: usize = 64;
const TERMINAL_EVENTS: usize = 2;
const INBOX_BUDGET: usize = 128;
/// Coalesces immediately consecutive wire tool updates before arming a
/// tool-safe cancel, so `Tool A completed -> Tool B started` stays safe.
const TOOL_IDLE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(25);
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
    /// The agent's current plan entries.
    Plan {
        entries: Vec<viz_protocol::PlanEntry>,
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
        /// Whether the harness session is already closed/gone.
        session_closed: bool,
    },
    /// The harness is gone; an interrupted turn already ended as failed.
    Exited {
        message: String,
    },
    /// Applying the turn's requested settings failed before the prompt was
    /// sent; the turn ends as failed and nothing ran on the wrong settings.
    ReconcileFailed {
        message: String,
    },
    /// The safe `session/cancel` notification was actually sent.
    CancelSent,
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
    AttachCancel {
        session_id: SessionId,
        connection: ConnectionTo<agent_client_protocol::Agent>,
    },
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
    /// A turn started.
    TurnStarted,
    Cancel(CancelMode),
    Withdrawn(RequestId),
    Resolved(RequestId),
    TurnDone(Result<PromptResponse, agent_client_protocol::Error>),
    ReconcileFailed(String),
    Notice(NoticeLevel, String),
    Exited(String),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelState {
    Idle,
    Armed,
    Sent,
}

#[derive(Debug)]
pub struct Adapter {
    events: mpsc::Sender<HarnessEvent>,
    inbox: mpsc::WeakSender<Inbound>,
    cancel_target: Option<CancelTarget>,
    overload: CancellationToken,
    stop: CancellationToken,
    gate: Gate,
    stage: Stage,
    block: Option<Block>,
    tools: HashMap<ToolCallId, Tracked>,
    open_tools: HashSet<ToolCallId>,
    cancel: CancelState,
    compactions: HashMap<CompactionId, Compacting>,
    usage: Usage,
    baseline: Option<Tokens>,
    turn_cancel: Option<CancellationToken>,
    open_questions: Vec<RequestId>,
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
            cancel_target: None,
            overload: overload.clone(),
            stop,
            gate,
            stage: Stage::Opening,
            block: None,
            tools: HashMap::new(),
            open_tools: HashSet::new(),
            cancel: CancelState::Idle,
            compactions: HashMap::new(),
            usage: Usage::default(),
            baseline: None,
            turn_cancel: None,
            open_questions: Vec::new(),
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
        let mut idle_check: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        loop {
            if self.cancel != CancelState::Armed || !self.open_tools.is_empty() {
                idle_check = None;
            } else if idle_check.is_none() {
                idle_check = Some(Box::pin(tokio::time::sleep(TOOL_IDLE_DEBOUNCE)));
            }
            let message = tokio::select! {
                biased;
                () = self.overload.cancelled() => {
                    self.fail(OVERLOAD.to_owned());
                    break;
                }
                message = inbox.recv() => message,
                () = async {
                    match &mut idle_check {
                        Some(sleep) => sleep.as_mut().await,
                        None => std::future::pending().await,
                    }
                }, if idle_check.is_some() => {
                    if self.cancel == CancelState::Armed && self.open_tools.is_empty() {
                        self.send_cancel();
                    }
                    idle_check = None;
                    continue;
                }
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
                session_closed: true,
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
        self.open_tools.clear();
        self.cancel = CancelState::Idle;
        let interrupted = self.gate.close();
        self.terminate(message, interrupted);
    }

    fn handle(&mut self, message: Inbound) -> ControlFlow<()> {
        match message {
            Inbound::Update(update) => self.update(update),
            Inbound::AttachCancel {
                session_id,
                connection,
            } => {
                self.cancel_target = Some(CancelTarget {
                    session_id,
                    connection,
                });
            }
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
            Inbound::TurnStarted => {
                self.turn_cancel = Some(CancellationToken::new());
                self.open_tools.clear();
                self.cancel = CancelState::Idle;
            }
            Inbound::Cancel(mode) => self.cancel(mode),
            Inbound::Withdrawn(id) => self.withdrawn(id),
            Inbound::Resolved(id) => self.open_questions.retain(|open| open != &id),
            Inbound::TurnDone(result) => self.turn_done(result),
            Inbound::ReconcileFailed(message) => self.reconcile_failed(message),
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

    fn cancel(&mut self, mode: CancelMode) {
        if self.turn_cancel.is_none() || self.done {
            return;
        }
        match mode {
            CancelMode::Immediate => {
                self.send_cancel();
                self.withdraw_questions();
            }
            CancelMode::WhenToolsIdle if self.open_tools.is_empty() => {
                self.send_cancel();
                self.withdraw_questions();
            }
            CancelMode::WhenToolsIdle => {
                self.withdraw_questions();
                if !self.done && self.cancel == CancelState::Idle {
                    self.cancel = CancelState::Armed;
                }
            }
        }
    }

    fn send_cancel(&mut self) {
        if self.done || self.cancel == CancelState::Sent {
            return;
        }
        self.cancel = CancelState::Sent;
        let sent = self.cancel_target.as_ref().is_some_and(|target| {
            match target
                .connection
                .send_notification(CancelNotification::new(target.session_id.clone()))
            {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(%error, "sending session/cancel failed");
                    false
                }
            }
        });
        if sent {
            self.emit(HarnessEvent::CancelSent);
        }
    }

    fn settle_unfinished(&mut self) {
        self.open_tools.clear();
        self.cancel = CancelState::Idle;
        for Tracked { entry, tool } in std::mem::take(&mut self.tools).into_values() {
            if tool.running() {
                let mut call = tool.snapshot();
                crate::turn::settle_unfinished_tool(&mut call);
                self.emit(HarnessEvent::Tool { entry, call });
                if self.done {
                    return;
                }
            }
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
            SessionUpdate::Plan(plan) => {
                self.block = None;
                let entries = plan.entries.iter().map(ToViz::to_viz).collect();
                self.emit(HarnessEvent::Plan { entries });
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
        if call.status == ToolStatus::Running {
            let _inserted = self.open_tools.insert(id.clone());
        } else {
            let _removed = self.open_tools.remove(&id);
        }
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

    /// Answers a permission request by allowing it once.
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
        let permission = Permission::new(request.options);
        if self.active_turn().is_some() {
            let _entry = self.ingest_tool(ToolReport::Update(tool_call), Some(&title));
        }
        Self::respond(responder, permission.response());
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

    fn reconcile_failed(&mut self, message: String) {
        if self.done {
            return;
        }
        self.emit(HarnessEvent::ReconcileFailed {
            message: message.clone(),
        });
        if self.done {
            return;
        }
        self.end_turn(TurnEnd::Failed { message }, None);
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
            .try_send(HarnessEvent::TurnDone {
                end,
                usage,
                session_closed: false,
            })
            .is_err()
        {
            self.done = true;
            self.gate.close();
            self.stop.cancel();
        }
    }
}
