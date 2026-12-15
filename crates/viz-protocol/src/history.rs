//! Transcript history, search, and attachments.

use std::{borrow::Cow, fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{EntryId, ThreadId, TranscriptEntry};

/// Content digest and presentation metadata for a named attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    /// Canonical lowercase SHA-256 hex digest returned by [`crate::PutBlob`].
    pub blob: crate::BlobDigest,
    /// Display name.
    pub name: String,
    /// Media type.
    pub mime: String,
}

/// Attachment capabilities of a thread's runner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct AttachmentCapabilities {
    /// The runner accepts image prompts. Files can always be sent as paths.
    pub images: bool,
    /// The runner accepts audio prompts.
    pub audio: bool,
}

/// Search across transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchThreads {
    pub query: String,
    pub limit: Option<u16>,
}

/// A half-open UTF-8 byte span within [`SearchHit::snippet`] that matched the
/// search query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct HighlightSpan {
    pub start: u32,
    pub end: u32,
}

/// An entry that matched a transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchHit {
    pub thread: ThreadId,
    pub entry: EntryId,
    /// Matching text with control characters replaced by spaces.
    pub snippet: String,
    /// Highlighted UTF-8 byte spans within `snippet`.
    pub highlights: Vec<HighlightSpan>,
}

/// Matches for a full-text transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchHits {
    pub hits: Vec<SearchHit>,
}

/// Anchor position for [`ListEntries`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntries {
    pub thread: ThreadId,
    pub anchor: EntryAnchor,
    pub limit: Option<u16>,
}

/// A page of transcript entries, in ascending commit-sequence order, with
/// cursors for older (`before`) and newer (`after`) history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EntryPage {
    pub entries: Vec<Entry>,
    pub before: Option<EntryId>,
    pub after: Option<EntryId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EntryReaction {
    pub author: ReactionAuthor,
    pub emoji: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactionAuthor {
    Owner,
    Bot,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Entry {
    pub id: EntryId,
    /// Strictly increasing commit position within the thread, ordered across
    /// every writer to the thread.
    pub seq: u64,
    /// Revision of this row, incremented on in-place prose or tool revisions
    /// and reaction changes.
    pub rev: u64,
    /// Full stored JSON byte size when this entry was trimmed for wire
    /// projection; retrieve the complete stored row via `ReadEntry`.
    pub full: Option<u64>,
    /// Owner first, then bot, ordered by emoji within each author.
    pub reactions: Vec<EntryReaction>,
    pub data: EntryData,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryData {
    Prompt {
        prompt: crate::Prompt,
        cause: PromptCause,
    },
    Transcript(TranscriptEntry),
    Run(RunEnd),
    /// The agent continued on its own after its turn ended: the start of an
    /// unprompted run, in place of a prompt.
    Continued,
    /// The user asked the agent to continue: the start of a run whose prompt
    /// is a hidden instruction to pick up where it stopped.
    Resumed,
    /// A delegated task's outcome, delivered to the thread that delegated it.
    TaskResult {
        /// The child thread that did the work.
        thread: ThreadId,
        /// The child's answer, or why it failed.
        text: String,
        outcome: Option<TaskOutcome>,
    },
    /// A bot's reply to an earlier message, quoting it: on Discord when that
    /// message came from there, else only here.
    Reply {
        /// The message it replies to.
        to: EntryId,
        /// The start of that message, as it read when replied to.
        quote: String,
        text: String,
    },
}

impl EntryData {
    /// Whether this entry data begins a durable turn.
    #[must_use]
    pub const fn starts_turn(&self) -> bool {
        matches!(
            self,
            Self::Prompt { .. } | Self::Continued | Self::Resumed | Self::TaskResult { .. }
        )
    }
}

/// What sent a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCause {
    /// Someone wrote it.
    User,
    /// A bot's reminder came due.
    Reminder { reminder: crate::ReminderId },
    /// A bot's schedule `name` came due for `at`.
    Schedule { name: String, at: jiff::Timestamp },
    /// The bot's owner sent it as a Discord direct message, Discord's
    /// `message`.
    Discord { message: String },
    /// A maintenance turn saving the bot's memory before compaction.
    Flush,
}

/// How a delegated task ended, and where it ran.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct TaskOutcome {
    pub title: String,
    pub environment: String,
    /// The child thread, when the task got one.
    pub thread: Option<ThreadId>,
    pub status: crate::RunStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PromptAttachment {
    pub id: crate::BlobDigest,
    pub name: String,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanPriority,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

/// Why a run's turn stopped.
///
/// Serializes as a lowercase `snake_case` string, preserving any unknown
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

/// The outcome of committing a bot's changed files before its run settled.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunCheckpoint {
    /// The changed files are in this commit.
    Committed { commit: String },
    /// Committing the changed files failed.
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RunEnd {
    pub stop_reason: Option<StopReason>,
    /// The human-readable failure detail, when the run failed.
    pub error: Option<String>,
    /// The classified failure, when the run failed (synthetic failures may
    /// carry `error` without it).
    pub failure: Option<RunFailure>,
    pub answer: Option<String>,
    pub usage: Option<TurnUsage>,
    /// The bot commit that stored the files this run changed, or why that
    /// commit failed. Absent when the run changed no bot files.
    #[serde(default)]
    pub checkpoint: Option<RunCheckpoint>,
}

/// Why a run failed, in terms a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFailure {
    pub reason: RunFailureReason,
    pub certainty: RunFailureCertainty,
    /// When the provider said the failure clears, in Unix milliseconds.
    pub retry_at: Option<i64>,
}

/// The last usage update inside a turn and the tokens reported at its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub context: Option<crate::ContextUsage>,
    pub cost: Option<UsageCost>,
    pub tokens: Option<TurnTokens>,
}

/// The harness's cumulative session cost at the time of the usage update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCost {
    pub currency: String,
    pub amount: crate::JsonNumber,
}

/// The harness's prompt response token account. Some harnesses report session
/// totals here, so the fields retain the values exactly as reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTokens {
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
}
