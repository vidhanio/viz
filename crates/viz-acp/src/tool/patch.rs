//! Folds ACP tool call reports into a [`ToolCall`].

use std::sync::Arc;

use serde_json::Value;
use viz_protocol::{Exit, FileTarget, Terminal, ToolCall, ToolCallStatus, ToolContent, ToolDiff};

use super::{block, normalize, review};
use crate::{
    receipts::{ReceiptBook, Receipts},
    schema::{
        self, ContentBlock, Meta, ToolCallContent, ToolCallLocation, ToolCallStatus as AcpStatus,
        ToolCallUpdate, ToolKind,
    },
};

/// 20 MiB of media expands to about 27 MiB in base64.
const TOOL_CONTENT_BYTES: usize = 28 * 1024 * 1024;
const TOOL_OUTPUT_BYTES: usize = 1024 * 1024;

/// Metadata that streams a terminal and is not kept as metadata.
const TERMINAL_META: [&str; 4] = [
    "terminal_info",
    "terminal_output",
    "terminal_output_delta",
    "terminal_exit",
];

/// One report's fields, from a `tool_call` or a `tool_call_update`.
#[derive(Debug, Default)]
pub struct ToolFields {
    title: Option<String>,
    name: Option<String>,
    kind: Option<ToolKind>,
    status: Option<AcpStatus>,
    content: Option<Vec<ToolCallContent>>,
    locations: Option<Vec<ToolCallLocation>>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    meta: Option<Meta>,
}

impl ToolFields {
    pub(crate) const fn status(&self) -> Option<AcpStatus> {
        self.status
    }
}

impl From<schema::ToolCall> for ToolFields {
    fn from(call: schema::ToolCall) -> Self {
        Self {
            title: Some(call.title),
            name: call.name,
            kind: Some(call.kind),
            status: Some(call.status),
            content: Some(call.content),
            locations: Some(call.locations),
            raw_input: call.raw_input,
            raw_output: call.raw_output,
            meta: call.meta,
        }
    }
}

impl From<ToolCallUpdate> for ToolFields {
    fn from(update: ToolCallUpdate) -> Self {
        let fields = update.fields;
        Self {
            title: fields.title,
            name: fields.name,
            kind: fields.kind,
            status: fields.status,
            content: fields.content,
            locations: fields.locations,
            raw_input: fields.raw_input,
            raw_output: fields.raw_output,
            meta: update.meta,
        }
    }
}

/// A report for a call the fold no longer holds, to apply to the record the
/// caller stored.
#[derive(Debug)]
pub struct ToolPatch {
    pub id: String,
    /// Identity used if this report is the first one persisted for the call.
    pub key: String,
    pub order: u64,
    pub(crate) fields: ToolFields,
    pub(crate) receipts: Arc<Receipts>,
    pub(crate) observed_at: i64,
}

impl ToolPatch {
    /// The stored call with this report applied.
    #[must_use]
    pub fn apply(self, mut call: ToolCall) -> ToolCall {
        self.receipts
            .with_book(|book| call.report(self.fields, book, self.observed_at));
        call
    }
}

pub trait ToolReport {
    fn report(&mut self, fields: ToolFields, receipts: &mut ReceiptBook, observed_at: i64);
    fn set_status(&mut self, status: ToolCallStatus, observed_at: i64);
    fn replace_content(&mut self, content: Vec<ToolCallContent>, receipts: &mut ReceiptBook);
    fn terminal(&mut self, id: &str) -> &mut Terminal;
    fn read_meta(&mut self, meta: Meta, receipts: &mut ReceiptBook);
}

impl ToolReport for ToolCall {
    /// Applies one report.
    fn report(&mut self, fields: ToolFields, receipts: &mut ReceiptBook, observed_at: i64) {
        let input_changed = fields.title.is_some()
            || fields.name.is_some()
            || fields.kind.is_some()
            || fields.raw_input.is_some()
            || fields.locations.is_some()
            || fields.content.as_ref().is_some_and(|content| {
                self.diffs().next().is_some()
                    || content
                        .iter()
                        .any(|item| matches!(item, ToolCallContent::Diff(_)))
            });
        let output_changed = input_changed
            || fields.content.is_some()
            || fields.raw_output.is_some()
            || fields
                .meta
                .as_ref()
                .is_some_and(|meta| TERMINAL_META.iter().any(|key| meta.contains_key(*key)))
            || (fields.status.is_some() && self.display_output.is_some());
        if let Some(title) = fields.title {
            self.title = title;
        }
        if fields.name.is_some() {
            self.name = fields.name;
        }
        if let Some(kind) = fields.kind {
            self.kind = serde_json::to_value(kind)
                .ok()
                .and_then(|kind| kind.as_str().map(str::to_owned));
        }
        if let Some(status) = fields.status {
            self.set_status(
                match status {
                    AcpStatus::InProgress => ToolCallStatus::InProgress,
                    AcpStatus::Completed => ToolCallStatus::Completed,
                    AcpStatus::Failed => ToolCallStatus::Failed,
                    _ => ToolCallStatus::Pending,
                },
                observed_at,
            );
        }
        self.started_at.get_or_insert(observed_at);
        if let Some(input) = fields.raw_input {
            self.raw_input = Some(input);
        }
        if let Some(mut output) = fields.raw_output {
            if let Some(link) = receipts.strip_value(&mut output, &self.id) {
                self.viz = Some(link);
            }
            if let Some(code) = exit_code(&output) {
                self.exit = Some(Exit {
                    code: Some(code),
                    signal: None,
                });
            }
            self.raw_output = Some(bound_raw_output(output));
        }
        if let Some(content) = fields.content {
            self.replace_content(content, receipts);
        }
        if let Some(meta) = fields.meta {
            self.read_meta(meta, receipts);
        }
        if let Some(locations) = fields.locations {
            self.locations = locations
                .into_iter()
                .map(|location| FileTarget {
                    path: location.path.to_string_lossy().into_owned(),
                    location: normalize::location(location.line, None),
                })
                .collect();
        }
        review::read(self);
        if input_changed {
            normalize::normalize_input(self);
        }
        if output_changed {
            normalize::normalize_output(self);
        }
    }

    fn set_status(&mut self, status: ToolCallStatus, observed_at: i64) {
        if status == ToolCallStatus::InProgress && self.status == ToolCallStatus::Pending {
            self.started_at = Some(observed_at);
        }
        if status.is_settled() {
            self.ended_at.get_or_insert(observed_at);
        } else {
            self.ended_at = None;
        }
        self.status = status;
    }

    fn replace_content(&mut self, content: Vec<ToolCallContent>, receipts: &mut ReceiptBook) {
        self.content.clear();
        for item in content {
            let item = match item {
                ToolCallContent::Diff(diff) => ToolContent::Diff(ToolDiff::new(
                    diff.path.to_string_lossy().into_owned(),
                    diff.old_text,
                    diff.new_text,
                )),
                ToolCallContent::Content(content) => match content.content {
                    ContentBlock::Text(mut text) => {
                        let (stripped, link) = receipts.strip(&text.text, &self.id);
                        if link.is_some() {
                            self.viz = link;
                        }
                        text.text = stripped;
                        ToolContent::Block(Box::new(block(ContentBlock::Text(text))))
                    }
                    content => ToolContent::Block(Box::new(block(content))),
                },
                ToolCallContent::Terminal(terminal) => {
                    self.terminal(&terminal.terminal_id.0);
                    ToolContent::Terminal(terminal.terminal_id.0.to_string())
                }
                ToolCallContent::Session(session) => {
                    ToolContent::Session(session.session_id.0.to_string())
                }
                _ => continue,
            };
            self.content.push(item);
        }
        bound_content(&mut self.content);
    }

    fn terminal(&mut self, id: &str) -> &mut Terminal {
        let index = self
            .terminals
            .iter()
            .position(|terminal| terminal.id == *id)
            .unwrap_or_else(|| {
                self.terminals.push(Terminal {
                    id: id.to_owned(),
                    output: String::new(),
                    truncated: false,
                    exit: None,
                });
                self.terminals.len() - 1
            });
        &mut self.terminals[index]
    }

    /// Keeps `meta`, reading the caller of a subagent's call and the terminal
    /// stream that harnesses send there (`terminal_output` for a shown
    /// terminal, `terminal_output_delta` for other commands).
    fn read_meta(&mut self, mut meta: Meta, receipts: &mut ReceiptBook) {
        let parent = meta
            .get("claudeCode")
            .and_then(|meta| meta.get("parentToolUseId"))
            .or_else(|| meta.get("parentToolCallId"))
            .and_then(Value::as_str);
        if let Some(parent) = parent {
            self.parent = Some(parent.to_owned());
        }
        let [info, output, delta, exit] = TERMINAL_META.map(|key| meta.remove(key));
        if let Some(id) = info.as_ref().and_then(terminal_id) {
            self.terminal(id);
        }
        for chunk in [output, delta].into_iter().flatten() {
            let Some(data) = chunk.get("data").and_then(Value::as_str) else {
                continue;
            };
            let (data, link) = receipts.strip(data, &self.id);
            if link.is_some() {
                self.viz = link;
            }
            if let Some(id) = terminal_id(&chunk) {
                let terminal = self.terminal(id);
                terminal.output.push_str(&data);
                terminal.truncated |= retain_tail(&mut terminal.output, TOOL_OUTPUT_BYTES);
            }
        }
        if let Some(status) = exit
            && let Some(id) = terminal_id(&status)
        {
            let exit = Exit {
                code: status.get("exit_code").and_then(Value::as_i64),
                signal: status
                    .get("signal")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            };
            self.terminal(id).exit = Some(exit.clone());
            self.exit = Some(exit);
        }
        if !meta.is_empty() {
            self.meta.get_or_insert_with(Meta::new).extend(meta);
        }
    }
}

fn retain_tail(text: &mut String, limit: usize) -> bool {
    let excess = text.len().saturating_sub(limit);
    if excess == 0 {
        return false;
    }
    text.drain(..text.ceil_char_boundary(excess));
    true
}

fn bound_raw_output(output: Value) -> Value {
    if let Value::String(mut text) = output {
        bound_json_string(&mut text, TOOL_OUTPUT_BYTES - 2);
        return Value::String(text);
    }
    let Ok(mut text) = serde_json::to_string(&output) else {
        return Value::Null;
    };
    if text.len() <= TOOL_OUTPUT_BYTES {
        return output;
    }
    bound_json_string(&mut text, TOOL_OUTPUT_BYTES - 2);
    Value::String(text)
}

/// Budget the encoded suffix, including JSON's escaping of control bytes.
fn bound_json_string(text: &mut String, mut budget: usize) {
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        let Some(remaining) = budget.checked_sub(bytes) else {
            break;
        };
        start = index;
        budget = remaining;
    }
    text.drain(..start);
}

fn bound_content(content: &mut Vec<ToolContent>) {
    let mut remaining = TOOL_CONTENT_BYTES - 2;
    let mut kept = Vec::new();
    for mut item in content.drain(..).rev() {
        let Ok(encoded) = serde_json::to_vec(&item) else {
            continue;
        };
        let separator = usize::from(!kept.is_empty());
        if encoded.len() + separator <= remaining {
            remaining -= encoded.len() + separator;
            kept.push(item);
            continue;
        }
        if let ToolContent::Block(block) = &mut item
            && block.kind == viz_protocol::ContentKind::Text
            && let Some(Value::String(text)) = block.payload.get_mut("text")
        {
            let original = std::mem::take(text);
            let overhead = serde_json::to_vec(&item).map_or(usize::MAX, |bytes| bytes.len());
            if let Some(budget) = remaining.saturating_sub(separator).checked_sub(overhead)
                && budget > 0
                && let ToolContent::Block(block) = &mut item
            {
                let mut tail = original;
                bound_json_string(&mut tail, budget);
                block.payload["text"] = Value::String(tail);
                kept.push(item);
            }
        }
        break;
    }
    content.extend(kept.into_iter().rev());
}

fn terminal_id(value: &Value) -> Option<&str> {
    value.get("terminal_id").and_then(Value::as_str)
}

/// The exit code in a command's raw output: `exit_code` or `exitCode`, at the
/// top or under `details` or `metadata`.
fn exit_code(output: &Value) -> Option<i64> {
    let read = |value: &Value| {
        ["exit_code", "exitCode"]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_i64))
    };
    read(output).or_else(|| {
        ["details", "metadata"]
            .iter()
            .find_map(|key| output.get(*key).and_then(read))
    })
}
