//! Thread creation, configuration, summaries, and live transcript state.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    AttachmentCapabilities, Attention, ContextUsage, Lifecycle, LiveTurn, RunId, Shelf, ThreadId,
    ThreadWorktree, WorktreeTarget,
};

/// `threads.list` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListThreads {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// `threads.list` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ThreadList {
    /// Monotonic workspace revision at or before this snapshot was read.
    pub rev: u64,
    /// Every thread, in the order of [`Shelf`] and of each shelf.
    pub threads: Vec<ThreadSummary>,
}

/// A `threads.list` item.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    /// Its id.
    pub id: ThreadId,
    /// A user rename, an ACP session title, or a title from the first prompt.
    pub title: String,
    /// For a subagent: the thread that started it.
    pub parent: Option<ThreadId>,
    pub parent_environment: Option<String>,
    /// The project directory this thread belongs to, if any.
    pub project: Option<String>,
    /// The project's linked Git worktree the thread runs in; `None` in the
    /// project's own checkout.
    pub worktree: Option<ThreadWorktree>,
    /// Configuration key of the ACP harness.
    pub harness: String,
    /// Display name of the ACP harness.
    pub harness_name: String,
    /// What this thread is doing.
    pub status: ThreadStatus,
    /// Where it stands in the user's triage.
    pub lifecycle: Lifecycle,
    /// The part of the list it belongs in.
    pub shelf: Shelf,
    /// Why it wants the user, if it does.
    pub attention: Option<Attention>,
    /// Delegated tasks still under way.
    pub waiting_on: u32,
    /// The user's latest input, in Unix milliseconds.
    pub last_input_at: Option<i64>,
    /// Time of the last input or turn end in Unix milliseconds; zero if
    /// unknown.
    pub updated_at: i64,
    /// Display name of the selected model, once reported.
    pub model: Option<String>,
    /// Display name of the selected thinking level, when the model has one.
    pub thinking: Option<String>,
}

/// Project, checkout, and initial runner options for a new thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Placement {
    /// Registered project directory, if specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Checkout selection. Omit to inherit the project's default checkout
    /// (see `ProjectSettings::checkout`); `Local` always runs in the
    /// project's own checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeTarget>,
    /// Configured runner. Omit to use the workspace or project default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

/// `thread.launch` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LaunchThread {
    /// Preallocated identity for a delegated child. A parent and an
    /// idempotency key are required when supplying it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<ThreadId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<crate::Prompt>,
    /// Idempotency key scoped to the caller and operation. A retry must use
    /// the same input and returns the original result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::IdempotencyKey>,
    #[serde(flatten)]
    pub placement: Placement,
    /// Initial configuration by option id.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub options: std::collections::BTreeMap<String, OptionValue>,
    /// The thread delegating this one, on the caller's environment: its
    /// agent may answer the new thread's questions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

/// `thread.launch` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Launched {
    /// The new thread.
    pub thread: ThreadId,
    pub run: Option<RunId>,
}

/// Availability of a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ThreadStatus {
    /// Nothing is running.
    Idle,
    /// A turn is running or waiting.
    Working,
    /// The last turn failed.
    Failed,
}

/// Config option value, stored as a string choice or a boolean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OptionValue {
    /// A named choice.
    Select(String),
    /// On or off.
    Boolean(bool),
}

/// The control used for a configuration option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OptionKind {
    /// A choice among values.
    Select,
    /// A boolean toggle.
    Boolean,
}

/// A choice offered by a select option.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct OptionChoice {
    /// Value to send.
    pub value: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
    /// Optional group label.
    pub group: Option<String>,
    /// Thinking levels reported for this model, if available.
    pub thinking: Option<DependentOption>,
}

/// A select setting that depends on the chosen model.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct DependentOption {
    /// Identifier for `thread.configure`.
    pub id: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
    /// Default or current value, depending on the surrounding catalog.
    pub value: OptionValue,
    /// Available choices.
    pub choices: Vec<DependentChoice>,
}

/// A choice in a model-dependent setting.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct DependentChoice {
    /// Value to send.
    pub value: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
}

/// A setting offered by the server or ACP session.
///
/// Retains the flat `{ type, value, choices }` shape rather than a tagged enum
/// because existing SQLite `harness_catalogs.data` JSON rows persist
/// `Vec<ConfigOption>` directly.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ConfigOption {
    /// Identifier for `thread.configure`.
    pub id: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
    /// Semantic category supplied by the runner.
    pub category: Option<String>,
    /// Type of control.
    #[serde(rename = "type")]
    pub kind: OptionKind,
    /// Current value.
    pub value: OptionValue,
    /// Available choices, empty for a boolean.
    pub choices: Vec<OptionChoice>,
}

/// What an option controls, from its ACP category. viz-acp writes canonical
/// categories (`model`, `thought_level`, `mode`); the aliases cover catalogs
/// recorded before that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionRole {
    Model,
    /// Reasoning effort.
    Thinking,
    /// The runner's mode or permission policy, which viz shows but never sets
    /// from config.
    Mode,
    Other,
}

impl OptionRole {
    /// The role of an option in ACP category `category`.
    #[must_use]
    pub fn of(category: Option<&str>) -> Self {
        match category {
            Some("model") => Self::Model,
            Some("thought_level" | "thinking" | "effort") => Self::Thinking,
            Some("mode" | "permission" | "permissions") => Self::Mode,
            _ => Self::Other,
        }
    }
}

impl ConfigOption {
    /// What this option controls.
    #[must_use]
    pub fn role(&self) -> OptionRole {
        OptionRole::of(self.category.as_deref())
    }

    /// Whether `value` suits this option: one of its choices, or any boolean
    /// for a boolean option.
    #[must_use]
    pub fn accepts(&self, value: &OptionValue) -> bool {
        match (self.kind, value) {
            (OptionKind::Boolean, OptionValue::Boolean(_)) => true,
            (OptionKind::Select, OptionValue::Select(value)) => {
                self.choices.iter().any(|choice| choice.value == *value)
            }
            _ => false,
        }
    }

    /// The display name of the selected choice, else its raw value.
    #[must_use]
    pub fn selected_label(&self) -> Option<&str> {
        let OptionValue::Select(value) = &self.value else {
            return None;
        };
        Some(
            self.choices
                .iter()
                .find(|choice| &choice.value == value)
                .map_or(value.as_str(), |choice| choice.name.as_str()),
        )
    }
}

/// A slash command offered by the ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct SlashCommand {
    /// Command name without the slash.
    pub name: String,
    /// What the command does.
    pub description: String,
    /// Optional argument hint.
    pub hint: Option<String>,
    #[serde(default)]
    pub source: CommandSource,
}

/// What a slash command runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    /// One of the harness's own commands, or one it does not say more about.
    #[default]
    Command,
    /// A skill, for `$`.
    Skill,
    /// A prompt from an MCP server.
    Mcp,
}

/// Why opening a thread's ACP session failed, as far as the server can tell.
///
/// Every failure surfaces immediately with an explicit retry action. The
/// reason tells the user what to check: configuration, capability, or
/// authentication errors need a change before a retry can succeed, while a
/// spawn or timeout may succeed on a later retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SetupFailureReason {
    /// The harness process could not start, or exited before initializing.
    Spawn,
    /// Initializing the harness or opening its session timed out.
    Timeout,
    /// The harness lacks a capability the thread needs, or speaks an
    /// unsupported protocol version.
    Unsupported,
    /// The configured harness or option is invalid.
    InvalidOption,
    /// The harness rejected the credentials.
    Auth,
    /// The server could not classify the failure.
    Unknown,
}

/// A durable setup failure. It stays on the thread until a session opens
/// successfully or the thread moves to another checkout.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct SetupFailure {
    /// What kind of failure this is.
    pub reason: SetupFailureReason,
    /// The underlying error, for display and diagnosis.
    pub detail: String,
}

/// The current application state of a watched thread.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ThreadState {
    /// Status of this thread.
    pub status: ThreadStatus,
    /// The configured ACP runner.
    pub harness: String,
    /// The containing project, if any.
    pub project: Option<String>,
    /// The linked Git worktree the thread runs in, if any.
    pub worktree: Option<ThreadWorktree>,
    /// Working directory.
    pub cwd: String,
    /// Configuration reported by the runner.
    pub options: Vec<ConfigOption>,
    /// Available slash commands.
    pub commands: Vec<SlashCommand>,
    /// What kind of attachment the current runner accepts directly.
    pub attachments: AttachmentCapabilities,
    /// An ACP turn's in-progress text and tools; `None` when none runs.
    pub live: Option<LiveTurn>,
    /// The ACP runner's last context usage report, if any.
    pub usage: Option<ContextUsage>,
    /// Questions awaiting an answer, oldest first. Bodies are bounded; a
    /// request with `partial` set reads its body over the content plane when
    /// the form is opened.
    pub requests: Vec<crate::RunRequest>,
    /// Cursor for the last request in this page; `None` when complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_next: Option<crate::HarnessRequestId>,
    /// User inputs waiting for the running turn to stop, in the order they
    /// will run.
    pub queue: Vec<QueuedInputSummary>,
    /// Cursor for the last queued input in this page; `None` when complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_next: Option<RunId>,
    /// The queue is held after an interrupt: it runs merged with the next
    /// input once one is sent, or when the queue is released.
    #[serde(default)]
    pub held: bool,
    /// Why setup failed, until a session opens successfully or the thread moves
    /// to another checkout.
    #[serde(default)]
    pub setup_failure: Option<SetupFailure>,
    /// Why queued work is not starting: its quota group has no free active
    /// slot or another run in the group is ahead of it. `None` once it is
    /// admitted or when no quota group applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<CapacityWait>,
}

/// A thread's queued run is waiting for static admission capacity.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct CapacityWait {
    /// The quota group that is full or has an earlier run ahead.
    pub group: String,
}

/// A display preview. Dequeue returns the original prompt for editing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueuedInputSummary {
    pub run: RunId,
    pub text: String,
    pub attachments: usize,
}

impl From<crate::QueuedInput> for QueuedInputSummary {
    fn from(input: crate::QueuedInput) -> Self {
        let mut text = input.prompt.display_text();
        let limit = text.floor_char_boundary(512);
        if limit < text.len() {
            text.truncate(limit);
            text.push('…');
        }
        Self {
            run: input.run,
            text,
            attachments: input.prompt.attachments().count(),
        }
    }
}
