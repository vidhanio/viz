//! Converts runner content and terminal reports, folds tool reports into a
//! call, and normalizes runner-specific tool arguments and results.

use std::{borrow::Cow, path::Path};

use serde_json::Value;
use viz_protocol::{
    ContentBlock, ContentKind, Exit, FileOperation, FileTarget, Location, Review, SearchMatch,
    Terminal, ToolCall, ToolCallStatus, ToolContent, ToolDiff, ToolPayload,
};

use crate::schema::{
    self, Meta, ToolCallContent, ToolCallLocation, ToolCallStatus as AcpStatus, ToolCallUpdate,
    ToolKind,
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

const MAX_SEARCH_MATCHES: usize = 60;
const SEARCH_OUTPUT_BYTES: usize = 32_768;
const SNIPPET_CHARS: usize = 512;
const ARGUMENT_CHARS: usize = 4_000;
const INPUT_CHARS: usize = 4_000;

const OUTPUT_FIELDS: [&str; 6] = [
    "formatted_output",
    "aggregated_output",
    "output",
    "content",
    "text",
    "result",
];

const PATH_KEYS: [&str; 7] = [
    "path",
    "file_path",
    "filePath",
    "absolute_path",
    "FilePath",
    "AbsolutePath",
    "TargetFile",
];
const START_KEYS: [&str; 4] = ["StartLine", "start_line", "startLine", "line"];
const END_KEYS: [&str; 3] = ["EndLine", "end_line", "endLine"];
const OFFSET_KEYS: [&str; 2] = ["offset", "Offset"];
const COMMAND_KEYS: [&str; 5] = [
    "command",
    "cmd",
    "CommandLine",
    "commandLine",
    "command_line",
];
const QUERY_KEYS: [&str; 6] = [
    "query",
    "pattern",
    "path",
    "Query",
    "SearchQuery",
    "Pattern",
];
const URL_KEYS: [&str; 3] = ["url", "URL", "Url"];
const SUMMARY_KEYS: [&str; 10] = [
    "path",
    "file_path",
    "filePath",
    "absolute_path",
    "task",
    "query",
    "pattern",
    "url",
    "prompt",
    "i",
];

const REVIEW_PREFIX: &str = "guardian_assessment:";
const REVIEW_TITLE_LIMIT: usize = 200;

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
    /// The status this report sets, if it sets one.
    pub(crate) const fn status(&self) -> Option<AcpStatus> {
        self.status
    }
}

/// Field application and report/payload normalization for a call as reports
/// arrive.
///
/// [`ToolCall`] and [`Terminal`] are defined by `viz-protocol`, so this crate
/// cannot add inherent methods to them. The trait keeps the ingestion behavior
/// method-shaped beside the call it mutates without widening the wire crate.
pub trait ToolCallExt {
    fn report(&mut self, fields: ToolFields, observed_at: i64);
    fn input_changed(&self, fields: &ToolFields) -> bool;
    fn output_changed(&self, fields: &ToolFields, input_changed: bool) -> bool;
    fn apply_fields(&mut self, fields: ToolFields, observed_at: i64);
    fn set_status(&mut self, status: ToolCallStatus, observed_at: i64);
    fn apply_raw_output(&mut self, output: Value);
    fn replace_content(&mut self, content: Vec<ToolCallContent>);
    fn apply_locations(&mut self, locations: Vec<ToolCallLocation>);
    fn ensure_terminal(&mut self, id: &str) -> &mut Terminal;
    fn read_meta(&mut self, meta: Meta);
    fn read_streams(&mut self, chunks: [Option<Value>; 2]);
    fn read_exit(&mut self, status: &Value);
    fn read_review(&mut self);
    fn normalize_input(&mut self);
    fn tool_payload(&self, category: &str, arguments: &Arguments<'_>) -> ToolPayload;
    fn execute_payload(&self, arguments: &Arguments<'_>) -> ToolPayload;
    fn edit_payload(&self, arguments: &Arguments<'_>, operation: FileOperation) -> ToolPayload;
    fn targets(&self, arguments: &Arguments<'_>) -> Vec<FileTarget>;
    fn append_diff_targets(&self, targets: &mut Vec<FileTarget>);
    fn normalize_output(&mut self);
    fn output_head(&self) -> Option<&str>;
    fn output_source(&self) -> (String, bool);
    fn search_matches(&self, body: &str) -> Vec<SearchMatch>;
}

/// Applies a terminal output report to the terminal it belongs to.
pub trait TerminalExt {
    fn host_output(&mut self, response: schema::TerminalOutputResponse);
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
    pub fields: ToolFields,
    pub observed_at: i64,
}

impl ToolPatch {
    /// The status this report sets, if it sets one.
    #[must_use]
    pub fn status(&self) -> Option<ToolCallStatus> {
        self.fields.status().map(tool_status)
    }

    /// The stored call with this report applied.
    #[must_use]
    pub fn apply(self, mut call: ToolCall) -> ToolCall {
        call.report(self.fields, self.observed_at);
        call
    }
}

impl ToolCallExt for ToolCall {
    fn report(&mut self, fields: ToolFields, observed_at: i64) {
        let input_changed = self.input_changed(&fields);
        let output_changed = self.output_changed(&fields, input_changed);
        self.apply_fields(fields, observed_at);
        self.read_review();
        if input_changed {
            self.normalize_input();
        }
        if output_changed {
            self.normalize_output();
        }
    }

    fn input_changed(&self, fields: &ToolFields) -> bool {
        fields.title.is_some()
            || fields.name.is_some()
            || fields.kind.is_some()
            || fields.raw_input.is_some()
            || fields.locations.is_some()
            || fields.content.as_ref().is_some_and(|content| {
                self.diffs().next().is_some()
                    || content
                        .iter()
                        .any(|item| matches!(item, ToolCallContent::Diff(_)))
            })
    }

    fn output_changed(&self, fields: &ToolFields, input_changed: bool) -> bool {
        input_changed
            || fields.content.is_some()
            || fields.raw_output.is_some()
            || fields
                .meta
                .as_ref()
                .is_some_and(|meta| TERMINAL_META.iter().any(|key| meta.contains_key(*key)))
            || (fields.status.is_some() && self.display_output.is_some())
    }

    fn apply_fields(&mut self, fields: ToolFields, observed_at: i64) {
        if let Some(title) = fields.title {
            self.title = title;
        }
        if let Some(name) = fields.name {
            self.name = Some(name);
        }
        if let Some(kind) = fields.kind {
            self.kind = kind_name(kind);
        }
        if let Some(status) = fields.status {
            self.set_status(tool_status(status), observed_at);
        }
        self.started_at.get_or_insert(observed_at);
        if let Some(input) = fields.raw_input {
            self.raw_input = Some(input);
        }
        if let Some(output) = fields.raw_output {
            self.apply_raw_output(output);
        }
        if let Some(content) = fields.content {
            self.replace_content(content);
        }
        if let Some(meta) = fields.meta {
            self.read_meta(meta);
        }
        if let Some(locations) = fields.locations {
            self.apply_locations(locations);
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

    fn apply_raw_output(&mut self, output: Value) {
        if let Some(code) = exit_code(&output) {
            self.exit = Some(Exit {
                code: Some(code),
                signal: None,
            });
        }
        self.raw_output = Some(bound_raw_output(output));
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    fn replace_content(&mut self, content: Vec<ToolCallContent>) {
        self.content.clear();
        for item in content {
            let item = match item {
                ToolCallContent::Diff(diff) => ToolContent::Diff(ToolDiff::new(
                    diff.path.to_string_lossy().into_owned(),
                    diff.old_text,
                    diff.new_text,
                )),
                ToolCallContent::Content(content) => {
                    ToolContent::Block(Box::new(block(content.content)))
                }
                ToolCallContent::Terminal(terminal) => {
                    self.ensure_terminal(&terminal.terminal_id.0);
                    ToolContent::Terminal(terminal.terminal_id.0.to_string())
                }
                // A session content block has no terminal or diff payload to
                // show.
                _ => continue,
            };
            self.content.push(item);
        }
        bound_content(&mut self.content);
    }

    fn apply_locations(&mut self, locations: Vec<ToolCallLocation>) {
        self.locations = locations
            .into_iter()
            .map(|location| FileTarget {
                path: location.path.to_string_lossy().into_owned(),
                location: line_range(location.line, None),
            })
            .collect();
    }

    fn ensure_terminal(&mut self, id: &str) -> &mut Terminal {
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

    /// Keeps `meta`, reading the terminal stream that harnesses send there
    /// (`terminal_output` for a shown terminal, `terminal_output_delta` for
    /// other commands).
    fn read_meta(&mut self, mut meta: Meta) {
        let [info, output, delta, exit] = TERMINAL_META.map(|key| meta.remove(key));
        if let Some(id) = info.as_ref().and_then(terminal_id) {
            self.ensure_terminal(id);
        }
        self.read_streams([output, delta]);
        if let Some(status) = exit {
            self.read_exit(&status);
        }
        if !meta.is_empty() {
            self.meta.get_or_insert_with(Meta::new).extend(meta);
        }
    }

    fn read_streams(&mut self, chunks: [Option<Value>; 2]) {
        for chunk in chunks.into_iter().flatten() {
            let Some(data) = chunk.get("data").and_then(Value::as_str) else {
                continue;
            };
            if let Some(id) = terminal_id(&chunk) {
                let terminal = self.ensure_terminal(id);
                terminal.output.push_str(data);
                terminal.truncated |= retain_tail(&mut terminal.output, TOOL_OUTPUT_BYTES);
            }
        }
    }

    fn read_exit(&mut self, status: &Value) {
        let Some(id) = terminal_id(status) else {
            return;
        };
        let exit = Exit {
            code: status.get("exit_code").and_then(Value::as_i64),
            signal: status
                .get("signal")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        self.ensure_terminal(id).exit = Some(exit.clone());
        self.exit = Some(exit);
    }

    /// Reads the review out of the raw event codex-acp attaches.
    fn read_review(&mut self) {
        if !self.id.starts_with(REVIEW_PREFIX) {
            return;
        }
        let event = self.raw_output.as_ref().or(self.raw_input.as_ref());
        let text = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let verdict = event.and_then(|event| event.get("review"));
        let review = Review {
            target: text(event.and_then(|event| event.get("targetItemId"))),
            action: event
                .and_then(|event| event.get("action"))
                .and_then(action_text),
            verdict: text(verdict.and_then(|review| review.get("status"))),
            risk: text(verdict.and_then(|review| review.get("riskLevel"))),
            authorization: text(verdict.and_then(|review| review.get("userAuthorization"))),
            rationale: text(verdict.and_then(|review| review.get("rationale"))),
        };
        if let Some(action) = &review.action {
            self.title = format!(
                "Review: {}",
                action.chars().take(REVIEW_TITLE_LIMIT).collect::<String>()
            );
        }
        self.review = Some(review);
    }

    /// Normalizes runner-specific tool arguments at ingestion.
    fn normalize_input(&mut self) {
        let arguments = Arguments::new(self);
        let name = self.name.as_deref().unwrap_or_default();
        let category = tool_category(name, self.kind.as_deref());
        let normalized = self.tool_payload(category, &arguments);
        let arguments_text = arguments
            .object()
            .and_then(|value| serde_json::to_string_pretty(value).ok())
            .map(|text| cap(&text, ARGUMENT_CHARS));
        self.payload = normalized;
        self.arguments = arguments_text;
    }

    fn tool_payload(&self, category: &str, arguments: &Arguments<'_>) -> ToolPayload {
        match category {
            "bash" | "execute" | "shell" | "terminal" => self.execute_payload(arguments),
            "read" | "read_file" => ToolPayload::Read {
                targets: self.targets(arguments),
            },
            "write" | "create" | "write_file" => self.edit_payload(arguments, FileOperation::Write),
            "edit" | "edit_file" | "apply_patch" => {
                self.edit_payload(arguments, FileOperation::Edit)
            }
            "delete" => self.edit_payload(arguments, FileOperation::Delete),
            "move" => self.edit_payload(arguments, FileOperation::Move),
            "search" | "grep" | "glob" | "web_search" => ToolPayload::Search {
                query: search_query(arguments),
                matches: Vec::new(),
            },
            "fetch" | "web_fetch" => ToolPayload::Fetch {
                url: fetch_url(arguments),
                matches: Vec::new(),
            },
            _ if self.diffs().next().is_some() => self.edit_payload(arguments, FileOperation::Edit),
            _ if self
                .name
                .as_deref()
                .is_some_and(|name| name.starts_with("mcp__")) =>
            {
                ToolPayload::Mcp {
                    summary: summary(arguments),
                }
            }
            _ => ToolPayload::Other {
                summary: summary(arguments),
            },
        }
    }

    fn execute_payload(&self, arguments: &Arguments<'_>) -> ToolPayload {
        let command = arguments
            .text(&COMMAND_KEYS)
            .or_else(|| arguments.parsed_text())
            .or_else(|| {
                arguments.plain.filter(|text| {
                    arguments.object().is_none() && !text.trim_start().starts_with(['{', '['])
                })
            })
            .or_else(|| self.title.strip_prefix("$ "))
            .map(|text| cap(text, INPUT_CHARS));
        let timeout_ms = arguments.number(&["timeout_ms", "timeoutMs"]).or_else(|| {
            arguments
                .number(&["timeout"])
                .and_then(|seconds| seconds.checked_mul(1_000))
        });
        ToolPayload::Execute {
            command,
            timeout_ms,
        }
    }

    fn edit_payload(&self, arguments: &Arguments<'_>, operation: FileOperation) -> ToolPayload {
        ToolPayload::Edit {
            operation,
            targets: self.targets(arguments),
        }
    }

    fn targets(&self, arguments: &Arguments<'_>) -> Vec<FileTarget> {
        let path = arguments.text(&PATH_KEYS);
        let start = arguments.line(&START_KEYS);
        let offset = arguments.line(&OFFSET_KEYS);
        let end = arguments.line(&END_KEYS).or_else(|| {
            if start.is_some() {
                return None;
            }
            offset.map(|line| line.saturating_add(arguments.line_limit()))
        });
        let mut targets = self.locations.clone();
        if let Some(path) = path {
            merge_target(&mut targets, file_target(path, start.or(offset), end));
        } else if let [target] = targets.as_mut_slice() {
            target.location = line_range(
                target.location.line.or(start).or(offset),
                end.or(target.location.end_line),
            );
        }
        self.append_diff_targets(&mut targets);
        targets
    }

    fn append_diff_targets(&self, targets: &mut Vec<FileTarget>) {
        for diff in self.diffs() {
            let target = file_target(&diff.path, None, None);
            if targets.iter().all(|item| item.path != target.path) {
                targets.push(target);
            }
        }
    }

    /// Normalizes runner-specific tool results at ingestion.
    fn normalize_output(&mut self) {
        let command = matches!(self.payload, ToolPayload::Execute { .. });
        let search = matches!(
            self.payload,
            ToolPayload::Search { .. } | ToolPayload::Fetch { .. }
        );
        let preserve = command
            || matches!(
                self.payload,
                ToolPayload::Read { .. } | ToolPayload::Search { .. }
            );
        if let Some(head) = self.output_head()
            && !head.is_empty()
            && !search
            && !(command && head.starts_with("Created At: "))
            && (preserve || !head.starts_with(['{', '[']))
        {
            self.display_output = None;
            return;
        }
        let (source, fallback) = self.output_source();
        let envelope = if command {
            antigravity_output(&source, self.status)
        } else {
            None
        };
        let (body, exit) = envelope.unwrap_or((source.as_str(), None));
        let body = readable_output(body, preserve);
        let hits = self.search_matches(&body);
        let display = (fallback || body.as_ref() != source.as_str()).then(|| body.into_owned());
        if self.exit.is_none()
            && let Some(code) = exit
        {
            self.exit = Some(Exit {
                code: Some(i64::from(code)),
                signal: None,
            });
        }
        match &mut self.payload {
            ToolPayload::Search { matches, .. } | ToolPayload::Fetch { matches, .. } => {
                *matches = hits;
            }
            ToolPayload::Execute { .. }
            | ToolPayload::Read { .. }
            | ToolPayload::Edit { .. }
            | ToolPayload::Mcp { .. }
            | ToolPayload::Other { .. } => {}
        }
        self.display_output = display;
    }

    fn output_head(&self) -> Option<&str> {
        let block = self.content.iter().find_map(|item| match item {
            ToolContent::Block(block) if block.kind == ContentKind::Text => block
                .payload
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty()),
            ToolContent::Block(_) | ToolContent::Diff(_) | ToolContent::Terminal(_) => None,
        });
        let terminal = self
            .terminals
            .iter()
            .map(|terminal| terminal.output.as_str())
            .find(|text| !text.trim().is_empty());
        block.or(terminal).map(|text| self.trim_output(text))
    }

    fn output_source(&self) -> (String, bool) {
        let structured = self.structured_output_text();
        let fallback = structured.is_none();
        let source = structured
            .or_else(|| {
                self.raw_output.as_ref().map(|raw| {
                    raw_text(raw, 0)
                        .unwrap_or_else(|| serde_json::to_string_pretty(raw).unwrap_or_default())
                })
            })
            .unwrap_or_default();
        (self.trim_output(&source).to_owned(), fallback)
    }

    fn search_matches(&self, body: &str) -> Vec<SearchMatch> {
        match &self.payload {
            ToolPayload::Search { .. } => {
                parse_search_matches(body, self.name.as_deref() == Some("web_search"))
            }
            ToolPayload::Fetch { .. } => parse_search_matches(body, true),
            ToolPayload::Execute { .. }
            | ToolPayload::Read { .. }
            | ToolPayload::Edit { .. }
            | ToolPayload::Mcp { .. }
            | ToolPayload::Other { .. } => Vec::new(),
        }
    }
}
fn kind_name(kind: ToolKind) -> Option<String> {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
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
            && block.kind == ContentKind::Text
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

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
const fn tool_status(status: AcpStatus) -> ToolCallStatus {
    match status {
        AcpStatus::InProgress => ToolCallStatus::InProgress,
        AcpStatus::Completed => ToolCallStatus::Completed,
        AcpStatus::Failed => ToolCallStatus::Failed,
        // Future ACP statuses have no viz equivalent yet.
        _ => ToolCallStatus::Pending,
    }
}

/// The parsed and raw forms of one call's arguments.
pub struct Arguments<'a> {
    plain: Option<&'a str>,
    parsed: Option<Value>,
    raw: Option<&'a Value>,
}

impl<'a> Arguments<'a> {
    fn new(call: &'a ToolCall) -> Self {
        let raw = call.raw_input.as_ref();
        let plain = raw.and_then(Value::as_str);
        let parsed = plain.and_then(|text| serde_json::from_str::<Value>(text).ok());
        Self { plain, parsed, raw }
    }

    fn object(&self) -> Option<&Value> {
        self.parsed
            .as_ref()
            .or(self.raw)
            .filter(|value| value.is_object())
    }

    fn text(&self, keys: &[&str]) -> Option<&str> {
        keys.iter()
            .find_map(|key| self.object()?.get(*key)?.as_str())
            .filter(|text| !text.trim().is_empty())
    }

    fn number(&self, keys: &[&str]) -> Option<u64> {
        keys.iter()
            .find_map(|key| self.object()?.get(*key)?.as_u64())
            .filter(|number| *number > 0)
    }

    fn line(&self, keys: &[&str]) -> Option<u32> {
        self.number(keys)
            .and_then(|number| u32::try_from(number).ok())
    }

    fn line_limit(&self) -> u32 {
        ["limit", "Limit"]
            .iter()
            .find_map(|key| self.object()?.get(*key)?.as_u64())
            .and_then(|number| u32::try_from(number).ok())
            .unwrap_or(1)
            .saturating_sub(1)
    }

    fn parsed_text(&self) -> Option<&str> {
        self.parsed.as_ref().and_then(Value::as_str)
    }
}

fn tool_category<'a>(name: &'a str, kind: Option<&'a str>) -> &'a str {
    match name {
        "bash" | "read" | "read_file" | "write" | "write_file" | "edit" | "edit_file"
        | "apply_patch" | "grep" | "glob" | "web_search" | "web_fetch" => name,
        _ => kind.filter(|kind| *kind != "other").unwrap_or(name),
    }
}

fn search_query(arguments: &Arguments) -> Option<String> {
    arguments
        .text(&QUERY_KEYS)
        .or_else(|| arguments.plain.filter(|_| arguments.object().is_none()))
        .map(|text| cap(text, INPUT_CHARS))
}

fn fetch_url(arguments: &Arguments) -> Option<String> {
    arguments
        .text(&URL_KEYS)
        .or_else(|| arguments.plain.filter(|_| arguments.object().is_none()))
        .map(|text| cap(text, INPUT_CHARS))
}

fn summary(arguments: &Arguments) -> Option<String> {
    arguments
        .text(&SUMMARY_KEYS)
        .or_else(|| arguments.parsed_text())
        .map(|text| cap(text, INPUT_CHARS))
}

fn merge_target(targets: &mut Vec<FileTarget>, target: FileTarget) {
    if let Some(existing) = targets
        .iter_mut()
        .find(|item| Path::new(&item.path).ends_with(&target.path))
    {
        let line = existing.location.line.or(target.location.line);
        let end = target.location.end_line.or(existing.location.end_line);
        existing.location = line_range(line, end);
    } else if targets.is_empty() {
        targets.push(target);
    }
}

fn line_range(line: Option<u32>, end_line: Option<u32>) -> Location {
    let line = line.filter(|line| *line > 0);
    Location {
        line,
        end_line: line.map(|start| end_line.unwrap_or(start).max(start)),
    }
}

fn file_target(path: &str, line: Option<u32>, end_line: Option<u32>) -> FileTarget {
    FileTarget {
        path: path.into(),
        location: line_range(line, end_line),
    }
}

fn positive_line(text: &str) -> Option<u32> {
    text.parse().ok().filter(|number| *number > 0)
}

fn cap(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Extracts structured `path:line:snippet` or URL lines from search tool
/// output.
fn parse_search_matches(output: &str, web: bool) -> Vec<SearchMatch> {
    let mut matches = Vec::new();
    for raw in search_output(output).lines() {
        if matches.len() >= MAX_SEARCH_MATCHES {
            break;
        }
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(found) = parse_search_line(line, web) {
            matches.push(found);
        }
    }
    matches
}

fn parse_search_line(line: &str, web: bool) -> Option<SearchMatch> {
    if (web || line.starts_with("http://") || line.starts_with("https://"))
        && let Some(found) = web_match(line)
    {
        return Some(found);
    }
    file_match(line)
}

fn web_match(line: &str) -> Option<SearchMatch> {
    let url_start = line.find("https://").or_else(|| line.find("http://"))?;
    let prefix = line[..url_start]
        .trim()
        .trim_end_matches([':', '-', '—', '|']);
    let rest = &line[url_start..];
    let (url, trailing) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(url, trailing)| (url, trailing.trim()));
    let snippet = cap(
        if prefix.is_empty() { trailing } else { prefix },
        SNIPPET_CHARS,
    );
    Some(SearchMatch::Web {
        url: url.trim_end_matches([')', ']', ',', '.']).to_owned(),
        snippet,
    })
}

fn file_match(line: &str) -> Option<SearchMatch> {
    if let Some((path, rest)) = line.split_once(':')
        && !path.is_empty()
        && !path.contains(char::is_whitespace)
    {
        if let Some((number, snippet)) = rest.split_once(':')
            && let Some(line_number) = positive_line(number)
        {
            return Some(file_search_match(path, Some(line_number), snippet.trim()));
        }
        if let Some(line_number) = positive_line(rest.trim()) {
            return Some(file_search_match(path, Some(line_number), ""));
        }
    }
    if !line.contains(char::is_whitespace) && (line.contains('/') || line.contains('.')) {
        return Some(file_search_match(line, None, ""));
    }
    None
}

fn file_search_match(path: &str, line: Option<u32>, snippet: &str) -> SearchMatch {
    SearchMatch::File {
        target: file_target(path, line, None),
        snippet: cap(snippet, SNIPPET_CHARS),
    }
}

fn search_output(output: &str) -> &str {
    if output.len() > SEARCH_OUTPUT_BYTES {
        output[..output.floor_char_boundary(SEARCH_OUTPUT_BYTES)]
            .rsplit_once('\n')
            .map_or("", |(lines, _)| lines)
    } else {
        output
    }
}

/// Antigravity sends the model-facing terminal envelope as ACP content:
/// <https://github.com/google-antigravity/antigravity-cli/issues/1506>
fn antigravity_output(output: &str, status: ToolCallStatus) -> Option<(&str, Option<i32>)> {
    let (timestamp, rest) = output_line(output.strip_prefix("Created At: ")?);
    if !terminal_timestamp(timestamp) {
        return None;
    }
    let (line, tail) = output_line(rest);
    let rest = if line
        .strip_prefix("Completed At: ")
        .is_some_and(terminal_timestamp)
    {
        tail
    } else {
        rest
    };
    let rest = rest.trim_start_matches(['\n', '\r']);
    let (line, tail) = output_line(rest);
    let exit_code = line
        .strip_prefix("Command exited with code ")
        .and_then(|code| code.strip_suffix('.'))
        .and_then(|code| code.parse().ok());
    let rest = if exit_code.is_some() {
        tail.trim_start_matches(['\n', '\r'])
    } else {
        rest
    };
    let (heading, body) = output_line(rest);
    if heading == "Command output:" {
        return Some((body, exit_code));
    }
    let unfinished = matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress);
    (rest.is_empty() && (exit_code.is_some() || unfinished)).then_some(("", exit_code))
}

fn output_line(text: &str) -> (&str, &str) {
    let (line, rest) = text.split_once('\n').unwrap_or((text, ""));
    (line.strip_suffix('\r').unwrap_or(line), rest)
}

fn terminal_timestamp(timestamp: &str) -> bool {
    let Some((date_time, zone)) = timestamp.split_at_checked(19) else {
        return false;
    };
    let matches_format = |text: &str, shape: &[u8]| {
        text.len() == shape.len()
            && text
                .bytes()
                .zip(shape)
                .all(|(byte, &expected)| match expected {
                    b'#' => byte.is_ascii_digit(),
                    _ => byte == expected,
                })
    };
    matches_format(date_time, b"####-##-##T##:##:##")
        && (zone == "Z"
            || zone
                .strip_prefix(['+', '-'])
                .is_some_and(|offset| matches_format(offset, b"##:##")))
}

/// Extracts prose from known result fields. A confirmed
/// delegation can get its thread ID from the same result before it is hidden.
fn readable_output(output: &str, preserve_output: bool) -> Cow<'_, str> {
    if preserve_output || !output.trim_start().starts_with(['{', '[']) {
        return Cow::Borrowed(output);
    }
    match serde_json::from_str::<Value>(output) {
        Ok(value) => json_text(value).map_or(Cow::Borrowed(output), Cow::Owned),
        Err(error) if error.is_eof() => Cow::Borrowed(""),
        Err(_) => Cow::Borrowed(output),
    }
}

fn json_text(value: Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.trim().is_empty()).then_some(text),
        Value::Object(mut fields) => ["text", "message", "error", "output", "content"]
            .into_iter()
            .find_map(|key| fields.remove(key).and_then(json_text)),
        Value::Array(items) => items
            .into_iter()
            .filter_map(json_text)
            .reduce(|mut text, next| {
                text.push('\n');
                text.push_str(&next);
                text
            }),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// Readable text from ACP `rawOutput`, whose shape is runner-specific: a
/// string, text content blocks, a known text field, or `stdout`/`stderr`;
/// `None` for anything else.
fn raw_text(value: &Value, depth: u8) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::String(text) => Some(text.clone()),
        _ if depth > 2 => None,
        Value::Array(items) => items
            .iter()
            .map(|item| raw_text(item, depth + 1))
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("\n")),
        Value::Object(record) => {
            let field = OUTPUT_FIELDS.iter().find_map(|field| {
                record
                    .get(*field)
                    .and_then(|value| raw_text(value, depth + 1))
                    .filter(|text| !text.is_empty())
            });
            field.or_else(|| {
                let streams: Vec<&str> = ["stdout", "stderr"]
                    .iter()
                    .filter_map(|name| record.get(*name).and_then(Value::as_str))
                    .filter(|text| !text.is_empty())
                    .collect();
                (!streams.is_empty()).then(|| streams.join("\n"))
            })
        }
        Value::Bool(_) | Value::Number(_) => None,
    }
}

fn action_text(action: &Value) -> Option<String> {
    let field = |name: &str| action.get(name).and_then(Value::as_str).map(str::to_owned);
    let list = |name: &str| {
        let items: Vec<&str> = action
            .get(name)?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!items.is_empty()).then(|| items.join(" "))
    };
    match action.get("type").and_then(Value::as_str)? {
        "command" => field("command"),
        "execve" => list("argv").or_else(|| field("program")),
        "applyPatch" => list("files").map(|files| format!("edit {files}")),
        "networkAccess" => field("target")
            .filter(|target| !target.is_empty())
            .or_else(|| field("host"))
            .map(|target| format!("network access to {target}")),
        "mcpToolCall" => {
            field("toolName").map(
                |tool| match field("connectorName").or_else(|| field("server")) {
                    Some(server) => format!("{tool} on {server}"),
                    None => tool,
                },
            )
        }
        "writeStdin" => Some("write to a running command".to_owned()),
        "requestPermissions" => field("reason").or_else(|| Some("more permissions".to_owned())),
        other => Some(other.to_owned()),
    }
}

pub fn block(content: schema::ContentBlock) -> ContentBlock {
    let kind = match &content {
        schema::ContentBlock::Text(_) => ContentKind::Text,
        schema::ContentBlock::Image(_) => ContentKind::Image,
        schema::ContentBlock::Audio(_) => ContentKind::Audio,
        schema::ContentBlock::ResourceLink(_) => ContentKind::ResourceLink,
        schema::ContentBlock::Resource(_) => ContentKind::Resource,
        _ => ContentKind::Other,
    };
    let payload = serde_json::to_value(content).expect("ACP content blocks contain JSON values");
    ContentBlock { kind, payload }
}

impl TerminalExt for Terminal {
    fn host_output(&mut self, response: schema::TerminalOutputResponse) {
        self.output = response.output;
        self.truncated = response.truncated;
        self.exit = response.exit_status.map(|status| Exit {
            code: status.exit_code.map(i64::from),
            signal: status.signal,
        });
    }
}
