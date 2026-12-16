//! Core domain types shared across the viz daemon, CLI, TUI, and desktop app.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use crate::ids::{EntryId, RequestId, ThreadId, TimerId, TurnId};

/// Wire protocol version spoken by v5 servers and clients.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum decoded size in bytes of one attachment (10 MiB).
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

/// Tailnet admission refusal reason reported by `tailscaled` `whois` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// Local identity service could not identify both endpoints.
    Unidentified,
    /// Both addresses belong to the same tailnet node.
    SameNode,
    /// At least one node carries ACL tags.
    Tagged,
    /// The two nodes belong to different tailnet users.
    OtherUser,
}

impl Refusal {
    /// Human-readable explanation of why the connection was refused.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unidentified => "tailnet identity unavailable",
            Self::SameNode => "both endpoints belong to the same tailnet node",
            Self::Tagged => "tagged tailnet nodes cannot connect",
            Self::OtherUser => "the tailnet nodes have different owners",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// Handshake identity and version metadata returned by a server on `Hello`.
///
/// Catalogs (harnesses, bots) live only in [`WorkspaceSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Wire protocol version spoken by the server.
    pub protocol_version: u32,
    /// Configured name of this environment.
    pub environment: String,
    /// Server build version string.
    pub version: String,
}

/// Snapshot of a workspace returned on initial connect or reconnect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    /// Threads owned by this environment.
    pub threads: Vec<ThreadSummary>,
    /// Pinned repository paths from server config, shown even without threads.
    pub pinned_repos: Vec<String>,
    /// Available ACP harnesses.
    pub harnesses: Vec<HarnessInfo>,
    /// Configured bots.
    pub bots: Vec<BotInfo>,
    /// Subscription usage limits for providers configured on this environment.
    pub subscriptions: Vec<SubscriptionUsage>,
}

/// Subscription provider whose usage limits are tracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SubscriptionProvider {
    /// Anthropic Claude (`Claude Code` subscription).
    #[serde(rename = "claude")]
    Claude,
    /// `OpenAI Codex` (`ChatGPT` subscription).
    #[serde(rename = "openai")]
    OpenAi,
    /// `OpenCode` Go subscription.
    #[serde(rename = "opencode")]
    OpenCode,
    /// Google Antigravity subscription.
    #[serde(rename = "antigravity")]
    Antigravity,
}

impl SubscriptionProvider {
    /// Every provider in fixed display order.
    pub const ALL: [Self; 4] = [
        Self::Claude,
        Self::OpenAi,
        Self::OpenCode,
        Self::Antigravity,
    ];

    /// Stable provider identifier matching
    /// `viz_client::brand::Brand::for_provider`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
        }
    }

    /// Human-readable provider name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::OpenAi => "OpenAI",
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// Latest usage snapshot for one subscription provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionUsage {
    /// Subscription provider.
    pub provider: SubscriptionProvider,
    /// Plan name reported by the provider, when known.
    pub plan: Option<String>,
    /// Availability or failure state of the latest probe.
    pub status: UsageStatus,
    /// Usage windows in provider order, clamped to 0–100%.
    pub windows: Vec<UsageWindow>,
    /// Unix timestamp in milliseconds of the last successful probe.
    pub checked_at: Option<i64>,
}

/// Availability or failure state of one provider's usage snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UsageStatus {
    /// Fresh usage windows are available.
    Available,
    /// Last good usage windows are retained; the latest probe failed.
    Stale {
        /// Why the latest probe failed.
        message: String,
    },
    /// Signed out, API-key login, pay-as-you-go, or no subscription.
    Unsupported {
        /// Optional explanation shown to the user.
        message: Option<String>,
    },
    /// No usage windows have been obtained yet.
    Unavailable {
        /// Why usage could not be obtained.
        message: String,
    },
}

/// Semantic category of one usage window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    /// Rolling session window, typically five hours.
    Session,
    /// Weekly window.
    Weekly,
    /// Monthly or billing-cycle window.
    Monthly,
    /// Any other provider-specific window.
    Other,
}

/// One normalized subscription usage window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Semantic window category.
    pub kind: UsageWindowKind,
    /// Display label such as `5h`, `weekly`, or a model/group name.
    pub label: String,
    /// Percentage of the window used, clamped to 0–100.
    pub used_percent: f32,
    /// Window duration in minutes, when known.
    pub window_mins: Option<u32>,
    /// Unix timestamp in milliseconds when the window resets, when known.
    pub resets_at: Option<i64>,
}

/// Descriptor for one configured ACP harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessInfo {
    /// Stable harness identifier (for example `"claude"` or `"codex"`).
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Whether this harness is selected by default for new threads.
    pub default: bool,
    /// Configurable session options advertised by the harness.
    pub options: Vec<HarnessOption>,
    /// Slash commands advertised by the harness.
    pub commands: Vec<SlashCommand>,
}

/// Configurable session option exposed by an ACP harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessOption {
    /// Stable option identifier.
    pub id: String,
    /// Human-readable label.
    pub name: String,
    /// Optional explanatory text.
    pub description: Option<String>,
    /// Semantic category when recognized by clients.
    pub category: Option<OptionCategory>,
    /// Current value and allowed choices.
    pub kind: OptionKind,
}

/// Semantic category for a [`HarnessOption`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionCategory {
    /// Model selection.
    Model,
    /// Reasoning or thinking budget.
    ThoughtLevel,
    /// Execution mode (for example plan vs. edit).
    Mode,
    /// Uncategorized harness-specific option.
    Other(String),
}

/// Value domain and active selection for a [`HarnessOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OptionKind {
    /// Single choice from a finite list of options.
    Select {
        /// Currently selected choice value.
        value: String,
        /// Available choices.
        choices: Vec<OptionChoice>,
    },
    /// On/off toggle option.
    Boolean {
        /// Current boolean setting.
        value: bool,
    },
}

/// One selectable value inside [`OptionKind::Select`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChoice {
    /// Wire value sent back to the harness.
    pub value: String,
    /// Human-readable display label.
    pub name: String,
    /// Optional detail text.
    pub description: Option<String>,
    /// Optional grouping label for menus.
    pub group: Option<String>,
}

/// Desired value for a harness option.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionValue {
    /// Value for a select option.
    Select(String),
    /// Value for a boolean option.
    Boolean(bool),
}

/// Policy for answering harness permission requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicy {
    /// Surface permission requests as pending questions.
    #[default]
    Ask,
    /// Immediately answer permission requests with an `AllowOnce` choice.
    Allow,
}

/// Patch for a nullable thread setting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Patch<T> {
    /// Leave the existing value unchanged.
    #[default]
    Unchanged,
    /// Clear the existing value.
    Clear,
    /// Replace the existing value.
    Set(T),
}

impl<T> Patch<T> {
    /// Applies this patch to `current`.
    #[must_use]
    pub fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            Self::Unchanged => current,
            Self::Clear => None,
            Self::Set(value) => Some(value),
        }
    }
}

/// Slash command exposed by a harness or thread session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Command name without leading slash.
    pub name: String,
    /// Optional one-line description.
    pub description: Option<String>,
}

/// Descriptor for a configured bot and its home thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotInfo {
    /// Unique bot handle (for example `"maya"`).
    pub handle: String,
    /// Display name.
    pub name: String,
    /// Permanent home thread owned by this bot.
    pub home_thread: ThreadId,
    /// Optional avatar identifier or path.
    pub avatar: Option<String>,
    /// Whether the bot's Discord DM bridge is currently connected.
    pub discord_connected: bool,
}

/// Live execution state of a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    /// No turn is running.
    Idle,
    /// A turn is actively executing.
    Working,
    /// The harness is blocked on a pending [`Question`].
    WaitingQuestion,
    /// The most recent turn ended in an error.
    Error,
}

/// Source that originated a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOrigin {
    /// Interactive human user via CLI, TUI, or desktop app.
    User,
    /// Parent agent delegating work to a subagent.
    Agent,
    /// Incoming Discord direct message.
    Discord,
    /// One-shot reminder or recurring bot schedule.
    Timer,
}

/// Lifecycle state of one persisted turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    /// Waiting in the thread's FIFO queue.
    Queued,
    /// Currently executing in the harness.
    Running,
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed,
    /// Stopped by explicit user or parent cancellation.
    Cancelled,
    /// Interrupted by a daemon crash or restart.
    Interrupted,
}

impl TurnStatus {
    /// Returns whether this turn has reached a final state.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        self.outcome().is_some()
    }

    /// Returns the terminal outcome of this turn, or `None` while it is
    /// queued or running.
    #[must_use]
    pub const fn outcome(self) -> Option<TurnOutcome> {
        match self {
            Self::Queued | Self::Running => None,
            Self::Completed => Some(TurnOutcome::Completed),
            Self::Failed => Some(TurnOutcome::Failed),
            Self::Cancelled => Some(TurnOutcome::Cancelled),
            Self::Interrupted => Some(TurnOutcome::Interrupted),
        }
    }
}

/// Terminal outcome of one persisted turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed,
    /// Stopped by explicit user or parent cancellation.
    Cancelled,
    /// Interrupted by a daemon crash or restart.
    Interrupted,
}

impl TurnOutcome {
    /// The matching terminal [`TurnStatus`].
    #[must_use]
    pub const fn status(self) -> TurnStatus {
        match self {
            Self::Completed => TurnStatus::Completed,
            Self::Failed => TurnStatus::Failed,
            Self::Cancelled => TurnStatus::Cancelled,
            Self::Interrupted => TurnStatus::Interrupted,
        }
    }
}

/// Cross-environment reference to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadRef {
    /// Environment name owning the thread.
    pub env: String,
    /// Thread identifier on that environment.
    pub thread_id: ThreadId,
}

/// Compact metadata for listing threads in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    /// Thread identifier.
    pub id: ThreadId,
    /// Display title (empty until set or auto-titled).
    pub title: String,
    /// Repository grouping key: the Git main repository root of `cwd`, or
    /// `cwd` itself when it is not inside a Git repository.
    pub repo: String,
    /// Working directory where the thread runs.
    pub cwd: String,
    /// Managed Git worktree path, if isolated.
    pub worktree: Option<String>,
    /// Selected harness identifier, if set.
    pub harness: Option<String>,
    /// Selected model identifier, if set.
    pub model: Option<String>,
    /// Parent thread reference when this thread is a subagent.
    pub parent: Option<ThreadRef>,
    /// Bot handle when this thread is a bot's home thread.
    pub bot: Option<String>,
    /// Whether the thread is archived out of the active list.
    pub archived: bool,
    /// Whether the thread has unread activity.
    pub unread: bool,
    /// Current live execution status.
    pub status: ThreadStatus,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

/// Full live details for a single thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadDetail {
    /// Core thread metadata.
    pub summary: ThreadSummary,
    /// Desired session option overrides persisted for this thread.
    pub options: BTreeMap<String, OptionValue>,
    /// Permission request handling policy for this thread.
    pub permissions: PermissionPolicy,
    /// Live options advertised by the active harness session.
    pub available_options: Vec<HarnessOption>,
    /// Live slash commands advertised by the active harness session.
    pub commands: Vec<SlashCommand>,
    /// Pending interactive question, if the harness is waiting for an answer.
    pub pending_question: Option<Question>,
    /// Currently running turn, if any.
    pub running_turn: Option<TurnSummary>,
    /// Queued turns waiting to execute after the current turn.
    pub queued_turns: Vec<TurnSummary>,
}

/// What happened to a deleted thread's managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "worktree", rename_all = "snake_case")]
pub enum ThreadDeleted {
    /// The thread did not run in a managed worktree.
    NoWorktree,
    /// The managed worktree was removed; its branch was kept.
    Removed {
        /// Path of the removed worktree.
        path: String,
    },
    /// The managed worktree was kept; its branch was kept.
    Kept {
        /// Path of the kept worktree.
        path: String,
        /// Why the worktree was kept.
        reason: String,
    },
}

/// Summary of one persisted LLM turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSummary {
    /// Turn identifier.
    pub id: TurnId,
    /// Owning thread identifier.
    pub thread_id: ThreadId,
    /// Monotonic database sequence number.
    pub seq: i64,
    /// Current lifecycle status.
    pub status: TurnStatus,
    /// Prompt text and attachments submitted for this turn.
    pub prompt: Prompt,
    /// Origin that created this turn.
    pub origin: TurnOrigin,
    /// Error message when `status` is [`TurnStatus::Failed`].
    pub error: Option<String>,
    /// Token and cost metrics reported by the harness.
    pub usage: Option<Usage>,
    /// Unix timestamp in milliseconds when the turn was created.
    pub created_at: i64,
    /// Unix timestamp in milliseconds when the turn reached a terminal state.
    pub ended_at: Option<i64>,
}

/// Token and cost usage reported for a turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Context tokens currently occupied in the session.
    pub context_used: Option<u64>,
    /// Maximum context window size.
    pub context_size: Option<u64>,
    /// Input tokens billed for this turn.
    pub input_tokens: Option<u64>,
    /// Output tokens generated in this turn.
    pub output_tokens: Option<u64>,
    /// Cached input tokens read in this turn.
    pub cached_read_tokens: Option<u64>,
    /// Estimated cost in US dollars.
    pub cost_usd: Option<f64>,
}

/// Prompt payload stored on a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// Prompt text.
    pub text: String,
    /// Metadata for files attached to this prompt.
    pub attachments: Vec<AttachmentRef>,
}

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

/// Interactive request raised by an ACP harness while a turn is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Question {
    /// A tool action the harness wants permission to run.
    Permission {
        /// Identifier matching the in-memory response channel.
        id: RequestId,
        /// Tool-call entry whose command, path, or diff is being approved.
        tool: EntryId,
        /// Human-readable prompt for the permission request.
        title: String,
        /// Choices offered by the harness, selected by
        /// [`PermissionChoice::id`].
        options: Vec<PermissionChoice>,
    },
    /// A structured elicitation form.
    Form {
        /// Identifier matching the in-memory response channel.
        id: RequestId,
        /// Prompt or explanation shown to the user or parent agent.
        message: String,
        /// Structured fields requested by the harness.
        fields: Vec<QuestionField>,
    },
}

impl Question {
    /// Identifier matching the in-memory response channel.
    #[must_use]
    pub const fn id(&self) -> &RequestId {
        match self {
            Self::Permission { id, .. } | Self::Form { id, .. } => id,
        }
    }

    /// Prompt shown for the question.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Permission { title, .. } => title,
            Self::Form { message, .. } => message,
        }
    }
}

/// One permission choice offered by the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionChoice {
    /// Identifier submitted in [`QuestionAnswer::Permission`].
    pub id: String,
    /// Human-readable label.
    pub label: String,
    /// What selecting this choice means; "always" choices are remembered by
    /// the harness, not by viz.
    pub kind: PermissionKind,
}

/// Meaning of a [`PermissionChoice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    /// Allow this action once.
    AllowOnce,
    /// Allow this action and remember it.
    AllowAlways,
    /// Reject this action once.
    RejectOnce,
    /// Reject this action and remember it.
    RejectAlways,
}

/// One input field inside a [`Question::Form`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionField {
    /// Field key returned in [`QuestionAnswer::Accept`].
    pub id: String,
    /// Human-readable label.
    pub label: String,
    /// Optional guidance text.
    pub description: Option<String>,
    /// Field type and optional default value.
    pub kind: QuestionFieldKind,
    /// Whether the caller must provide a value.
    pub required: bool,
}

/// One choice in a [`QuestionFieldKind::Select`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    /// Identifier submitted as the field's value.
    pub id: String,
    /// Human-readable label.
    pub label: String,
}

/// Input widget kind for a [`QuestionField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionFieldKind {
    /// Free-form text input.
    Text {
        /// Optional pre-filled default.
        default: Option<String>,
    },
    /// Selection from enumerated choices, resolved by [`QuestionOption::id`].
    Select {
        /// Permitted choices.
        options: Vec<QuestionOption>,
        /// Optional pre-selected choice ID.
        default: Option<String>,
    },
    /// Confirmation or boolean toggle.
    Boolean {
        /// Optional default state.
        default: Option<bool>,
    },
}

/// Response submitted to a pending [`Question`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum QuestionAnswer {
    /// Choose a permission option by its ID.
    Permission {
        /// Selected [`PermissionChoice::id`].
        option_id: String,
    },
    /// Accept the prompt with keyed field values.
    Accept {
        /// Values keyed by [`QuestionField::id`].
        fields: BTreeMap<String, serde_json::Value>,
    },
    /// Decline or cancel the pending question.
    Decline,
    /// Cancel the pending question.
    Cancel,
}

/// Status summary for a subagent child thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSummary {
    /// Parent thread that spawned this subagent.
    pub parent: ThreadRef,
    /// Child subagent thread reference.
    pub child: ThreadRef,
    /// Display title of the subagent.
    pub title: String,
    /// Current live status of the subagent.
    pub status: ThreadStatus,
    /// Pending question if the subagent is blocked waiting for input.
    pub pending_question: Option<Question>,
    /// Final assistant response from the last completed turn, if any.
    pub last_answer: Option<String>,
    /// Error message from the last failed turn, if any.
    pub error: Option<String>,
}

/// Persisted one-shot reminder or recurring bot schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    /// Timer identifier.
    pub id: TimerId,
    /// Owning bot handle.
    pub bot: String,
    /// Next trigger time as a Unix timestamp in milliseconds.
    pub due_at: i64,
    /// Optional 5-field cron expression (`None` for one-shot reminders).
    pub recurrence: Option<String>,
    /// Prompt delivered to the bot when the timer fires.
    pub prompt: String,
    /// Optional Discord channel identifier for routing replies.
    pub reply_to: Option<String>,
}

/// Worktree isolation mode when spawning a subagent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeMode {
    /// Run in the parent thread's working directory.
    #[default]
    Inherit,
    /// Create a dedicated managed Git worktree for the subagent.
    Isolated,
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

/// Live in-memory state of a subscribed thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ThreadLiveState {
    /// No turn is running.
    Idle,
    /// A turn is actively executing.
    Working,
    /// The harness is blocked on a pending question.
    WaitingQuestion {
        /// Pending question awaiting an answer.
        question: Question,
    },
    /// The most recent turn ended in an error.
    Error,
}

impl ThreadLiveState {
    /// The corresponding summary-level [`ThreadStatus`].
    #[must_use]
    pub const fn status(&self) -> ThreadStatus {
        match self {
            Self::Idle => ThreadStatus::Idle,
            Self::Working => ThreadStatus::Working,
            Self::WaitingQuestion { .. } => ThreadStatus::WaitingQuestion,
            Self::Error => ThreadStatus::Error,
        }
    }
}

/// Outcome returned by `ThreadWait` and `AgentWait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WaitOutcome {
    /// The active turn finished (or no turn was running).
    Completed {
        /// Terminal outcome of the latest turn.
        status: TurnOutcome,
        /// Final assistant text, if produced.
        answer: Option<String>,
        /// Error message, if the turn failed.
        error: Option<String>,
    },
    /// Waiting stopped early because the thread raised a question.
    WaitingQuestion {
        /// Pending question awaiting an answer.
        question: Question,
    },
    /// The caller's timeout elapsed before the thread settled.
    Timeout,
}

/// Target checkout for Git inspection RPCs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitTarget {
    /// Inspect the working directory of a thread.
    Thread {
        /// Target thread identifier.
        thread_id: ThreadId,
    },
    /// Inspect a repository or worktree by filesystem path.
    Path {
        /// Absolute directory path on the serving machine.
        path: String,
    },
}

/// Working-tree status summary for a Git checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    /// Absolute path to the checkout root.
    pub root: String,
    /// Checked-out branch name (`None` when detached).
    pub branch: Option<String>,
    /// Changed or untracked files.
    pub files: Vec<GitFileStatus>,
}

/// Status of a single file in [`GitStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileStatus {
    /// Repository-relative file path.
    pub path: String,
    /// Original path for renames or copies.
    pub previous_path: Option<String>,
    /// Kind of change.
    pub status: GitChangeKind,
    /// Whether the change is staged in the index.
    pub staged: bool,
}

/// Classification of a file change in Git status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChangeKind {
    /// Newly added file.
    Added,
    /// Modified file contents or mode.
    Modified,
    /// Deleted file.
    Deleted,
    /// Renamed file.
    Renamed,
    /// Copied file.
    Copied,
    /// File type changed.
    TypeChanged,
    /// Untracked file in the working tree.
    Untracked,
    /// Unmerged conflicted file.
    Conflicted,
}

/// Unified diff output for a Git checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiff {
    /// Absolute path to the checkout root.
    pub root: String,
    /// Unified diff text.
    pub patch: String,
    /// Whether the diff was truncated to stay within the size budget.
    pub truncated: bool,
}

/// Branch entry returned by `GitBranches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitBranch {
    /// Branch name, without `refs/heads/` or `refs/remotes/`.
    pub name: String,
    /// Whether this is a remote-tracking branch.
    pub remote: bool,
    /// Whether this branch is currently checked out.
    pub current: bool,
}

/// Worktree entry returned by `GitWorktrees`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktree {
    /// Absolute filesystem path to the worktree root.
    pub path: String,
    /// Checked-out branch name (`None` when detached).
    pub branch: Option<String>,
    /// Whether this is the repository's primary worktree.
    pub main: bool,
    /// Whether this entry is the bare repository.
    pub bare: bool,
}

/// Entry kind returned by directory browsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
}

/// One filesystem entry returned by `FileBrowse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Base file or directory name.
    pub name: String,
    /// Path relative to the browsed root.
    pub path: String,
    /// Entry kind.
    pub kind: FileEntryKind,
    /// File size in bytes (`0` for directories).
    pub size: u64,
}

/// Text content returned by `FileRead`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContent {
    /// Path relative to the requested root.
    pub path: String,
    /// UTF-8 file contents.
    pub content: String,
    /// Whether the file was truncated at `max_bytes`.
    pub truncated: bool,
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

/// Severity level for server-pushed [`crate::Event::Notice`] messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// Informational status update.
    Info,
    /// Non-fatal warning.
    Warning,
    /// Error requiring user attention.
    Error,
}
