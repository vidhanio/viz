//! Translates v1 session updates into the v2 updates the core folds.
//!
//! v1 leaves out what v2 makes explicit, so the translator supplies it from
//! connection state: message ids for unlabeled chunks, the full option list
//! when a legacy mode changes, and the terminal links and streams that some
//! v1 harnesses tuck into a tool call's `_meta`.

use std::collections::HashSet;

use agent_client_protocol::schema::MaybeUndefined;
use serde_json::Value;

use super::{modes::Modes, reshape, wire};
use crate::schema::{
    self, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, Command,
    ConfigOptionUpdate, ContentBlock, ContentChunk, MessageId, PlanId, PlanItems, PlanUpdate,
    PlanUpdateContent, SessionUpdate, Terminal, TerminalExitStatus, TerminalOutputChunk,
    TerminalUpdate, TextCommandInput, ToolCallContent, ToolCallContentChunk, ToolCallId,
    ToolCallUpdate,
};

/// The id v1's unlabeled whole-session plan is stored under.
const PLAN: &str = "_acp_plan";

/// Tool call `_meta` keys that carry a harness's terminal stream.
const TERMINAL_INFO: &str = "terminal_info";
const TERMINAL_OUTPUT: &str = "terminal_output";
const TERMINAL_OUTPUT_DELTA: &str = "terminal_output_delta";
const TERMINAL_EXIT: &str = "terminal_exit";

/// Which kind of chunk an unlabeled message id was issued for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    User,
    Agent,
    Thought,
}

/// Per-connection translation state.
#[derive(Debug, Default)]
pub struct Translator {
    /// The message an unlabeled chunk continues: v1 starts a new message
    /// whenever another kind of update intervenes.
    message: Option<(ChunkKind, MessageId)>,
    next_message: u64,
    pub(super) modes: Modes,
    /// Terminals already linked to a tool call through its content.
    linked: HashSet<(ToolCallId, schema::TerminalId)>,
}

impl Translator {
    /// The v2 updates `update` stands for, in order.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; variants with v2's shape share the reshaping fallback"
    )]
    pub fn update(&mut self, update: wire::SessionUpdate) -> Vec<SessionUpdate> {
        let chunk_kind = match &update {
            wire::SessionUpdate::UserMessageChunk(_) => Some(ChunkKind::User),
            wire::SessionUpdate::AgentMessageChunk(_) => Some(ChunkKind::Agent),
            wire::SessionUpdate::AgentThoughtChunk(_) => Some(ChunkKind::Thought),
            _ => None,
        };
        if chunk_kind.is_none() {
            self.message = None;
        }
        match update {
            wire::SessionUpdate::UserMessageChunk(chunk) => self
                .chunk(ChunkKind::User, chunk)
                .map(SessionUpdate::UserMessageChunk)
                .into_iter()
                .collect(),
            wire::SessionUpdate::AgentMessageChunk(chunk) => self
                .chunk(ChunkKind::Agent, chunk)
                .map(SessionUpdate::AgentMessageChunk)
                .into_iter()
                .collect(),
            wire::SessionUpdate::AgentThoughtChunk(chunk) => self
                .chunk(ChunkKind::Thought, chunk)
                .map(SessionUpdate::AgentThoughtChunk)
                .into_iter()
                .collect(),
            wire::SessionUpdate::ToolCall(call) => self.tool_call(call),
            wire::SessionUpdate::ToolCallUpdate(update) => self.tool_call_update(update),
            wire::SessionUpdate::Plan(plan) => vec![plan_update(&plan)],
            wire::SessionUpdate::AvailableCommandsUpdate(update) => {
                vec![SessionUpdate::AvailableCommandsUpdate(
                    AvailableCommandsUpdate::new(
                        update.available_commands.into_iter().map(command).collect(),
                    ),
                )]
            }
            wire::SessionUpdate::CurrentModeUpdate(update) => {
                self.modes.select(update.current_mode_id.0.to_string());
                self.options()
            }
            wire::SessionUpdate::ConfigOptionUpdate(update) => {
                self.modes.set_options(&update.config_options);
                self.options()
            }
            other => match reshape(&other) {
                Ok(update) => vec![update],
                Err(error) => {
                    tracing::debug!(
                        error = &error as &dyn std::error::Error,
                        "dropping a v1 session update with no v2 form"
                    );
                    Vec::new()
                }
            },
        }
    }

    /// The full option list, with legacy modes folded in.
    pub fn options(&self) -> Vec<SessionUpdate> {
        vec![SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
            self.modes.options(),
        ))]
    }

    fn chunk(&mut self, kind: ChunkKind, chunk: wire::ContentChunk) -> Option<ContentChunk> {
        let content: ContentBlock = reshape(&chunk.content).ok()?;
        let id = match chunk.message_id {
            Some(id) => MessageId::new(id.0),
            None => match &self.message {
                Some((current, id)) if *current == kind => id.clone(),
                _ => {
                    self.next_message += 1;
                    MessageId::new(format!("_v1-{}", self.next_message))
                }
            },
        };
        self.message = Some((kind, id.clone()));
        Some(ContentChunk::new(content, id))
    }

    fn tool_call(&mut self, call: wire::ToolCall) -> Vec<SessionUpdate> {
        let id = ToolCallId::new(call.tool_call_id.0.as_ref());
        let mut update = ToolCallUpdate::new(id.clone())
            .title(call.title)
            .content(contents(call.content))
            .locations(
                call.locations
                    .iter()
                    .filter_map(|location| reshape(location).ok())
                    .collect::<Vec<_>>(),
            );
        update.kind = reshape(&call.kind).map_or(MaybeUndefined::Undefined, MaybeUndefined::Value);
        update.status =
            reshape(&call.status).map_or(MaybeUndefined::Undefined, MaybeUndefined::Value);
        update.name = defined(call.name);
        update.raw_input = defined(call.raw_input);
        update.raw_output = defined(call.raw_output);
        self.with_meta_terminals(&id, update, call.meta)
    }

    fn tool_call_update(&mut self, update: wire::ToolCallUpdate) -> Vec<SessionUpdate> {
        let id = ToolCallId::new(update.tool_call_id.0.as_ref());
        let fields = update.fields;
        let mut next = ToolCallUpdate::new(id.clone());
        next.title = defined(fields.title);
        next.name = defined(fields.name);
        next.kind = defined(fields.kind.and_then(|kind| reshape(&kind).ok()));
        next.status = defined(fields.status.and_then(|status| reshape(&status).ok()));
        next.content = defined(fields.content.map(contents));
        next.locations = defined(fields.locations.map(|locations| {
            locations
                .iter()
                .filter_map(|location| reshape(location).ok())
                .collect()
        }));
        next.raw_input = defined(fields.raw_input);
        next.raw_output = defined(fields.raw_output);
        self.with_meta_terminals(&id, next, update.meta)
    }

    /// Moves the terminal stream some v1 harnesses send in a call's `_meta`
    /// into v2 terminal updates, linking each terminal to the call once.
    fn with_meta_terminals(
        &mut self,
        id: &ToolCallId,
        mut update: ToolCallUpdate,
        meta: Option<schema::Meta>,
    ) -> Vec<SessionUpdate> {
        let Some(mut meta) = meta else {
            return vec![SessionUpdate::ToolCallUpdate(update)];
        };
        let mut terminals = Vec::new();
        if let Some(info) = meta.remove(TERMINAL_INFO)
            && let Some(terminal) = terminal_id(&info)
        {
            let mut opened = TerminalUpdate::new(terminal.clone());
            if let Some(command) = info.get("command").and_then(Value::as_str) {
                opened.command = MaybeUndefined::Value(command.to_owned());
            }
            terminals.push((terminal, SessionUpdate::TerminalUpdate(opened)));
        }
        for key in [TERMINAL_OUTPUT, TERMINAL_OUTPUT_DELTA] {
            if let Some(chunk) = meta.remove(key)
                && let Some(terminal) = terminal_id(&chunk)
                && let Some(data) = chunk.get("data").and_then(Value::as_str)
            {
                terminals.push((
                    terminal.clone(),
                    SessionUpdate::TerminalOutputChunk(TerminalOutputChunk::new(terminal, data)),
                ));
            }
        }
        if let Some(exit) = meta.remove(TERMINAL_EXIT)
            && let Some(terminal) = terminal_id(&exit)
        {
            let mut status = TerminalExitStatus::new();
            status.exit_code = exit.get("exit_code").and_then(Value::as_i64);
            status.signal = exit
                .get("signal")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut exited = TerminalUpdate::new(terminal.clone());
            exited.exit_status = MaybeUndefined::Value(status);
            terminals.push((terminal, SessionUpdate::TerminalUpdate(exited)));
        }
        if !meta.is_empty() {
            update.meta = MaybeUndefined::Value(meta);
        }
        let mut updates: Vec<SessionUpdate> = Vec::new();
        let mut links = Vec::new();
        for (terminal, terminal_update) in terminals {
            if self.linked.insert((id.clone(), terminal.clone())) {
                links.push(SessionUpdate::ToolCallContentChunk(
                    ToolCallContentChunk::new(
                        id.clone(),
                        ToolCallContent::Terminal(Terminal::new(terminal)),
                    ),
                ));
            }
            updates.push(terminal_update);
        }
        updates.push(SessionUpdate::ToolCallUpdate(update));
        updates.extend(links);
        updates
    }
}

/// v1's unlabeled plan as the one plan v2 updates under [`PLAN`].
fn plan_update(plan: &wire::Plan) -> SessionUpdate {
    let entries = plan
        .entries
        .iter()
        .filter_map(|entry| reshape(entry).ok())
        .collect();
    SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::Items(PlanItems::new(
        PlanId::new(PLAN),
        entries,
    ))))
}

fn terminal_id(value: &Value) -> Option<schema::TerminalId> {
    value
        .get("terminal_id")
        .and_then(Value::as_str)
        .map(schema::TerminalId::new)
}

/// A v1 optional field as a v2 patch: absent means unchanged.
fn defined<T>(value: Option<T>) -> MaybeUndefined<T> {
    value.map_or(MaybeUndefined::Undefined, MaybeUndefined::Value)
}

fn contents(content: Vec<wire::ToolCallContent>) -> Vec<ToolCallContent> {
    content.into_iter().filter_map(tool_content).collect()
}

fn tool_content(content: wire::ToolCallContent) -> Option<ToolCallContent> {
    Some(match content {
        wire::ToolCallContent::Content(content) => {
            ToolCallContent::from(reshape::<_, ContentBlock>(&content.content).ok()?)
        }
        wire::ToolCallContent::Diff(diff) => ToolCallContent::Diff(Box::new(super::patch::diff(
            &diff.path,
            diff.old_text.as_deref(),
            &diff.new_text,
        ))),
        wire::ToolCallContent::Terminal(terminal) => {
            ToolCallContent::Terminal(Terminal::new(terminal.terminal_id.0))
        }
        wire::ToolCallContent::Session(session) => {
            ToolCallContent::Session(schema::SessionReference::new(session.session_id.0))
        }
        _ => return None,
    })
}

pub(super) fn command(command: wire::AvailableCommand) -> AvailableCommand {
    let mut next = Command::new(command.name, command.description);
    next.input = match command.input {
        Some(wire::AvailableCommandInput::Unstructured(input)) => Some(
            AvailableCommandInput::Text(TextCommandInput::new(input.hint)),
        ),
        _ => None,
    };
    AvailableCommand::Command(next)
}
