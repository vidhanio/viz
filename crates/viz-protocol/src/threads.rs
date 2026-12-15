//! Thread creation, configuration, summaries, and live transcript state.

use serde::{Deserialize, Serialize};

use super::{
    AttachmentCapabilities, ContextUsage, Lifecycle, LiveTurn, RunId, StopReason, ThreadId,
    ThreadWorktree, WorktreeTarget,
};

/// `threads.list` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListThreads {
    pub archived: Option<bool>,
    pub project: Option<String>,
}

/// `threads.list` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ThreadList {
    /// Monotonic workspace revision at or before this snapshot was read.
    pub rev: u64,
    /// Threads matching the query.
    pub threads: Vec<ThreadSummary>,
}

/// A `threads.list` item.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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
    /// A pending harness question needs an answer.
    pub awaiting_question: bool,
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

/// How a launch is admitted: an existing project, a directory registered as
/// a project if absent, or a private projectless scratch directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// An already registered project directory, by path.
    Existing(String),
    /// A directory to register as a project if it is not one yet, by path.
    Register(String),
    /// A private scratch directory with no project.
    #[default]
    Unattached,
}

/// `thread.launch` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchThread {
    pub identity: LaunchIdentity,
    pub title: Option<String>,
    pub prompt: Option<crate::Prompt>,
    pub placement: Placement,
    /// Checkout selection. Omit to run in the project's own checkout.
    pub worktree: Option<WorktreeTarget>,
    /// Configured runner. Omit to use the workspace default.
    pub harness: Option<String>,
    /// Model, as the harness lists it. Omit for the harness's default.
    pub model: Option<String>,
    /// Thinking level, as the model lists it. Omit for the model's default.
    pub thinking: Option<String>,
    /// Initial configuration by option id.
    pub options: std::collections::BTreeMap<String, OptionValue>,
    /// Additional absolute workspace directories to activate for the session.
    pub additional_directories: Vec<String>,
}

/// Which thread a launch creates, and how a retry finds it again.
///
/// A `parent` is the thread delegating this one, on the caller's
/// environment: its agent may answer the new thread's questions. A
/// `request_id` is an idempotency key scoped to the caller; retrying with
/// the same key returns the thread the first attempt launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchIdentity {
    /// The server draws the new thread's id.
    Allocate {
        parent: Option<ThreadId>,
        request_id: Option<crate::IdempotencyKey>,
    },
    /// A delegating parent chose the child's id before launching it, so it
    /// can record the child before the launch's reply arrives.
    Preallocated {
        child: ThreadId,
        parent: ThreadId,
        request_id: crate::IdempotencyKey,
    },
}

impl Default for LaunchIdentity {
    fn default() -> Self {
        Self::Allocate {
            parent: None,
            request_id: None,
        }
    }
}

impl LaunchIdentity {
    /// A thread with no parent, launched under `request_id`.
    #[must_use]
    pub const fn keyed(request_id: crate::IdempotencyKey) -> Self {
        Self::Allocate {
            parent: None,
            request_id: Some(request_id),
        }
    }

    /// The thread delegating the launched one, if any.
    #[must_use]
    pub const fn parent(&self) -> Option<ThreadId> {
        match self {
            Self::Allocate { parent, .. } => *parent,
            Self::Preallocated { parent, .. } => Some(*parent),
        }
    }

    #[must_use]
    pub const fn request_id(&self) -> Option<&crate::IdempotencyKey> {
        match self {
            Self::Allocate { request_id, .. } => request_id.as_ref(),
            Self::Preallocated { request_id, .. } => Some(request_id),
        }
    }

    /// The child's id when its parent chose it.
    #[must_use]
    pub const fn preallocated(&self) -> Option<ThreadId> {
        match self {
            Self::Allocate { .. } => None,
            Self::Preallocated { child, .. } => Some(*child),
        }
    }
}

/// Fork a thread into a new thread with a copy of its conversation history,
/// forking its ACP session when the harness supports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ForkThread {
    /// The thread to fork.
    pub thread: ThreadId,
    /// A title for the forked thread.
    #[cfg_attr(feature = "cli", arg(long))]
    pub title: Option<String>,
}

/// `thread.launch` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Launched {
    /// The new thread.
    pub thread: ThreadId,
    pub run: Option<RunId>,
}

/// Availability of a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionValue {
    /// A named choice.
    Select(String),
    /// On or off.
    Boolean(bool),
}

/// An option's current value and the control that can change it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionControl {
    /// A choice among values.
    Select {
        /// Current value.
        value: String,
        /// Values offered by the harness.
        choices: Vec<OptionChoice>,
    },
    /// A boolean toggle.
    Boolean { value: bool },
}

/// An option does not offer the value asked of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the option does not offer this value")]
pub struct NotOffered;

/// A choice offered by a select option.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DependentOption {
    /// Identifier for `thread.configure`.
    pub id: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
    /// Default or current value, depending on the surrounding catalog.
    pub value: String,
    /// Available choices.
    pub choices: Vec<DependentChoice>,
}

impl DependentOption {
    /// The thinking option a session holds while its model offers this.
    #[must_use]
    pub fn option(&self) -> ConfigOption {
        ConfigOption {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            category: Some("thought_level".to_owned()),
            control: OptionControl::Select {
                value: self.value.clone(),
                choices: self
                    .choices
                    .iter()
                    .map(|choice| OptionChoice {
                        value: choice.value.clone(),
                        name: choice.name.clone(),
                        description: choice.description.clone(),
                        group: None,
                        thinking: None,
                    })
                    .collect(),
            },
        }
    }
}

/// A choice in a model-dependent setting.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DependentChoice {
    /// Value to send.
    pub value: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
}

/// A setting offered by the server or ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ConfigOption {
    /// Identifier for `thread.configure`.
    pub id: String,
    /// Display label.
    pub name: String,
    /// Optional explanation.
    pub description: Option<String>,
    /// Semantic category supplied by the runner.
    pub category: Option<String>,
    /// Current value and available choices.
    pub control: OptionControl,
}

/// What an option controls, from its ACP category. viz-acp writes canonical
/// categories (`model`, `thought_level`, `speed`, `mode`); the alternatives
/// accept harnesses that use other names for the same control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionRole {
    Model,
    /// Reasoning effort.
    Thinking,
    /// Response speed tier, such as a fast mode toggle.
    Speed,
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
            Some("speed" | "service_tier" | "tier") => Self::Speed,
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
        match (&self.control, value) {
            (OptionControl::Boolean { .. }, OptionValue::Boolean(_)) => true,
            (OptionControl::Select { choices, .. }, OptionValue::Select(value)) => {
                choices.iter().any(|choice| choice.value == *value)
            }
            _ => false,
        }
    }

    /// Current value in the same form as a configuration request.
    #[must_use]
    pub fn value(&self) -> OptionValue {
        match &self.control {
            OptionControl::Select { value, .. } => OptionValue::Select(value.clone()),
            OptionControl::Boolean { value } => OptionValue::Boolean(*value),
        }
    }

    /// Whether `value` is the option's current value.
    #[must_use]
    pub fn holds(&self, value: &OptionValue) -> bool {
        match (&self.control, value) {
            (OptionControl::Select { value: current, .. }, OptionValue::Select(value)) => {
                current == value
            }
            (OptionControl::Boolean { value: current }, OptionValue::Boolean(value)) => {
                current == value
            }
            (OptionControl::Select { .. }, OptionValue::Boolean(_))
            | (OptionControl::Boolean { .. }, OptionValue::Select(_)) => false,
        }
    }

    /// Current value of a select option.
    #[must_use]
    pub fn select_value(&self) -> Option<&str> {
        match &self.control {
            OptionControl::Select { value, .. } => Some(value),
            OptionControl::Boolean { .. } => None,
        }
    }

    /// Choices offered by a select option.
    #[must_use]
    pub const fn choices(&self) -> &[OptionChoice] {
        match &self.control {
            OptionControl::Select { choices, .. } => choices.as_slice(),
            OptionControl::Boolean { .. } => &[],
        }
    }

    /// Makes `value` the option's value.
    ///
    /// # Errors
    ///
    /// Refuses a value the option does not offer, leaving it unchanged.
    pub fn set_value(&mut self, value: &OptionValue) -> Result<(), NotOffered> {
        match (&mut self.control, value) {
            (OptionControl::Boolean { value: current }, OptionValue::Boolean(value)) => {
                *current = *value;
            }
            (
                OptionControl::Select {
                    value: current,
                    choices,
                },
                OptionValue::Select(value),
            ) if choices.iter().any(|choice| choice.value == *value) => {
                current.clone_from(value);
            }
            _ => return Err(NotOffered),
        }
        Ok(())
    }

    /// This option holding `value`, when it offers it.
    #[must_use]
    pub fn with_value(&self, value: &OptionValue) -> Option<Self> {
        let mut option = self.clone();
        option.set_value(value).ok()?;
        Some(option)
    }

    /// The display name of the selected choice, falling back to its raw value.
    #[must_use]
    pub fn selected_label(&self) -> Option<&str> {
        let value = self.select_value()?;
        Some(
            self.choices()
                .iter()
                .find(|choice| choice.value == value)
                .map_or(value, |choice| choice.name.as_str()),
        )
    }
}

/// A slash command offered by the ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SlashCommand {
    /// Command name without the slash.
    pub name: String,
    /// What the command does.
    pub description: String,
    /// Optional argument hint.
    pub hint: Option<String>,
}

/// Why opening a thread's ACP session failed, as far as the server can tell.
///
/// Every failure surfaces immediately with an explicit retry action. The
/// reason tells the user what to check: configuration, capability, or
/// authentication errors need a change before a retry can succeed, while a
/// spawn or timeout may succeed on a later retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SetupFailure {
    /// What kind of failure this is.
    pub reason: SetupFailureReason,
    /// The underlying error, for display and diagnosis.
    pub detail: String,
}

/// A piece of a session's work the harness reports on its own: a terminal, a
/// tool call, or a subagent session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItem {
    Terminal { id: String },
    ToolCall { id: String },
    Subagent { session_id: String },
}

/// Current foreground-work state of a harness-native subagent session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    /// Foreground work is in progress.
    Running,
    /// Foreground work is not in progress; the parent can message the child
    /// again.
    Idle { stop_reason: Option<StopReason> },
    /// Foreground work is blocked on user action.
    RequiresAction,
    /// The harness cannot currently determine foreground activity.
    Unknown,
}

/// A harness-native subagent session associated with a thread.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SubagentInfo {
    /// Opaque ACP session ID identifying the child session.
    pub session_id: String,
    /// Display title reported by the parent, when set.
    pub title: Option<String>,
    /// Description of the child's role or purpose, when set.
    pub description: Option<String>,
    /// Last reported foreground-work state, when known.
    pub state: Option<SubagentState>,
    /// Whether the client is permitted to cancel this child's current work.
    pub can_cancel: bool,
    /// Child's reported working directory, when distinct from the parent.
    pub cwd: Option<String>,
}

/// The current application state of a watched thread.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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
    /// Additional workspace directories activated for the session.
    pub additional_directories: Vec<String>,
    /// Configuration reported by the runner.
    pub options: Vec<ConfigOption>,
    /// Available slash commands.
    pub commands: Vec<SlashCommand>,
    /// What kind of attachment the current runner accepts directly.
    pub attachments: AttachmentCapabilities,
    /// Whether the harness advertises native `session/fork`.
    pub can_fork: bool,
    /// Harness-native subagent sessions associated with this thread, in
    /// first-seen order.
    pub subagents: Vec<SubagentInfo>,
    /// Work the harness reports still running after its foreground work,
    /// such as a long command it left in the background.
    pub background: Vec<WorkItem>,
    /// Terminals and tool calls the harness lets the user cancel one by one
    /// without stopping the turn.
    pub cancellable: Vec<WorkItem>,
    /// An ACP turn's in-progress text and tools; `None` when none runs.
    pub live: Option<LiveTurn>,
    /// The ACP runner's last context usage report, if any.
    pub usage: Option<ContextUsage>,
    /// Questions awaiting an answer, oldest first. Bodies are bounded; a
    /// [`crate::RequestBodyView::Deferred`] request reads its body through
    /// `request.body` when the form is opened.
    pub requests: Vec<crate::RunRequest>,
    /// Cursor for the last request in this page; `None` when complete.
    pub requests_next: Option<crate::HarnessRequestId>,
    /// Why setup failed, until a session opens successfully or the thread moves
    /// to another checkout.
    pub setup_failure: Option<SetupFailure>,
}
