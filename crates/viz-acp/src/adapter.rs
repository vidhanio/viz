//! The one task that owns a session's normalization state and turns ACP
//! traffic into [`HarnessEvent`]s, in the order the harness sent it.

use std::collections::HashMap;

use agent_client_protocol::{
    schema::MaybeUndefined,
    v1::{
        Responder,
        schema::{
            CompactionId, CompactionStatus, CompactionUpdate, ContentChunk,
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
            ElicitationMode, MessageId, Notice, PromptResponse, RequestPermissionRequest,
            RequestPermissionResponse, SessionConfigOption, SessionUpdate, StopReason, ToolCall,
            ToolCallId, ToolCallStatus, ToolCallUpdate, UsageUpdate,
        },
    },
};
use tokio::sync::{mpsc, oneshot};
use viz_protocol::{
    EntryId, HarnessOption, NoticeLevel, Question, QuestionAnswer, SlashCommand, TurnOutcome, Usage,
};

use crate::{
    convert::{Text as _, ToViz},
    question::{Form, Permission},
};

/// The stream of everything a session reports.
pub type Events = mpsc::UnboundedReceiver<HarnessEvent>;

/// Something a harness session reported, as `viz-protocol` data.
///
/// Transcript events carry an adapter-minted [`EntryId`]: deltas with the same
/// id extend one text or thought block, and a tool keeps its id across every
/// report so its entry updates in place.
#[derive(Debug)]
pub enum HarnessEvent {
    /// Assistant prose appended to the text block `entry`.
    TextDelta {
        /// Block being extended.
        entry: EntryId,
        /// Appended text.
        chunk: String,
    },
    /// Reasoning appended to the thought block `entry`.
    ThoughtDelta {
        /// Block being extended.
        entry: EntryId,
        /// Appended text.
        chunk: String,
    },
    /// A tool call's full current state. It is finished once its status is
    /// no longer [`Running`](viz_protocol::ToolStatus::Running).
    Tool {
        /// The tool's entry.
        entry: EntryId,
        /// Current state.
        call: viz_protocol::ToolCall,
    },
    /// The harness is blocked until the question is answered.
    Question(PendingQuestion),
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
    /// The running turn ended.
    TurnDone {
        /// How it ended.
        end: TurnEnd,
        /// Metrics at the end of the turn.
        usage: Usage,
    },
    /// The harness process is gone; the session is dead and must be reopened.
    Exited {
        /// How it ended, with the tail of its stderr.
        message: String,
    },
}

/// A question the harness is waiting on. Send the answer on `reply`;
/// dropping `reply` (for example when cancelling the turn) cancels it.
#[derive(Debug)]
pub struct PendingQuestion {
    /// What to show the user.
    pub question: Question,
    /// Where the answer goes.
    pub reply: oneshot::Sender<QuestionAnswer>,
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

/// What the connection and session hand the adapter, in arrival order.
#[derive(Debug)]
pub enum Inbound {
    /// A `session/update` notification.
    Update(SessionUpdate),
    /// Whether the harness is replaying history for `session/load`, whose
    /// transcript viz already has.
    Replaying(bool),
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
    /// The running prompt's response.
    TurnDone(Result<PromptResponse, agent_client_protocol::Error>),
    /// Something to tell the user.
    Notice(NoticeLevel, String),
    /// The harness process ended.
    Exited(String),
}

/// The adapter's inbox. Sending after the adapter stopped is a no-op: by then
/// nobody reads the session's events.
#[derive(Debug, Clone)]
pub struct Inbox(mpsc::UnboundedSender<Inbound>);

impl Inbox {
    pub fn send(&self, message: Inbound) {
        if self.0.send(message).is_err() {
            tracing::trace!("harness message dropped: the session's adapter has stopped");
        }
    }
}

/// The text or thought block deltas currently extend.
#[derive(Debug)]
struct Block {
    thought: bool,
    entry: EntryId,
    message: Option<MessageId>,
}

#[derive(Debug)]
struct Tracked {
    entry: EntryId,
    call: ToolCall,
}

#[derive(Debug)]
struct Compacting {
    entry: EntryId,
    summary: String,
}

/// Normalization state for one session.
#[derive(Debug)]
pub struct Adapter {
    events: mpsc::UnboundedSender<HarnessEvent>,
    replaying: bool,
    block: Option<Block>,
    tools: HashMap<ToolCallId, Tracked>,
    plan: Option<EntryId>,
    compactions: HashMap<CompactionId, Compacting>,
    usage: Usage,
}

impl Adapter {
    /// Starts the adapter task, returning its inbox and the event stream.
    pub fn spawn() -> (Inbox, Events) {
        let (inbound, mut inbox) = mpsc::unbounded_channel();
        let (events, stream) = mpsc::unbounded_channel();
        let mut adapter = Self {
            events,
            replaying: false,
            block: None,
            tools: HashMap::new(),
            plan: None,
            compactions: HashMap::new(),
            usage: Usage::default(),
        };
        tokio::spawn(async move {
            while let Some(message) = inbox.recv().await {
                adapter.handle(message);
            }
        });
        (Inbox(inbound), stream)
    }

    fn emit(&self, event: HarnessEvent) {
        if self.events.send(event).is_err() {
            tracing::trace!("harness event dropped: the session's events are no longer read");
        }
    }

    fn handle(&mut self, message: Inbound) {
        match message {
            Inbound::Update(update) => self.update(update),
            Inbound::Replaying(replaying) => self.replaying = replaying,
            Inbound::Options(options) => self.options(&options),
            Inbound::Permission(request, responder) => self.permission(request, responder),
            Inbound::Elicitation(request, responder) => self.elicitation(request, responder),
            Inbound::TurnDone(result) => self.turn_done(result),
            Inbound::Notice(level, message) => self.emit(HarnessEvent::Notice { level, message }),
            Inbound::Exited(message) => self.emit(HarnessEvent::Exited { message }),
        }
    }

    fn update(&mut self, update: SessionUpdate) {
        let live = matches!(
            update,
            SessionUpdate::ConfigOptionUpdate(_) | SessionUpdate::AvailableCommandsUpdate(_)
        );
        if self.replaying && !live {
            return;
        }
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => self.chunk(false, &chunk),
            SessionUpdate::AgentThoughtChunk(chunk) => self.chunk(true, &chunk),
            SessionUpdate::ToolCall(call) => {
                let entry = self
                    .tools
                    .get(&call.tool_call_id)
                    .map_or_else(EntryId::new, |tracked| tracked.entry.clone());
                self.track(entry, call);
            }
            SessionUpdate::ToolCallUpdate(update) => self.tool_update(update),
            SessionUpdate::Plan(plan) => {
                self.block = None;
                let entry = self.plan.get_or_insert_with(EntryId::new).clone();
                self.emit(HarnessEvent::Tool {
                    entry,
                    call: plan.to_viz(),
                });
            }
            SessionUpdate::AvailableCommandsUpdate(update) => self.emit(HarnessEvent::Commands(
                update
                    .available_commands
                    .iter()
                    .map(ToViz::to_viz)
                    .collect(),
            )),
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

    fn notice(&self, notice: Notice) {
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
    fn chunk(&mut self, thought: bool, chunk: &ContentChunk) {
        let Some(text) = chunk.content.text() else {
            return;
        };
        let continues = self.block.as_ref().is_some_and(|block| {
            block.thought == thought
                && (block.message.is_none()
                    || chunk.message_id.is_none()
                    || block.message == chunk.message_id)
        });
        if !continues {
            self.block = Some(Block {
                thought,
                entry: EntryId::new(),
                message: chunk.message_id.clone(),
            });
        }
        let Some(block) = &self.block else {
            return;
        };
        let entry = block.entry.clone();
        let chunk = text.to_owned();
        self.emit(if thought {
            HarnessEvent::ThoughtDelta { entry, chunk }
        } else {
            HarnessEvent::TextDelta { entry, chunk }
        });
    }

    fn track(&mut self, entry: EntryId, call: ToolCall) {
        self.block = None;
        self.emit(HarnessEvent::Tool {
            entry: entry.clone(),
            call: call.to_viz(),
        });
        self.tools
            .insert(call.tool_call_id.clone(), Tracked { entry, call });
    }

    fn tool_update(&mut self, update: ToolCallUpdate) {
        let Some(tracked) = self.tools.get_mut(&update.tool_call_id) else {
            // Some harnesses report a call first through an update.
            match ToolCall::try_from(update) {
                Ok(call) => self.track(EntryId::new(), call),
                Err(error) => tracing::debug!(%error, "ignored update for an unknown tool call"),
            }
            return;
        };
        tracked.call.update(update.fields);
        let event = HarnessEvent::Tool {
            entry: tracked.entry.clone(),
            call: tracked.call.to_viz(),
        };
        self.block = None;
        self.emit(event);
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

    fn options(&self, options: &[SessionConfigOption]) {
        self.emit(HarnessEvent::Options(
            options.iter().map(ToViz::to_viz).collect(),
        ));
    }

    fn permission(
        &self,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) {
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .or_else(|| {
                let tracked = self.tools.get(&request.tool_call.tool_call_id)?;
                Some(tracked.call.title.clone())
            })
            .unwrap_or_else(|| "this action".to_owned());
        let permission = Permission::new(request.options);
        let question = permission.question(&title);
        self.ask(question, move |answer| {
            responder.respond(RequestPermissionResponse::new(permission.outcome(answer)))
        });
    }

    fn elicitation(
        &self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) {
        let ElicitationMode::Form(form) = request.mode else {
            // viz advertises only form elicitation.
            let declined = CreateElicitationResponse::new(ElicitationAction::Decline);
            if let Err(error) = responder.respond(declined) {
                tracing::debug!(%error, "could not decline an elicitation");
            }
            return;
        };
        let form = Form::new(form.requested_schema);
        let question = form.question(request.message);
        self.ask(question, move |answer| {
            responder.respond(CreateElicitationResponse::new(form.action(answer)))
        });
    }

    /// Emits `question` and answers the harness once it is answered or
    /// dropped, without holding up later events.
    fn ask(
        &self,
        question: Question,
        respond: impl FnOnce(Option<QuestionAnswer>) -> Result<(), agent_client_protocol::Error>
        + Send
        + 'static,
    ) {
        let (reply, answer) = oneshot::channel();
        self.emit(HarnessEvent::Question(PendingQuestion { question, reply }));
        tokio::spawn(async move {
            if let Err(error) = respond(answer.await.ok()) {
                tracing::debug!(%error, "could not answer the harness's question");
            }
        });
    }

    fn turn_done(&mut self, result: Result<PromptResponse, agent_client_protocol::Error>) {
        if let Ok(PromptResponse {
            usage: Some(usage), ..
        }) = &result
        {
            self.usage.input_tokens = Some(usage.input_tokens);
            self.usage.output_tokens = Some(usage.output_tokens);
            self.usage.cached_read_tokens = usage.cached_read_tokens;
        }
        let end = TurnEnd::from_response(result);
        // A tool still running when its turn ends never finishes.
        let settled = match end {
            TurnEnd::Completed => ToolCallStatus::Completed,
            TurnEnd::Cancelled | TurnEnd::Failed { .. } => ToolCallStatus::Failed,
        };
        for tracked in std::mem::take(&mut self.tools).into_values() {
            let Tracked { entry, mut call } = tracked;
            if matches!(
                call.status,
                ToolCallStatus::Pending | ToolCallStatus::InProgress
            ) {
                call.status = settled;
                self.emit(HarnessEvent::Tool {
                    entry,
                    call: call.to_viz(),
                });
            }
        }
        self.block = None;
        self.plan = None;
        self.compactions.clear();
        let usage = self.usage.clone();
        self.usage.input_tokens = None;
        self.usage.output_tokens = None;
        self.usage.cached_read_tokens = None;
        self.emit(HarnessEvent::TurnDone { end, usage });
    }
}
