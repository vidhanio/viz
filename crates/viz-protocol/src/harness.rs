//! Harness catalog descriptors, session options, and slash commands.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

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
    /// Latest catalog probe state.
    pub probe_state: HarnessProbeState,
    /// ACP capabilities advertised by the harness.
    #[serde(default)]
    pub capabilities: HarnessCapabilities,
    /// What is known about each model's thinking choices, keyed by model
    /// value. Models never discovered are absent.
    #[serde(default)]
    pub model_thinking: BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
}

/// What the daemon knows about one catalog fact.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum Knowledge<T> {
    /// Discovered from the harness.
    Known(T),
    /// Not discovered yet; it may still exist.
    Unknown,
    /// The harness reported it does not offer this.
    Unsupported,
}

/// Catalog probe state of one configured harness.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HarnessProbeState {
    /// The harness has not been probed; only its configuration is known.
    Unprobed,
    /// The harness is being probed.
    Probing,
    /// The latest probe succeeded.
    Ready,
    /// The latest probe failed; the previous catalog entry is retained.
    Stale {
        /// Why the latest probe failed.
        message: String,
    },
    /// The harness requires the user to sign in.
    NeedsAuth {
        /// Sign-in guidance reported by the harness.
        message: String,
    },
    /// The harness could not be started or probed.
    Unavailable {
        /// Why the harness is unavailable.
        message: String,
    },
}

/// ACP capabilities a harness advertises.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each capability is an independent advertised wire flag"
)]
pub struct HarnessCapabilities {
    /// Whether the harness can resume an existing session.
    pub load_session: bool,
    /// Whether the harness can delete a session.
    pub delete_session: bool,
    /// Whether prompts may carry images.
    pub images: bool,
    /// Whether the harness accepts new input while a turn runs.
    pub active_steer: bool,
}

/// Whether a thread currently holds a live harness session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessPresence {
    /// No harness process is attached.
    #[default]
    Closed,
    /// A harness session is being opened.
    Opening,
    /// A harness session is open and ready for prompts.
    Ready,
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

/// Slash command exposed by a harness or thread session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Command name without leading slash.
    pub name: String,
    /// Optional one-line description.
    pub description: Option<String>,
}
