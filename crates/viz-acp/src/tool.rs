//! Converts runner content and terminal reports, folds tool reports into a
//! call, and normalizes runner-specific tool arguments and results.

use std::{borrow::Cow, path::Path};

use agent_client_protocol::schema::MaybeUndefined;
use serde_json::Value;
use viz_protocol::{
    ContentBlock, ContentKind, EntryId, Exit, FileOperation, FileTarget, Location, Review,
    SearchMatch, Terminal, ToolCall, ToolCallStatus, ToolContent, ToolPayload,
};

use crate::schema::{
    self, Meta, ToolCallContent, ToolCallLocation, ToolCallStatus as AcpStatus, ToolCallUpdate,
    ToolKind,
};

/// 20 MiB of media expands to about 27 MiB in base64.
const TOOL_CONTENT_BYTES: usize = 28 * 1024 * 1024;
const TOOL_OUTPUT_BYTES: usize = 1024 * 1024;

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

/// One report's fields: a `tool_call_update`, streamed content, or the
/// latest state of the call's terminals.
#[derive(Debug, Default, Clone)]
pub struct ToolFields {
    title: Option<String>,
    name: Option<String>,
    kind: Option<ToolKind>,
    status: Option<AcpStatus>,
    /// Replaces the call's content.
    content: Option<Vec<ToolCallContent>>,
    /// Appends to the call's content.
    appended: Vec<ToolCallContent>,
    locations: Option<Vec<ToolCallLocation>>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    meta: Option<Meta>,
    /// Snapshots of the call's terminals.
    terminals: Vec<Terminal>,
}

impl ToolFields {
    /// The status this report sets, if it sets one.
    pub const fn status(&self) -> Option<&AcpStatus> {
        self.status.as_ref()
    }

    /// Replaces the call's terminals with these snapshots.
    pub fn set_terminals(&mut self, terminals: Vec<Terminal>) {
        self.terminals = terminals;
    }

    /// A report that appends one content item.
    pub fn appended(content: ToolCallContent) -> Self {
        Self {
            appended: vec![content],
            ..Self::default()
        }
    }

    /// Folds a later report for the same call into this one.
    pub(crate) fn merge(&mut self, later: Self) {
        if later.title.is_some() {
            self.title = later.title;
        }
        if later.name.is_some() {
            self.name = later.name;
        }
        if later.kind.is_some() {
            self.kind = later.kind;
        }
        if later.status.is_some() {
            self.status = later.status;
        }
        match later.content {
            Some(content) => {
                self.content = Some(content);
                self.appended = later.appended;
            }
            None => self.appended.extend(later.appended),
        }
        if later.locations.is_some() {
            self.locations = later.locations;
        }
        if later.raw_input.is_some() {
            self.raw_input = later.raw_input;
        }
        if later.raw_output.is_some() {
            self.raw_output = later.raw_output;
        }
        if let Some(meta) = later.meta {
            self.meta.get_or_insert_default().extend(meta);
        }
        self.terminals.extend(later.terminals);
    }
}

impl From<ToolCallUpdate> for ToolFields {
    fn from(update: ToolCallUpdate) -> Self {
        Self {
            title: defined(update.title),
            name: defined(update.name),
            kind: defined(update.kind),
            status: defined(update.status),
            // An explicit null clears the content.
            content: match update.content {
                MaybeUndefined::Value(content) => Some(content),
                MaybeUndefined::Null => Some(Vec::new()),
                MaybeUndefined::Undefined => None,
            },
            appended: Vec::new(),
            locations: defined(update.locations),
            raw_input: defined(update.raw_input),
            raw_output: defined(update.raw_output),
            meta: defined(update.meta),
            terminals: Vec::new(),
        }
    }
}

fn defined<T>(value: MaybeUndefined<T>) -> Option<T> {
    match value {
        MaybeUndefined::Value(value) => Some(value),
        MaybeUndefined::Null | MaybeUndefined::Undefined => None,
    }
}

/// A report for a call the fold no longer holds, to apply to the record the
/// caller stored.
#[derive(Debug, Clone)]
pub struct ToolPatch {
    pub id: String,
    /// Stable identity of this report batch, so replaying it is idempotent.
    pub patch_id: EntryId,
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
        Self::report(&mut call, self.fields, self.observed_at);
        call
    }

    /// Applies one report to a call the fold still holds.
    pub fn report(call: &mut ToolCall, fields: ToolFields, observed_at: i64) {
        let input_changed = input_changed(call, &fields);
        let output_changed = output_changed(call, &fields, input_changed);
        apply_fields(call, fields, observed_at);
        read_review(call);
        if input_changed {
            normalize_input(call);
        }
        if output_changed {
            normalize_output(call);
        }
    }
}

fn input_changed(call: &ToolCall, fields: &ToolFields) -> bool {
    fields.title.is_some()
        || fields.name.is_some()
        || fields.kind.is_some()
        || fields.raw_input.is_some()
        || fields.locations.is_some()
        || fields.content.as_ref().is_some_and(|content| {
            call.diffs().next().is_some()
                || content
                    .iter()
                    .any(|item| matches!(item, ToolCallContent::Diff(_)))
        })
        || fields
            .appended
            .iter()
            .any(|item| matches!(item, ToolCallContent::Diff(_)))
}

const fn output_changed(call: &ToolCall, fields: &ToolFields, input_changed: bool) -> bool {
    input_changed
        || fields.content.is_some()
        || !fields.appended.is_empty()
        || !fields.terminals.is_empty()
        || fields.raw_output.is_some()
        || (fields.status.is_some() && call.display_output.is_some())
}

fn apply_fields(call: &mut ToolCall, fields: ToolFields, observed_at: i64) {
    if let Some(title) = fields.title {
        call.title = title;
    }
    if let Some(name) = fields.name {
        call.name = Some(name);
    }
    if let Some(kind) = fields.kind {
        call.kind = kind_name(kind);
    }
    if let Some(status) = fields.status {
        set_status(call, tool_status(&status), observed_at);
    }
    call.started_at.get_or_insert(observed_at);
    if let Some(input) = fields.raw_input {
        call.raw_input = Some(input.into());
    }
    if let Some(output) = fields.raw_output {
        apply_raw_output(call, output);
    }
    if let Some(content) = fields.content {
        call.content.clear();
        append_content(call, content);
    }
    append_content(call, fields.appended);
    for terminal in fields.terminals {
        fill_terminal(call, terminal);
    }
    if let Some(meta) = fields.meta {
        call.meta.get_or_insert_default().extend(meta);
    }
    if let Some(locations) = fields.locations {
        apply_locations(call, locations);
    }
}

fn set_status(call: &mut ToolCall, status: ToolCallStatus, observed_at: i64) {
    if status == ToolCallStatus::InProgress && call.status == ToolCallStatus::Pending {
        call.started_at = Some(observed_at);
    }
    if status.is_settled() {
        call.ended_at.get_or_insert(observed_at);
    } else {
        call.ended_at = None;
    }
    call.status = status;
}

fn apply_raw_output(call: &mut ToolCall, output: Value) {
    if let Some(code) = exit_code(&output) {
        call.exit = Some(Exit {
            code: Some(code),
            signal: None,
        });
    }
    call.raw_output = Some(bound_raw_output(output).into());
}

fn append_content(call: &mut ToolCall, content: Vec<ToolCallContent>) {
    if content.is_empty() {
        return;
    }
    for item in content {
        match item {
            ToolCallContent::Diff(diff) => {
                call.content.extend(
                    crate::diff::tool_diffs(&diff)
                        .into_iter()
                        .map(ToolContent::Diff),
                );
            }
            ToolCallContent::Content(content) => call
                .content
                .push(ToolContent::Block(Box::new(block(content.content)))),
            ToolCallContent::Terminal(terminal) => {
                let id = terminal.terminal_id.0.to_string();
                ensure_terminal(call, &id);
                if !call.content.contains(&ToolContent::Terminal(id.clone())) {
                    call.content.push(ToolContent::Terminal(id));
                }
            }
            ToolCallContent::Session(session) => call.content.push(ToolContent::Session {
                session_id: session.session_id.0.to_string(),
            }),
            // Future ACP tool content kinds have no viz representation yet.
            ToolCallContent::Other(_) | _ => {}
        }
    }
    bound_content(&mut call.content);
}

/// Replaces a terminal's output and exit with its latest snapshot.
fn fill_terminal(call: &mut ToolCall, snapshot: Terminal) {
    if snapshot.exit.is_some() {
        call.exit.clone_from(&snapshot.exit);
    }
    let id = snapshot.id.clone();
    *ensure_terminal(call, &id) = snapshot;
}

/// Fills a call's terminals from `lookup` and renormalizes the call when any
/// changed.
pub fn fill_terminals(call: &mut ToolCall, lookup: impl Fn(&str) -> Option<Terminal>) {
    let snapshots: Vec<Terminal> = call
        .terminals
        .iter()
        .filter_map(|terminal| lookup(&terminal.id))
        .filter(|snapshot| !call.terminals.contains(snapshot))
        .collect();
    if snapshots.is_empty() {
        return;
    }
    for snapshot in snapshots {
        fill_terminal(call, snapshot);
    }
    normalize_output(call);
}

fn apply_locations(call: &mut ToolCall, locations: Vec<ToolCallLocation>) {
    call.locations = locations
        .into_iter()
        .map(|location| FileTarget {
            path: location.path.into_inner().to_string_lossy().into_owned(),
            location: line_range(location.line.map(std::num::NonZero::get), None),
        })
        .collect();
}

fn ensure_terminal<'a>(call: &'a mut ToolCall, id: &str) -> &'a mut Terminal {
    let index = call
        .terminals
        .iter()
        .position(|terminal| terminal.id == *id)
        .unwrap_or_else(|| {
            call.terminals.push(Terminal {
                id: id.to_owned(),
                output: String::new(),
                truncated: false,
                exit: None,
            });
            call.terminals.len() - 1
        });
    &mut call.terminals[index]
}

/// Reads the review out of the raw event codex-acp attaches.
fn read_review(call: &mut ToolCall) {
    if !call.id.starts_with(REVIEW_PREFIX) {
        return;
    }
    let event = call.raw_output.as_ref().or(call.raw_input.as_ref());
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
        call.title = format!(
            "Review: {}",
            action.chars().take(REVIEW_TITLE_LIMIT).collect::<String>()
        );
    }
    call.review = Some(review);
}

/// Normalizes runner-specific tool arguments at ingestion.
fn normalize_input(call: &mut ToolCall) {
    let arguments = Arguments::new(call);
    let name = call.name.as_deref().unwrap_or_default();
    let category = tool_category(name, call.kind.as_deref());
    let normalized = tool_payload(call, category, &arguments);
    let arguments_text = arguments
        .object()
        .and_then(|value| serde_json::to_string_pretty(value).ok())
        .map(|text| cap(&text, ARGUMENT_CHARS));
    call.payload = normalized;
    call.arguments = arguments_text;
}

fn tool_payload(call: &ToolCall, category: &str, arguments: &Arguments<'_>) -> ToolPayload {
    match category {
        "bash" | "execute" | "shell" | "terminal" => execute_payload(call, arguments),
        "read" | "read_file" => ToolPayload::Read {
            targets: targets(call, arguments),
        },
        "write" | "create" | "write_file" => edit_payload(call, arguments, FileOperation::Write),
        "edit" | "edit_file" | "apply_patch" => edit_payload(call, arguments, FileOperation::Edit),
        "delete" => edit_payload(call, arguments, FileOperation::Delete),
        "move" => edit_payload(call, arguments, FileOperation::Move),
        "search" | "grep" | "glob" | "web_search" => ToolPayload::Search {
            query: search_query(arguments),
            matches: Vec::new(),
        },
        "fetch" | "web_fetch" => ToolPayload::Fetch {
            url: fetch_url(arguments),
            matches: Vec::new(),
        },
        _ if call.diffs().next().is_some() => edit_payload(call, arguments, FileOperation::Edit),
        _ if call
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

fn execute_payload(call: &ToolCall, arguments: &Arguments<'_>) -> ToolPayload {
    let command = arguments
        .text(&COMMAND_KEYS)
        .or_else(|| arguments.parsed_text())
        .or_else(|| {
            arguments.plain.filter(|text| {
                arguments.object().is_none() && !text.trim_start().starts_with(['{', '['])
            })
        })
        .or_else(|| call.title.strip_prefix("$ "))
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

fn edit_payload(
    call: &ToolCall,
    arguments: &Arguments<'_>,
    operation: FileOperation,
) -> ToolPayload {
    ToolPayload::Edit {
        operation,
        targets: targets(call, arguments),
    }
}

fn targets(call: &ToolCall, arguments: &Arguments<'_>) -> Vec<FileTarget> {
    let path = arguments.text(&PATH_KEYS);
    let start = arguments.line(&START_KEYS);
    let offset = arguments.line(&OFFSET_KEYS);
    let end = arguments.line(&END_KEYS).or_else(|| {
        if start.is_some() {
            return None;
        }
        offset.map(|line| line.saturating_add(arguments.line_limit()))
    });
    let mut targets = call.locations.clone();
    if let Some(path) = path {
        merge_target(&mut targets, file_target(path, start.or(offset), end));
    } else if let [target] = targets.as_mut_slice() {
        target.location = line_range(
            target.location.line.or(start).or(offset),
            end.or(target.location.end_line),
        );
    }
    append_diff_targets(call, &mut targets);
    targets
}

fn append_diff_targets(call: &ToolCall, targets: &mut Vec<FileTarget>) {
    for diff in call.diffs() {
        let target = file_target(&diff.path, None, None);
        if targets.iter().all(|item| item.path != target.path) {
            targets.push(target);
        }
    }
}

/// Where a call's displayable output came from.
enum OutputSource {
    /// Text extracted from the call's structured content.
    Structured(String),
    /// Text derived from raw output, possibly as a last resort.
    Raw(String),
    /// The call has reported no output.
    Missing,
}

impl OutputSource {
    fn read(call: &ToolCall) -> Self {
        if let Some(text) = call.structured_output_text() {
            return Self::Structured(call.trim_output(&text).to_owned());
        }
        let Some(raw) = call.raw_output.as_ref() else {
            return Self::Missing;
        };
        let text = raw_text(raw, 0)
            .unwrap_or_else(|| serde_json::to_string_pretty(raw).unwrap_or_default());
        Self::Raw(call.trim_output(&text).to_owned())
    }

    fn text(&self) -> &str {
        match self {
            Self::Structured(text) | Self::Raw(text) => text,
            Self::Missing => "",
        }
    }

    const fn is_fallback(&self) -> bool {
        !matches!(self, Self::Structured(_))
    }
}

/// How a call's output should be normalized, derived from its payload.
#[derive(Clone, Copy)]
enum OutputPolicy {
    Execute,
    Search,
    Fetch,
    Read,
    Other,
}

impl OutputPolicy {
    const fn of(payload: &ToolPayload) -> Self {
        match payload {
            ToolPayload::Execute { .. } => Self::Execute,
            ToolPayload::Search { .. } => Self::Search,
            ToolPayload::Fetch { .. } => Self::Fetch,
            ToolPayload::Read { .. } => Self::Read,
            ToolPayload::Edit { .. } | ToolPayload::Mcp { .. } | ToolPayload::Other { .. } => {
                Self::Other
            }
        }
    }

    const fn is_search(self) -> bool {
        matches!(self, Self::Search | Self::Fetch)
    }

    const fn preserves_text(self) -> bool {
        matches!(self, Self::Execute | Self::Read | Self::Search)
    }

    fn keeps_head(self, head: &str) -> bool {
        if head.is_empty() || self.is_search() {
            return false;
        }
        if matches!(self, Self::Execute) && head.starts_with("Created At: ") {
            return false;
        }
        self.preserves_text() || !head.starts_with(['{', '['])
    }
}

/// Normalizes runner-specific tool results at ingestion.
pub fn normalize_output(call: &mut ToolCall) {
    let policy = OutputPolicy::of(&call.payload);
    if let Some(head) = output_head(call)
        && policy.keeps_head(head)
    {
        call.display_output = None;
        return;
    }
    let source = OutputSource::read(call);
    let envelope = if matches!(policy, OutputPolicy::Execute) {
        antigravity_output(source.text(), call.status)
    } else {
        None
    };
    let (body, exit) = envelope.unwrap_or_else(|| (source.text(), None));
    let body = readable_output(body, policy.preserves_text());
    let hits = search_matches(call, &body, policy);
    let display =
        (source.is_fallback() || body.as_ref() != source.text()).then(|| body.into_owned());
    if call.exit.is_none()
        && let Some(code) = exit
    {
        call.exit = Some(Exit {
            code: Some(i64::from(code)),
            signal: None,
        });
    }
    match &mut call.payload {
        ToolPayload::Search { matches, .. } | ToolPayload::Fetch { matches, .. } => {
            *matches = hits;
        }
        ToolPayload::Execute { .. }
        | ToolPayload::Read { .. }
        | ToolPayload::Edit { .. }
        | ToolPayload::Mcp { .. }
        | ToolPayload::Other { .. } => {}
    }
    call.display_output = display;
}

fn output_head(call: &ToolCall) -> Option<&str> {
    let block = call.content.iter().find_map(|item| match item {
        ToolContent::Block(block) if block.kind == ContentKind::Text => block
            .payload
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty()),
        ToolContent::Block(_)
        | ToolContent::Diff(_)
        | ToolContent::Terminal(_)
        | ToolContent::Session { .. } => None,
    });
    let terminal = call
        .terminals
        .iter()
        .map(|terminal| terminal.output.as_str())
        .find(|text| !text.trim().is_empty());
    block.or(terminal).map(|text| call.trim_output(text))
}

fn search_matches(call: &ToolCall, body: &str, policy: OutputPolicy) -> Vec<SearchMatch> {
    match policy {
        OutputPolicy::Search => {
            parse_search_matches(body, call.name.as_deref() == Some("web_search"))
        }
        OutputPolicy::Fetch => parse_search_matches(body, true),
        OutputPolicy::Execute | OutputPolicy::Read | OutputPolicy::Other => Vec::new(),
    }
}
fn kind_name(kind: ToolKind) -> Option<String> {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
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
const fn tool_status(status: &AcpStatus) -> ToolCallStatus {
    match status {
        AcpStatus::InProgress => ToolCallStatus::InProgress,
        AcpStatus::Completed => ToolCallStatus::Completed,
        AcpStatus::Failed => ToolCallStatus::Failed,
        // Future ACP statuses have no viz equivalent yet.
        _ => ToolCallStatus::Pending,
    }
}

/// The parsed and raw forms of one call's arguments.
struct Arguments<'a> {
    plain: Option<&'a str>,
    parsed: Option<Value>,
    raw: Option<&'a Value>,
}

impl<'a> Arguments<'a> {
    fn new(call: &'a ToolCall) -> Self {
        let raw = call.raw_input.as_deref();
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
        schema::ContentBlock::Skill(_) | schema::ContentBlock::Other(_) | _ => ContentKind::Other,
    };
    let payload = serde_json::to_value(content).expect("ACP content blocks contain JSON values");
    ContentBlock {
        kind,
        payload: payload.into(),
    }
}
