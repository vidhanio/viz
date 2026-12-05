//! Transcript history, search, and attachments.
//!
//! [`EntryData`] and everything it holds (prompts, transcript entries, tool
//! calls, run ends) is also the server's durable history format: each entry is
//! stored as this JSON. A change to these types must still read every stored
//! entry, through a serde default or a migration that rewrites the rows and
//! their spilled payloads.

use std::{borrow::Cow, fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{EntryId, LegacyTaskId, ThreadId, ToolCall, TranscriptEntry};

/// Content digest and presentation metadata for a named attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlobRef {
    /// Canonical lowercase SHA-256 hex digest returned by `UploadStage`.
    pub blob: crate::BlobDigest,
    /// Display name.
    pub name: String,
    /// Media type.
    pub mime: String,
}

/// Attachment capabilities of a thread's runner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct AttachmentCapabilities {
    /// The runner accepts image prompts. Files can always be sent as paths.
    pub images: bool,
}

/// Search across transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchThreads {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<u16>,
}

/// A half-open UTF-8 byte span within [`SearchHit::snippet`] that matched the
/// search query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct HighlightSpan {
    pub start: u32,
    pub end: u32,
}

/// An entry that matched a transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct SearchHit {
    pub thread: ThreadId,
    pub entry: EntryId,
    /// Matching text with control characters replaced by spaces.
    pub snippet: String,
    /// Highlighted UTF-8 byte spans within `snippet`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<HighlightSpan>,
}

/// Matches for a full-text transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct SearchHits {
    pub hits: Vec<SearchHit>,
}

/// Anchor position for [`ListEntries`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "at", rename_all = "snake_case")]
pub enum EntryAnchor {
    /// The newest entries in the thread.
    #[default]
    Latest,
    /// Entries strictly older than `entry` (exclusive).
    Before { entry: EntryId },
    /// Entries strictly newer than `entry` (exclusive).
    After { entry: EntryId },
    /// A window centered on the turn containing `entry`.
    Around { entry: EntryId },
}

/// Read an anchored page of transcript entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListEntries {
    pub thread: ThreadId,
    #[serde(flatten, default)]
    pub anchor: EntryAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

/// A page of transcript entries, in ascending id order, with cursors for older
/// (`before`) and newer (`after`) history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct EntryPage {
    pub entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<EntryId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Entry {
    pub id: EntryId,
    /// Revision of this row, incremented when a tool record is replaced.
    pub rev: u64,
    /// Full stored JSON byte size when this entry was trimmed for wire
    /// projection; retrieve the complete stored row over the content plane via
    /// `ContentRequest::GetEntry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full: Option<u64>,
    #[serde(flatten)]
    pub data: EntryData,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum EntryData {
    Prompt {
        prompt: crate::Prompt,
    },
    Transcript(TranscriptEntry),
    /// Replaces a tool record at its original transcript position.
    ToolUpdate {
        entry: EntryId,
        record: Box<ToolCall>,
    },
    Run(RunEnd),
    /// The agent continued on its own after its turn ended: the start of an
    /// unprompted run, in place of a prompt.
    Continued,
    /// The user asked the agent to continue: the start of a run whose prompt
    /// is a hidden instruction to pick up where it stopped.
    Resumed,
    /// A delegated task's outcome, delivered to the thread that delegated it.
    TaskResult {
        task: LegacyTaskId,
        /// The child's answer, or why it failed. Entries recorded before
        /// outcomes were structured carry the whole report here instead, and
        /// no [`TaskOutcome`].
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<TaskOutcome>,
    },
}

/// How a delegated task ended, and where it ran.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct TaskOutcome {
    pub title: String,
    pub environment: String,
    /// The child thread, when the task got one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<crate::ThreadId>,
    pub status: crate::RunStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct PromptAttachment {
    pub id: String,
    pub name: String,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanPriority,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PlanPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

/// Why a run's turn stopped.
///
/// Serializes as a lowercase `snake_case` string so existing SQLite
/// `entries.data` JSON rows deserialize directly, while preserving any unknown
/// harness value via [`Self::Other`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Steered,
    Error,
    Interrupted,
    Other(String),
}

impl StopReason {
    /// Returns the canonical `snake_case` wire string for this stop reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
            Self::Steered => "steered",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
            Self::Other(other) => other,
        }
    }

    /// Parses a wire string into a typed stop reason, keeping unknown strings
    /// in [`Self::Other`].
    #[must_use]
    pub fn from_wire(value: &str) -> Self {
        match value {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            "steered" => Self::Steered,
            "error" => Self::Error,
            "interrupted" => Self::Interrupted,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StopReason {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_wire(value))
    }
}

impl Serialize for StopReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for StopReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        Ok(Self::from_wire(&text))
    }
}

impl JsonSchema for StopReason {
    fn schema_name() -> Cow<'static, str> {
        "StopReason".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Why a run's turn stopped (`end_turn`, `max_tokens`, `max_turn_requests`, `refusal`, `cancelled`, `steered`, `error`, `interrupted`, or another harness-supplied value).",
            "type": "string",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunEnd {
    pub stop_reason: Option<StopReason>,
    /// The human-readable failure detail, when the run failed.
    pub error: Option<String>,
    /// The classified failure, when the run failed. Older end entries and
    /// synthetic failures may have `error` without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<RunFailure>,
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
}

/// Why a run failed, in terms a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunFailureReason {
    /// A provider-side or network failure that may succeed when tried again.
    Transient,
    /// A provider rate limit, usually with a reset time.
    RateLimited,
    /// The account's quota is exhausted; retrying now cannot help.
    QuotaExhausted,
    /// The harness needs the user to sign in or renew credentials.
    Auth,
    /// The provider or a sandbox policy refused the request.
    Policy,
    /// The prompt or the conversation no longer fits the context window.
    ContextExhausted,
    /// The harness declined the prompt as a matter of model or provider policy.
    Refused,
    /// The request was malformed or unsupported.
    Invalid,
    /// viz lost the harness or its transport before the turn settled.
    HarnessLost,
}

/// How much of a failed run may have happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunFailureCertainty {
    /// The prompt frame was never written to the harness, so nothing ran.
    NotDelivered,
    /// The harness rejected the prompt before it executed anything.
    RejectedBeforeExecution,
    /// The harness may have executed part of the prompt before failing.
    PossiblyExecuted,
    /// The turn completed, but its outcome is a failure, such as a refusal.
    Completed,
}

/// The classification of a failed run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunFailure {
    pub reason: RunFailureReason,
    pub certainty: RunFailureCertainty,
    /// When the provider said the failure clears, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
}

/// The last usage update inside a turn and the tokens reported at its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurnUsage {
    pub context: Option<crate::ContextUsage>,
    pub cost: Option<UsageCost>,
    pub tokens: Option<TurnTokens>,
}

/// The harness's cumulative session cost at the time of the usage update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UsageCost {
    pub currency: String,
    pub amount: serde_json::Number,
}

/// The harness's prompt response token account. Some harnesses report session
/// totals here, so the fields retain the values exactly as reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurnTokens {
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
}
