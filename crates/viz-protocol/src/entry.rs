//! Transcript entries, tool calls, attachments, and search hits.

use serde::{Deserialize, Serialize};

use crate::{EntryId, ThreadId, ThreadRef, TurnId, TurnOrigin, TurnOutcome, TurnSummary};

/// Maximum decoded size in bytes of one attachment (10 MiB).
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

/// Metadata referencing a stored thread attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// Content digest identifying the attachment within its thread.
    pub digest: String,
    /// Original file name.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    /// Byte length of the decoded payload.
    pub size: u64,
}

/// Attachment payload uploaded inline as base64 in JSON RPCs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInput {
    /// Original file name.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    /// Base64-encoded file contents.
    pub data_base64: String,
}

/// Downloaded attachment metadata and base64 payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentData {
    /// Content digest identifying the attachment within its thread.
    pub digest: String,
    /// Original file name.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    /// Byte length of the decoded payload.
    pub size: u64,
    /// Base64-encoded file contents.
    pub data_base64: String,
}

/// One durable transcript entry belonging to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Monotonic database sequence number ordering the transcript.
    pub seq: i64,
    /// Stable entry identifier (updated in place for tools and compactions).
    pub id: EntryId,
    /// Owning thread identifier.
    pub thread_id: ThreadId,
    /// Originating turn identifier, when associated with a turn.
    pub turn_id: Option<TurnId>,
    /// Structured entry payload.
    pub data: EntryData,
    /// Unix timestamp in milliseconds when the entry was created.
    pub created_at: i64,
}

/// Payload variants stored in a transcript [`Entry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryData {
    /// Prompt submitted to the thread.
    Prompt {
        /// Prompt text.
        text: String,
        /// Attached files.
        attachments: Vec<AttachmentRef>,
        /// Source that submitted the prompt.
        origin: TurnOrigin,
    },
    /// Assistant prose output.
    Text {
        /// Markdown text.
        text: String,
    },
    /// Assistant reasoning or thinking trace.
    Thought {
        /// Reasoning text.
        text: String,
    },
    /// Tool invocation updated in place as it runs.
    Tool(ToolCall),
    /// Error message surfaced during execution.
    Error {
        /// Error text.
        message: String,
    },
    /// Summary inserted after context compaction.
    Compaction {
        /// Compaction summary text.
        summary: String,
    },
    /// Completion summary reported back from a child subagent.
    TaskResult {
        /// Child subagent thread reference.
        child: ThreadRef,
        /// Subagent title.
        title: String,
        /// Terminal outcome of the subagent.
        status: TurnOutcome,
        /// Final answer or error summary.
        summary: String,
    },
    /// The agent's current execution plan, replaced in place as it changes.
    Plan {
        /// Plan steps in agent order.
        entries: Vec<PlanEntry>,
    },
}

/// One step of an [`EntryData::Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    /// What this step accomplishes.
    pub content: String,
    /// Relative importance of this step.
    pub priority: PlanPriority,
    /// Execution progress of this step.
    pub status: PlanStatus,
}

/// Relative importance of a [`PlanEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    /// High priority.
    High,
    /// Medium priority.
    Medium,
    /// Low priority.
    Low,
}

/// Execution progress of a [`PlanEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    /// Not started yet.
    Pending,
    /// Currently being worked on.
    InProgress,
    /// Finished.
    Completed,
}

/// Structured tool execution record inside [`EntryData::Tool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Short display title for the tool call.
    pub title: String,
    /// Semantic tool category (serialized as `tool_kind` to avoid colliding
    /// with `EntryData`'s `kind` tag).
    #[serde(rename = "tool_kind")]
    pub kind: ToolKind,
    /// Execution status of the tool call.
    pub status: ToolStatus,
    /// Shell command executed, when applicable.
    pub command: Option<String>,
    /// Primary file path touched, when applicable.
    pub path: Option<String>,
    /// Captured output text, truncated on ingest if oversized.
    pub output: Option<String>,
    /// File diff produced by an edit or write tool, when available.
    pub diff: Option<ToolDiff>,
    /// Whether `output` was truncated on ingest.
    pub truncated: bool,
}

/// Category of a [`ToolCall`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Reading files or directories.
    Read,
    /// Editing an existing file.
    Edit,
    /// Creating or overwriting a file.
    Write,
    /// Running a shell command.
    Bash,
    /// Searching files or symbols.
    Search,
    /// Fetching remote web content.
    Fetch,
    /// Planning or task management.
    Plan,
    /// Any other tool.
    Other,
}

/// Execution state of a [`ToolCall`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Tool is currently executing.
    Running,
    /// Tool finished successfully.
    Completed,
    /// Tool exited with an error.
    Failed,
}

/// Before/after text diff attached to a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDiff {
    /// Target file path.
    pub path: String,
    /// Original file contents or snippet.
    pub old_text: String,
    /// Replacement file contents or snippet.
    pub new_text: String,
}

/// Channel for an ephemeral streaming delta chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    /// Assistant prose delta.
    Text,
    /// Assistant reasoning delta.
    Thought,
    /// Streaming tool output delta.
    ToolOutput,
}

/// In-flight streamed text for one entry that is not yet committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOverlay {
    /// Entry currently being streamed.
    pub entry_id: EntryId,
    /// Output stream channel.
    pub kind: DeltaKind,
    /// Text streamed so far.
    pub text: String,
}

/// One page of transcript entries returned by `thread.entries`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryPage {
    /// Transcript entries ordered ascending by sequence number.
    pub entries: Vec<Entry>,
    /// Summaries for turns referenced by `entries`.
    pub turns: Vec<TurnSummary>,
    /// Whether additional entries exist beyond the limit in the paging
    /// direction.
    pub has_more: bool,
}

/// Cursor selecting a transcript entries page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryCursor {
    /// Latest page: the last `limit` entries.
    #[default]
    Latest,
    /// Page ending strictly before `seq` (paging backwards).
    Before {
        /// Exclusive upper sequence bound.
        seq: i64,
    },
    /// Page starting strictly after `seq` (paging forwards).
    After {
        /// Exclusive lower sequence bound.
        seq: i64,
    },
}

/// Full-text transcript search match returned by `Search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Matching thread identifier.
    pub thread_id: ThreadId,
    /// Matching entry identifier.
    pub entry_id: EntryId,
    /// Monotonic sequence number of the matching entry.
    pub entry_seq: i64,
    /// Title of the matching thread.
    pub thread_title: String,
    /// Highlighted or excerpted matching snippet.
    pub snippet: String,
    /// Unix timestamp in milliseconds when the entry was created.
    pub created_at: i64,
}
