//! The stored encoding of transcript entries: `entries.data` and the spilled
//! payload blobs of entries too large to keep inline.
//!
//! These types mirror [`viz_protocol::EntryData`] and own their JSON shape,
//! so the wire encoding can change without touching stored rows. Opaque ACP
//! values (content block payloads, raw tool input and output, and harness
//! metadata) are kept as the JSON the harness sent.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use uuid::Uuid;
use viz_protocol as wire;

use crate::error::Error;

/// The stored JSON of `data`.
pub(super) fn encode(data: &wire::EntryData) -> Result<String, Error> {
    Ok(serde_json::to_string(&EntryData::from(data))?)
}

/// The entry `json` stores.
pub(super) fn decode(json: &[u8]) -> Result<wire::EntryData, Error> {
    serde_json::from_slice::<EntryData>(json)
        .map(wire::EntryData::from)
        .map_err(Error::corrupt)
}

/// The blobs `data` names: its prompt's attachments, or the agent media
/// extracted from it.
pub(super) fn blobs(data: &wire::EntryData) -> Vec<wire::BlobDigest> {
    match data {
        wire::EntryData::Prompt { prompt, .. } => prompt
            .attachments()
            .map(|attachment| attachment.id)
            .collect(),
        wire::EntryData::Transcript(entry) => match &entry.body {
            wire::Body::Media(media) => media.blob.iter().map(|blob| blob.id.clone()).collect(),
            wire::Body::Text(_)
            | wire::Body::Thought(_)
            | wire::Body::Tool(_)
            | wire::Body::Plan(_)
            | wire::Body::Compaction(_)
            | wire::Body::SessionMessage(_) => Vec::new(),
        },
        wire::EntryData::ToolUpdate { .. }
        | wire::EntryData::Run(_)
        | wire::EntryData::Continued
        | wire::EntryData::Resumed
        | wire::EntryData::TaskResult { .. } => Vec::new(),
    }
}

/// Declares a stored enum of unit variants mirroring the wire enum of the same
/// name, with conversions both ways.
macro_rules! unit_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum $name {
            $($variant),+
        }

        impl From<wire::$name> for $name {
            fn from(value: wire::$name) -> Self {
                match value {
                    $(wire::$name::$variant => Self::$variant),+
                }
            }
        }

        impl From<$name> for wire::$name {
            fn from(value: $name) -> Self {
                match value {
                    $($name::$variant => Self::$variant),+
                }
            }
        }
    };
}

unit_enum!(ContentKind {
    Text,
    Image,
    Audio,
    ResourceLink,
    Resource,
    Other,
});
unit_enum!(TextKind { Text, Thought });
unit_enum!(ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
});
unit_enum!(FileOperation {
    Write,
    Edit,
    Delete,
    Move,
});
unit_enum!(PlanPriority { High, Medium, Low });
unit_enum!(PlanStatus {
    Pending,
    InProgress,
    Completed,
});
unit_enum!(CompactionStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
});
unit_enum!(RunFailureReason {
    Transient,
    RateLimited,
    QuotaExhausted,
    Auth,
    Policy,
    ContextExhausted,
    Refused,
    Invalid,
    HarnessLost,
});
unit_enum!(RunFailureCertainty {
    NotDelivered,
    RejectedBeforeExecution,
    PossiblyExecuted,
    Completed,
});
unit_enum!(RunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
});

/// What sent a stored prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PromptCause {
    User,
    Reminder { reminder: Uuid },
    Schedule { name: String, at: jiff::Timestamp },
}

impl From<&wire::PromptCause> for PromptCause {
    fn from(cause: &wire::PromptCause) -> Self {
        match cause {
            wire::PromptCause::User => Self::User,
            wire::PromptCause::Reminder { reminder } => Self::Reminder {
                reminder: reminder.as_uuid(),
            },
            wire::PromptCause::Schedule { name, at } => Self::Schedule {
                name: name.clone(),
                at: *at,
            },
        }
    }
}

impl From<PromptCause> for wire::PromptCause {
    fn from(cause: PromptCause) -> Self {
        match cause {
            PromptCause::User => Self::User,
            PromptCause::Reminder { reminder } => Self::Reminder {
                reminder: wire::ReminderId::from_uuid(reminder),
            },
            PromptCause::Schedule { name, at } => Self::Schedule { name, at },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryData {
    Prompt {
        prompt: Prompt,
        cause: PromptCause,
    },
    Transcript(TranscriptEntry),
    ToolUpdate {
        entry: Uuid,
        record: Box<ToolCall>,
    },
    Run(RunEnd),
    Continued,
    Resumed,
    TaskResult {
        thread: Uuid,
        text: String,
        outcome: Option<TaskOutcome>,
    },
}

impl From<&wire::EntryData> for EntryData {
    fn from(data: &wire::EntryData) -> Self {
        match data {
            wire::EntryData::Prompt { prompt, cause } => Self::Prompt {
                prompt: prompt.into(),
                cause: cause.into(),
            },
            wire::EntryData::Transcript(entry) => Self::Transcript(entry.into()),
            wire::EntryData::ToolUpdate { entry, record } => Self::ToolUpdate {
                entry: entry.as_uuid(),
                record: Box::new(record.as_ref().into()),
            },
            wire::EntryData::Run(end) => Self::Run(end.into()),
            wire::EntryData::Continued => Self::Continued,
            wire::EntryData::Resumed => Self::Resumed,
            wire::EntryData::TaskResult {
                thread,
                text,
                outcome,
            } => Self::TaskResult {
                thread: thread.as_uuid(),
                text: text.clone(),
                outcome: outcome.as_ref().map(TaskOutcome::from),
            },
        }
    }
}

impl From<EntryData> for wire::EntryData {
    fn from(data: EntryData) -> Self {
        match data {
            EntryData::Prompt { prompt, cause } => Self::Prompt {
                prompt: prompt.into(),
                cause: cause.into(),
            },
            EntryData::Transcript(entry) => Self::Transcript(entry.into()),
            EntryData::ToolUpdate { entry, record } => Self::ToolUpdate {
                entry: wire::EntryId::from_uuid(entry),
                record: Box::new((*record).into()),
            },
            EntryData::Run(end) => Self::Run(end.into()),
            EntryData::Continued => Self::Continued,
            EntryData::Resumed => Self::Resumed,
            EntryData::TaskResult {
                thread,
                text,
                outcome,
            } => Self::TaskResult {
                thread: wire::ThreadId::from_uuid(thread),
                text,
                outcome: outcome.map(wire::TaskOutcome::from),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Prompt {
    text: String,
    refs: Vec<PromptRef>,
}

impl From<&wire::Prompt> for Prompt {
    fn from(prompt: &wire::Prompt) -> Self {
        Self {
            text: prompt.text.clone(),
            refs: prompt.refs.iter().map(PromptRef::from).collect(),
        }
    }
}

impl From<Prompt> for wire::Prompt {
    fn from(prompt: Prompt) -> Self {
        Self {
            text: prompt.text,
            refs: prompt.refs.into_iter().map(wire::PromptRef::from).collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PromptRef {
    File {
        path: String,
        directory: bool,
    },
    Attachment {
        blob: wire::BlobDigest,
        name: String,
        mime: String,
    },
    Link {
        uri: String,
        name: String,
        title: Option<String>,
    },
    Thread {
        thread: Uuid,
    },
    Environment {
        name: String,
    },
    Model {
        harness: Option<String>,
        model: String,
        thinking: Option<String>,
    },
}

impl From<&wire::PromptRef> for PromptRef {
    fn from(target: &wire::PromptRef) -> Self {
        match target.clone() {
            wire::PromptRef::File { path, directory } => Self::File { path, directory },
            wire::PromptRef::Attachment { id, name, mime } => Self::Attachment {
                blob: id,
                name,
                mime,
            },
            wire::PromptRef::Link { uri, name, title } => Self::Link { uri, name, title },
            wire::PromptRef::Thread { thread } => Self::Thread {
                thread: thread.as_uuid(),
            },
            wire::PromptRef::Environment { name } => Self::Environment { name },
            wire::PromptRef::Model {
                harness,
                model,
                thinking,
            } => Self::Model {
                harness,
                model,
                thinking,
            },
        }
    }
}

impl From<PromptRef> for wire::PromptRef {
    fn from(target: PromptRef) -> Self {
        match target {
            PromptRef::File { path, directory } => Self::File { path, directory },
            PromptRef::Attachment { blob, name, mime } => Self::Attachment {
                id: blob,
                name,
                mime,
            },
            PromptRef::Link { uri, name, title } => Self::Link { uri, name, title },
            PromptRef::Thread { thread } => Self::Thread {
                thread: wire::ThreadId::from_uuid(thread),
            },
            PromptRef::Environment { name } => Self::Environment { name },
            PromptRef::Model {
                harness,
                model,
                thinking,
            } => Self::Model {
                harness,
                model,
                thinking,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TranscriptEntry {
    key: String,
    order: u64,
    body: Body,
}

impl From<&wire::TranscriptEntry> for TranscriptEntry {
    fn from(entry: &wire::TranscriptEntry) -> Self {
        Self {
            key: entry.key.clone(),
            order: entry.order,
            body: (&entry.body).into(),
        }
    }
}

impl From<TranscriptEntry> for wire::TranscriptEntry {
    fn from(entry: TranscriptEntry) -> Self {
        Self {
            key: entry.key,
            order: entry.order,
            body: entry.body.into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Body {
    Text(Segment),
    Thought(Segment),
    Media(Box<Media>),
    Tool(Box<ToolCall>),
    Plan(Plan),
    Compaction(Compaction),
    SessionMessage(SessionMessageRecord),
}

impl From<&wire::Body> for Body {
    fn from(body: &wire::Body) -> Self {
        match body {
            wire::Body::Text(segment) => Self::Text(segment.into()),
            wire::Body::Thought(segment) => Self::Thought(segment.into()),
            wire::Body::Media(media) => Self::Media(Box::new(media.as_ref().into())),
            wire::Body::Tool(call) => Self::Tool(Box::new(call.as_ref().into())),
            wire::Body::Plan(plan) => Self::Plan(plan.into()),
            wire::Body::Compaction(compaction) => Self::Compaction(compaction.into()),
            wire::Body::SessionMessage(message) => Self::SessionMessage(message.into()),
        }
    }
}

impl From<Body> for wire::Body {
    fn from(body: Body) -> Self {
        match body {
            Body::Text(segment) => Self::Text(segment.into()),
            Body::Thought(segment) => Self::Thought(segment.into()),
            Body::Media(media) => Self::Media(Box::new((*media).into())),
            Body::Tool(call) => Self::Tool(Box::new((*call).into())),
            Body::Plan(plan) => Self::Plan(plan.into()),
            Body::Compaction(compaction) => Self::Compaction(compaction.into()),
            Body::SessionMessage(message) => Self::SessionMessage(message.into()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SessionMessageRecord {
    id: String,
    sender_session_id: Option<String>,
    recipient_session_id: Option<String>,
    text: String,
}

impl From<&wire::SessionMessageRecord> for SessionMessageRecord {
    fn from(message: &wire::SessionMessageRecord) -> Self {
        Self {
            id: message.id.clone(),
            sender_session_id: message.sender_session_id.clone(),
            recipient_session_id: message.recipient_session_id.clone(),
            text: message.text.clone(),
        }
    }
}

impl From<SessionMessageRecord> for wire::SessionMessageRecord {
    fn from(message: SessionMessageRecord) -> Self {
        Self {
            id: message.id,
            sender_session_id: message.sender_session_id,
            recipient_session_id: message.recipient_session_id,
            text: message.text,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Segment {
    text: String,
    message: String,
    started_at: Option<i64>,
    ended_at: Option<i64>,
}

impl From<&wire::Segment> for Segment {
    fn from(segment: &wire::Segment) -> Self {
        Self {
            text: segment.text.clone(),
            message: segment.message.clone(),
            started_at: segment.started_at,
            ended_at: segment.ended_at,
        }
    }
}

impl From<Segment> for wire::Segment {
    fn from(segment: Segment) -> Self {
        Self {
            text: segment.text,
            message: segment.message,
            started_at: segment.started_at,
            ended_at: segment.ended_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Media {
    block: ContentBlock,
    blob: Option<MediaBlob>,
    source: TextKind,
    at: i64,
}

impl From<&wire::Media> for Media {
    fn from(media: &wire::Media) -> Self {
        Self {
            block: (&media.block).into(),
            blob: media.blob.as_ref().map(|blob| MediaBlob {
                id: blob.id.clone(),
                mime: blob.mime.clone(),
                size: blob.size,
            }),
            source: media.source.into(),
            at: media.at,
        }
    }
}

impl From<Media> for wire::Media {
    fn from(media: Media) -> Self {
        Self {
            block: media.block.into(),
            blob: media.blob.map(|blob| wire::MediaBlob {
                id: blob.id,
                mime: blob.mime,
                size: blob.size,
            }),
            source: media.source.into(),
            at: media.at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct MediaBlob {
    id: wire::BlobDigest,
    mime: String,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ContentBlock {
    kind: ContentKind,
    /// The ACP block as the harness sent it.
    payload: Value,
}

impl From<&wire::ContentBlock> for ContentBlock {
    fn from(block: &wire::ContentBlock) -> Self {
        Self {
            kind: block.kind.into(),
            payload: block.payload.0.clone(),
        }
    }
}

impl From<ContentBlock> for wire::ContentBlock {
    fn from(block: ContentBlock) -> Self {
        Self {
            kind: block.kind.into(),
            payload: block.payload.into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ToolCall {
    payload: ToolPayload,
    id: String,
    title: String,
    name: Option<String>,
    kind: Option<String>,
    status: ToolCallStatus,
    locations: Vec<FileTarget>,
    arguments: Option<String>,
    display_output: Option<String>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    content: Vec<ToolContent>,
    terminals: Vec<Terminal>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    exit: Option<Exit>,
    review: Option<Review>,
    meta: Option<Map<String, Value>>,
}

impl From<&wire::ToolCall> for ToolCall {
    fn from(call: &wire::ToolCall) -> Self {
        Self {
            payload: (&call.payload).into(),
            id: call.id.clone(),
            title: call.title.clone(),
            name: call.name.clone(),
            kind: call.kind.clone(),
            status: call.status.into(),
            locations: call.locations.iter().map(FileTarget::from).collect(),
            arguments: call.arguments.clone(),
            display_output: call.display_output.clone(),
            raw_input: call.raw_input.as_deref().cloned(),
            raw_output: call.raw_output.as_deref().cloned(),
            content: call.content.iter().map(ToolContent::from).collect(),
            terminals: call.terminals.iter().map(Terminal::from).collect(),
            started_at: call.started_at,
            ended_at: call.ended_at,
            exit: call.exit.as_ref().map(Exit::from),
            review: call.review.as_ref().map(Review::from),
            meta: call.meta.as_deref().cloned(),
        }
    }
}

impl From<ToolCall> for wire::ToolCall {
    fn from(call: ToolCall) -> Self {
        Self {
            payload: call.payload.into(),
            id: call.id,
            title: call.title,
            name: call.name,
            kind: call.kind,
            status: call.status.into(),
            locations: call
                .locations
                .into_iter()
                .map(wire::FileTarget::from)
                .collect(),
            arguments: call.arguments,
            display_output: call.display_output,
            raw_input: call.raw_input.map(wire::Json),
            raw_output: call.raw_output.map(wire::Json),
            content: call
                .content
                .into_iter()
                .map(wire::ToolContent::from)
                .collect(),
            terminals: call
                .terminals
                .into_iter()
                .map(wire::Terminal::from)
                .collect(),
            started_at: call.started_at,
            ended_at: call.ended_at,
            exit: call.exit.map(wire::Exit::from),
            review: call.review.map(wire::Review::from),
            meta: call.meta.map(wire::Json),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FileTarget {
    path: String,
    line: Option<u32>,
    end_line: Option<u32>,
}

impl From<&wire::FileTarget> for FileTarget {
    fn from(target: &wire::FileTarget) -> Self {
        Self {
            path: target.path.clone(),
            line: target.location.line,
            end_line: target.location.end_line,
        }
    }
}

impl From<FileTarget> for wire::FileTarget {
    fn from(target: FileTarget) -> Self {
        Self {
            path: target.path,
            location: wire::Location {
                line: target.line,
                end_line: target.end_line,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolPayload {
    Execute {
        command: Option<String>,
        timeout_ms: Option<u64>,
    },
    Read {
        targets: Vec<FileTarget>,
    },
    Edit {
        operation: FileOperation,
        targets: Vec<FileTarget>,
    },
    Search {
        query: Option<String>,
        matches: Vec<SearchMatch>,
    },
    Fetch {
        url: Option<String>,
        matches: Vec<SearchMatch>,
    },
    Mcp {
        summary: Option<String>,
    },
    Other {
        summary: Option<String>,
    },
}

impl From<&wire::ToolPayload> for ToolPayload {
    fn from(payload: &wire::ToolPayload) -> Self {
        let targets = |targets: &[wire::FileTarget]| targets.iter().map(FileTarget::from).collect();
        let matches =
            |matches: &[wire::SearchMatch]| matches.iter().map(SearchMatch::from).collect();
        match payload {
            wire::ToolPayload::Execute {
                command,
                timeout_ms,
            } => Self::Execute {
                command: command.clone(),
                timeout_ms: *timeout_ms,
            },
            wire::ToolPayload::Read { targets: read } => Self::Read {
                targets: targets(read),
            },
            wire::ToolPayload::Edit {
                operation,
                targets: edited,
            } => Self::Edit {
                operation: (*operation).into(),
                targets: targets(edited),
            },
            wire::ToolPayload::Search {
                query,
                matches: found,
            } => Self::Search {
                query: query.clone(),
                matches: matches(found),
            },
            wire::ToolPayload::Fetch {
                url,
                matches: found,
            } => Self::Fetch {
                url: url.clone(),
                matches: matches(found),
            },
            wire::ToolPayload::Mcp { summary } => Self::Mcp {
                summary: summary.clone(),
            },
            wire::ToolPayload::Other { summary } => Self::Other {
                summary: summary.clone(),
            },
        }
    }
}

impl From<ToolPayload> for wire::ToolPayload {
    fn from(payload: ToolPayload) -> Self {
        let targets =
            |targets: Vec<FileTarget>| targets.into_iter().map(wire::FileTarget::from).collect();
        let matches =
            |matches: Vec<SearchMatch>| matches.into_iter().map(wire::SearchMatch::from).collect();
        match payload {
            ToolPayload::Execute {
                command,
                timeout_ms,
            } => Self::Execute {
                command,
                timeout_ms,
            },
            ToolPayload::Read { targets: read } => Self::Read {
                targets: targets(read),
            },
            ToolPayload::Edit {
                operation,
                targets: edited,
            } => Self::Edit {
                operation: operation.into(),
                targets: targets(edited),
            },
            ToolPayload::Search {
                query,
                matches: found,
            } => Self::Search {
                query,
                matches: matches(found),
            },
            ToolPayload::Fetch {
                url,
                matches: found,
            } => Self::Fetch {
                url,
                matches: matches(found),
            },
            ToolPayload::Mcp { summary } => Self::Mcp { summary },
            ToolPayload::Other { summary } => Self::Other { summary },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SearchMatch {
    File { target: FileTarget, snippet: String },
    Web { url: String, snippet: String },
}

impl From<&wire::SearchMatch> for SearchMatch {
    fn from(found: &wire::SearchMatch) -> Self {
        match found {
            wire::SearchMatch::File { target, snippet } => Self::File {
                target: target.into(),
                snippet: snippet.clone(),
            },
            wire::SearchMatch::Web { url, snippet } => Self::Web {
                url: url.clone(),
                snippet: snippet.clone(),
            },
        }
    }
}

impl From<SearchMatch> for wire::SearchMatch {
    fn from(found: SearchMatch) -> Self {
        match found {
            SearchMatch::File { target, snippet } => Self::File {
                target: target.into(),
                snippet,
            },
            SearchMatch::Web { url, snippet } => Self::Web { url, snippet },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolContent {
    Block(Box<ContentBlock>),
    Diff(ToolDiff),
    Terminal(String),
    Session { session_id: String },
}

impl From<&wire::ToolContent> for ToolContent {
    fn from(content: &wire::ToolContent) -> Self {
        match content {
            wire::ToolContent::Block(block) => Self::Block(Box::new(block.as_ref().into())),
            wire::ToolContent::Diff(diff) => Self::Diff(ToolDiff {
                path: diff.path.clone(),
                change: diff.change.clone(),
                old_text: diff.old_text.clone(),
                new_text: diff.new_text.clone(),
                skip: diff.skip,
                added: diff.added,
                removed: diff.removed,
            }),
            wire::ToolContent::Terminal(id) => Self::Terminal(id.clone()),
            wire::ToolContent::Session { session_id } => Self::Session {
                session_id: session_id.clone(),
            },
        }
    }
}

impl From<ToolContent> for wire::ToolContent {
    fn from(content: ToolContent) -> Self {
        match content {
            ToolContent::Block(block) => Self::Block(Box::new((*block).into())),
            ToolContent::Diff(diff) => Self::Diff(wire::ToolDiff {
                path: diff.path,
                change: diff.change,
                old_text: diff.old_text,
                new_text: diff.new_text,
                skip: diff.skip,
                added: diff.added,
                removed: diff.removed,
            }),
            ToolContent::Terminal(id) => Self::Terminal(id),
            ToolContent::Session { session_id } => Self::Session { session_id },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ToolDiff {
    path: String,
    change: wire::FileChange,
    old_text: Option<String>,
    new_text: String,
    skip: u32,
    added: u32,
    removed: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct Terminal {
    id: String,
    output: String,
    truncated: bool,
    exit: Option<Exit>,
}

impl From<&wire::Terminal> for Terminal {
    fn from(terminal: &wire::Terminal) -> Self {
        Self {
            id: terminal.id.clone(),
            output: terminal.output.clone(),
            truncated: terminal.truncated,
            exit: terminal.exit.as_ref().map(Exit::from),
        }
    }
}

impl From<Terminal> for wire::Terminal {
    fn from(terminal: Terminal) -> Self {
        Self {
            id: terminal.id,
            output: terminal.output,
            truncated: terminal.truncated,
            exit: terminal.exit.map(wire::Exit::from),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Exit {
    code: Option<i64>,
    signal: Option<String>,
}

impl From<&wire::Exit> for Exit {
    fn from(exit: &wire::Exit) -> Self {
        Self {
            code: exit.code,
            signal: exit.signal.clone(),
        }
    }
}

impl From<Exit> for wire::Exit {
    fn from(exit: Exit) -> Self {
        Self {
            code: exit.code,
            signal: exit.signal,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Review {
    target: Option<String>,
    action: Option<String>,
    verdict: Option<String>,
    risk: Option<String>,
    authorization: Option<String>,
    rationale: Option<String>,
}

impl From<&wire::Review> for Review {
    fn from(review: &wire::Review) -> Self {
        let wire::Review {
            target,
            action,
            verdict,
            risk,
            authorization,
            rationale,
        } = review.clone();
        Self {
            target,
            action,
            verdict,
            risk,
            authorization,
            rationale,
        }
    }
}

impl From<Review> for wire::Review {
    fn from(review: Review) -> Self {
        Self {
            target: review.target,
            action: review.action,
            verdict: review.verdict,
            risk: review.risk,
            authorization: review.authorization,
            rationale: review.rationale,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    id: Option<String>,
    at: Option<i64>,
    content: PlanContent,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanContent {
    Items { entries: Vec<PlanEntry> },
    Markdown { text: String, path: Option<String> },
    Removed,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlanEntry {
    content: String,
    priority: PlanPriority,
    status: PlanStatus,
}

impl From<&wire::Plan> for Plan {
    fn from(plan: &wire::Plan) -> Self {
        Self {
            id: plan.id.clone(),
            at: plan.at,
            content: match &plan.content {
                wire::PlanContent::Items { entries } => PlanContent::Items {
                    entries: entries
                        .iter()
                        .map(|entry| PlanEntry {
                            content: entry.content.clone(),
                            priority: entry.priority.into(),
                            status: entry.status.into(),
                        })
                        .collect(),
                },
                wire::PlanContent::Markdown { text, path } => PlanContent::Markdown {
                    text: text.clone(),
                    path: path.clone(),
                },
                wire::PlanContent::Removed => PlanContent::Removed,
            },
        }
    }
}

impl From<Plan> for wire::Plan {
    fn from(plan: Plan) -> Self {
        Self {
            id: plan.id,
            at: plan.at,
            content: match plan.content {
                PlanContent::Items { entries } => wire::PlanContent::Items {
                    entries: entries
                        .into_iter()
                        .map(|entry| wire::PlanEntry {
                            content: entry.content,
                            priority: entry.priority.into(),
                            status: entry.status.into(),
                        })
                        .collect(),
                },
                PlanContent::Markdown { text, path } => wire::PlanContent::Markdown { text, path },
                PlanContent::Removed => wire::PlanContent::Removed,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Compaction {
    id: String,
    status: CompactionStatus,
    summary: String,
    error: Option<String>,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
    started_at: i64,
    ended_at: i64,
}

impl From<&wire::Compaction> for Compaction {
    fn from(compaction: &wire::Compaction) -> Self {
        Self {
            id: compaction.id.clone(),
            status: compaction.status.into(),
            summary: compaction.summary.clone(),
            error: compaction.error.clone(),
            tokens_before: compaction.tokens_before,
            tokens_after: compaction.tokens_after,
            started_at: compaction.started_at,
            ended_at: compaction.ended_at,
        }
    }
}

impl From<Compaction> for wire::Compaction {
    fn from(compaction: Compaction) -> Self {
        Self {
            id: compaction.id,
            status: compaction.status.into(),
            summary: compaction.summary,
            error: compaction.error,
            tokens_before: compaction.tokens_before,
            tokens_after: compaction.tokens_after,
            started_at: compaction.started_at,
            ended_at: compaction.ended_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct RunEnd {
    stop_reason: Option<StopReason>,
    error: Option<String>,
    failure: Option<RunFailure>,
    answer: Option<String>,
    usage: Option<TurnUsage>,
}

impl From<&wire::RunEnd> for RunEnd {
    fn from(end: &wire::RunEnd) -> Self {
        Self {
            stop_reason: end.stop_reason.as_ref().map(StopReason::from),
            error: end.error.clone(),
            failure: end.failure.as_ref().map(|failure| RunFailure {
                reason: failure.reason.into(),
                certainty: failure.certainty.into(),
                retry_at: failure.retry_at,
            }),
            answer: end.answer.clone(),
            usage: end.usage.as_ref().map(TurnUsage::from),
        }
    }
}

impl From<RunEnd> for wire::RunEnd {
    fn from(end: RunEnd) -> Self {
        Self {
            stop_reason: end.stop_reason.map(wire::StopReason::from),
            error: end.error,
            failure: end.failure.map(|failure| wire::RunFailure {
                reason: failure.reason.into(),
                certainty: failure.certainty.into(),
                retry_at: failure.retry_at,
            }),
            answer: end.answer,
            usage: end.usage.map(wire::TurnUsage::from),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Steered,
    Error,
    Interrupted,
    /// A reason the harness named that viz does not know.
    Other(String),
}

impl From<&wire::StopReason> for StopReason {
    fn from(reason: &wire::StopReason) -> Self {
        match reason {
            wire::StopReason::EndTurn => Self::EndTurn,
            wire::StopReason::MaxTokens => Self::MaxTokens,
            wire::StopReason::MaxTurnRequests => Self::MaxTurnRequests,
            wire::StopReason::Refusal => Self::Refusal,
            wire::StopReason::Cancelled => Self::Cancelled,
            wire::StopReason::Steered => Self::Steered,
            wire::StopReason::Error => Self::Error,
            wire::StopReason::Interrupted => Self::Interrupted,
            wire::StopReason::Other(other) => Self::Other(other.clone()),
        }
    }
}

impl From<StopReason> for wire::StopReason {
    fn from(reason: StopReason) -> Self {
        match reason {
            StopReason::EndTurn => Self::EndTurn,
            StopReason::MaxTokens => Self::MaxTokens,
            StopReason::MaxTurnRequests => Self::MaxTurnRequests,
            StopReason::Refusal => Self::Refusal,
            StopReason::Cancelled => Self::Cancelled,
            StopReason::Steered => Self::Steered,
            StopReason::Error => Self::Error,
            StopReason::Interrupted => Self::Interrupted,
            StopReason::Other(other) => Self::Other(other),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct RunFailure {
    reason: RunFailureReason,
    certainty: RunFailureCertainty,
    retry_at: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TurnUsage {
    context: Option<ContextUsage>,
    cost: Option<UsageCost>,
    tokens: Option<TurnTokens>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ContextUsage {
    used: u64,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct UsageCost {
    currency: String,
    amount: Number,
}

#[derive(Debug, Serialize, Deserialize)]
struct TurnTokens {
    #[serde(rename = "total_tokens")]
    total: u64,
    #[serde(rename = "input_tokens")]
    input: u64,
    #[serde(rename = "output_tokens")]
    output: u64,
    #[serde(rename = "thought_tokens")]
    thought: Option<u64>,
    #[serde(rename = "cached_read_tokens")]
    cached_read: Option<u64>,
    #[serde(rename = "cached_write_tokens")]
    cached_write: Option<u64>,
}

impl From<&wire::TurnUsage> for TurnUsage {
    fn from(usage: &wire::TurnUsage) -> Self {
        Self {
            context: usage.context.map(|context| ContextUsage {
                used: context.used,
                size: context.size,
            }),
            cost: usage.cost.as_ref().map(|cost| UsageCost {
                currency: cost.currency.clone(),
                amount: cost.amount.0.clone(),
            }),
            tokens: usage.tokens.as_ref().map(|tokens| TurnTokens {
                total: tokens.total_tokens,
                input: tokens.input_tokens,
                output: tokens.output_tokens,
                thought: tokens.thought_tokens,
                cached_read: tokens.cached_read_tokens,
                cached_write: tokens.cached_write_tokens,
            }),
        }
    }
}

impl From<TurnUsage> for wire::TurnUsage {
    fn from(usage: TurnUsage) -> Self {
        Self {
            context: usage.context.map(|context| wire::ContextUsage {
                used: context.used,
                size: context.size,
            }),
            cost: usage.cost.map(|cost| wire::UsageCost {
                currency: cost.currency,
                amount: cost.amount.into(),
            }),
            tokens: usage.tokens.map(|tokens| wire::TurnTokens {
                total_tokens: tokens.total,
                input_tokens: tokens.input,
                output_tokens: tokens.output,
                thought_tokens: tokens.thought,
                cached_read_tokens: tokens.cached_read,
                cached_write_tokens: tokens.cached_write,
            }),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TaskOutcome {
    title: String,
    environment: String,
    thread: Option<Uuid>,
    status: RunStatus,
}

impl From<&wire::TaskOutcome> for TaskOutcome {
    fn from(outcome: &wire::TaskOutcome) -> Self {
        Self {
            title: outcome.title.clone(),
            environment: outcome.environment.clone(),
            thread: outcome.thread.map(wire::ThreadId::as_uuid),
            status: outcome.status.into(),
        }
    }
}

impl From<TaskOutcome> for wire::TaskOutcome {
    fn from(outcome: TaskOutcome) -> Self {
        Self {
            title: outcome.title,
            environment: outcome.environment,
            thread: outcome.thread.map(wire::ThreadId::from_uuid),
            status: outcome.status.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Number, json};
    use viz_protocol as wire;

    use super::*;

    fn sample_tool() -> wire::ToolCall {
        let mut meta = Map::new();
        meta.insert("k".to_owned(), json!(["a", 1, true]));
        let mut tool = wire::ToolCall::new("tool-1".to_owned());
        tool.title = "Run checks".to_owned();
        tool.name = Some("bash".to_owned());
        tool.status = wire::ToolCallStatus::Completed;
        tool.raw_input = Some(wire::Json(json!({"cmd": "cargo test"})));
        tool.raw_output = Some(wire::Json(json!({"ok": true})));
        tool.meta = Some(wire::Json(meta));
        tool.content = vec![
            wire::ToolContent::Block(Box::new(wire::ContentBlock {
                kind: wire::ContentKind::Text,
                payload: wire::Json(json!({"type": "text", "text": "done"})),
            })),
            wire::ToolContent::Session {
                session_id: "child-1".to_owned(),
            },
        ];
        tool
    }

    fn sample_run_end() -> wire::RunEnd {
        wire::RunEnd {
            stop_reason: Some(wire::StopReason::EndTurn),
            answer: Some("ok".to_owned()),
            error: None,
            usage: Some(wire::TurnUsage {
                context: Some(wire::ContextUsage {
                    used: 120,
                    size: 1000,
                }),
                cost: Some(wire::UsageCost {
                    currency: "USD".to_owned(),
                    amount: wire::Json(Number::from(3)),
                }),
                tokens: Some(wire::TurnTokens {
                    total_tokens: 15,
                    input_tokens: 10,
                    output_tokens: 5,
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
            }),
            failure: None,
        }
    }

    /// One of every kind of entry.
    fn sample_entries() -> Vec<wire::EntryData> {
        let mut prompt = wire::Prompt::new("hi");
        prompt.append_reference(
            "a.rs",
            wire::PromptRef::File {
                path: "a.rs".to_owned(),
                directory: false,
            },
        );

        vec![
            wire::EntryData::Prompt {
                prompt,
                cause: wire::PromptCause::Reminder {
                    reminder: wire::ReminderId::new(),
                },
            },
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k1".to_owned(),
                order: 3,
                body: wire::Body::Tool(Box::new(sample_tool())),
            }),
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k2".to_owned(),
                order: 4,
                body: wire::Body::Plan(wire::Plan {
                    id: Some("plan-1".to_owned()),
                    at: Some(42),
                    content: wire::PlanContent::Removed,
                }),
            }),
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k3".to_owned(),
                order: 5,
                body: wire::Body::SessionMessage(wire::SessionMessageRecord {
                    id: "msg-1".to_owned(),
                    sender_session_id: Some("parent".to_owned()),
                    recipient_session_id: Some("child-1".to_owned()),
                    text: "Check the logs".to_owned(),
                }),
            }),
            wire::EntryData::Run(sample_run_end()),
            wire::EntryData::Continued,
            wire::EntryData::Resumed,
            wire::EntryData::TaskResult {
                thread: wire::ThreadId::from_u128(9),
                text: "done".to_owned(),
                outcome: Some(wire::TaskOutcome {
                    title: "child".to_owned(),
                    environment: "local".to_owned(),
                    thread: Some(wire::ThreadId::from_u128(9)),
                    status: wire::RunStatus::Completed,
                }),
            },
        ]
    }

    #[test]
    fn entry_data_round_trips_through_stored_json_and_postcard() {
        for sample in sample_entries() {
            let stored = encode(&sample).expect("encode stored entry");
            let from_sql = decode(stored.as_bytes()).expect("decode stored entry");
            assert_eq!(from_sql, sample);

            let wire_bytes = wire::encode(&from_sql).expect("encode postcard entry");
            let from_wire: wire::EntryData =
                wire::decode(&wire_bytes).expect("decode postcard entry");
            assert_eq!(from_wire, sample);
        }
    }
}
