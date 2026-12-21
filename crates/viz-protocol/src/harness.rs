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

impl HarnessOption {
    const MODEL_IDS: &[&str] = &["model"];
    const MODE_IDS: &[&str] = &["mode"];
    const THINKING_IDS: &[&str] = &["thought_level", "reasoning_effort", "effort", "thinking"];

    /// Whether `id` is a model option identifier.
    #[must_use]
    pub fn is_model_id(id: &str) -> bool {
        Self::MODEL_IDS.contains(&id)
    }

    /// Whether `id` is a thinking option identifier.
    #[must_use]
    pub fn is_thinking_id(id: &str) -> bool {
        Self::THINKING_IDS.contains(&id)
    }

    /// Whether `id` is a mode option identifier.
    #[must_use]
    pub fn is_mode_id(id: &str) -> bool {
        Self::MODE_IDS.contains(&id)
    }

    /// Whether `id` names a model, thinking, or mode option that cannot be
    /// set through the generic options map.
    #[must_use]
    pub fn is_reserved_id(id: &str) -> bool {
        Self::is_model_id(id) || Self::is_thinking_id(id) || Self::is_mode_id(id)
    }

    /// Whether `category` is an explicit model category.
    #[must_use]
    pub const fn is_model_category(category: &OptionCategory) -> bool {
        matches!(category, OptionCategory::Model)
    }

    /// Whether `category` is an explicit thinking category.
    #[must_use]
    pub const fn is_thinking_category(category: &OptionCategory) -> bool {
        matches!(category, OptionCategory::ThoughtLevel)
    }

    /// Whether `category` is an explicit mode category.
    #[must_use]
    pub const fn is_mode_category(category: &OptionCategory) -> bool {
        matches!(category, OptionCategory::Mode)
    }

    /// Whether `category` is an explicit reserved category.
    #[must_use]
    pub const fn is_reserved_category(category: &OptionCategory) -> bool {
        Self::is_model_category(category)
            || Self::is_thinking_category(category)
            || Self::is_mode_category(category)
    }

    /// Whether this option is a model option, preferring its explicit category
    /// and falling back to its identifier only when uncategorized.
    #[must_use]
    pub fn is_model(&self) -> bool {
        self.category.as_ref().is_some_and(Self::is_model_category)
            || (self.category.is_none() && Self::is_model_id(&self.id))
    }

    /// Whether this option is a thinking option, preferring its explicit
    /// category and falling back to its identifier only when uncategorized.
    #[must_use]
    pub fn is_thinking(&self) -> bool {
        self.category
            .as_ref()
            .is_some_and(Self::is_thinking_category)
            || (self.category.is_none() && Self::is_thinking_id(&self.id))
    }

    /// Whether this option is a mode option, preferring its explicit category
    /// and falling back to its identifier only when uncategorized.
    #[must_use]
    pub fn is_mode(&self) -> bool {
        self.category.as_ref().is_some_and(Self::is_mode_category)
            || (self.category.is_none() && Self::is_mode_id(&self.id))
    }

    /// Whether this option is a model, thinking, or mode option that cannot be
    /// set through the generic options map.
    #[must_use]
    pub fn is_reserved(&self) -> bool {
        self.category
            .as_ref()
            .is_some_and(Self::is_reserved_category)
            || Self::is_reserved_id(&self.id)
    }

    /// Finds a model option in `options`, preferring an explicit model
    /// category and falling back to an uncategorized model identifier.
    #[must_use]
    pub fn find_model_option(options: &[Self]) -> Option<&Self> {
        options
            .iter()
            .find(|option| {
                option
                    .category
                    .as_ref()
                    .is_some_and(Self::is_model_category)
            })
            .or_else(|| {
                options
                    .iter()
                    .find(|option| option.category.is_none() && Self::is_model_id(&option.id))
            })
    }

    /// Finds a thinking option in `options`, preferring an explicit
    /// thought-level category and falling back to an uncategorized thinking
    /// identifier.
    #[must_use]
    pub fn find_thinking_option(options: &[Self]) -> Option<&Self> {
        options
            .iter()
            .find(|option| {
                option
                    .category
                    .as_ref()
                    .is_some_and(Self::is_thinking_category)
            })
            .or_else(|| {
                options
                    .iter()
                    .find(|option| option.category.is_none() && Self::is_thinking_id(&option.id))
            })
    }

    /// Finds a mode option in `options`, preferring an explicit mode category
    /// and falling back to an uncategorized mode identifier.
    #[must_use]
    pub fn find_mode_option(options: &[Self]) -> Option<&Self> {
        options
            .iter()
            .find(|option| option.category.as_ref().is_some_and(Self::is_mode_category))
            .or_else(|| {
                options
                    .iter()
                    .find(|option| option.category.is_none() && Self::is_mode_id(&option.id))
            })
    }
}

/// Finds a model option, preferring explicit categories and then uncategorized
/// model identifiers.
#[must_use]
pub fn find_model_option(options: &[HarnessOption]) -> Option<&HarnessOption> {
    HarnessOption::find_model_option(options)
}

/// Finds a thinking option, preferring explicit categories and then
/// uncategorized thinking identifiers.
#[must_use]
pub fn find_thinking_option(options: &[HarnessOption]) -> Option<&HarnessOption> {
    HarnessOption::find_thinking_option(options)
}

/// Finds a mode option, preferring explicit categories and then uncategorized
/// mode identifiers.
#[must_use]
pub fn find_mode_option(options: &[HarnessOption]) -> Option<&HarnessOption> {
    HarnessOption::find_mode_option(options)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn option(id: &str, category: Option<OptionCategory>) -> HarnessOption {
        HarnessOption {
            id: id.to_owned(),
            name: id.to_owned(),
            description: None,
            category,
            kind: OptionKind::Boolean { value: false },
        }
    }

    #[test]
    fn slice_finders_prefer_explicit_categories_over_earlier_ids() {
        let options = vec![
            option("model", None),
            option("effort", None),
            option("mode", None),
            option("primary-model", Some(OptionCategory::Model)),
            option("reasoning", Some(OptionCategory::ThoughtLevel)),
            option("access", Some(OptionCategory::Mode)),
        ];
        assert_eq!(
            HarnessOption::find_model_option(&options).map(|found| found.id.as_str()),
            Some("primary-model")
        );
        assert_eq!(
            HarnessOption::find_thinking_option(&options).map(|found| found.id.as_str()),
            Some("reasoning")
        );
        assert_eq!(
            HarnessOption::find_mode_option(&options).map(|found| found.id.as_str()),
            Some("access")
        );
    }

    #[test]
    fn classification_falls_back_to_ids_only_without_a_category() {
        assert!(option("model", None).is_model());
        assert!(option("thinking", None).is_thinking());
        assert!(option("mode", None).is_mode());
        assert!(!option("model", Some(OptionCategory::Other("x".into()))).is_model());
        assert!(option("anything", Some(OptionCategory::Model)).is_model());
        assert!(option("anything", Some(OptionCategory::ThoughtLevel)).is_thinking());
        assert!(option("anything", Some(OptionCategory::Mode)).is_mode());
    }

    #[test]
    fn reserved_ids_and_categories_are_classified_consistently() {
        for id in [
            "model",
            "mode",
            "thought_level",
            "reasoning_effort",
            "effort",
            "thinking",
        ] {
            assert!(HarnessOption::is_reserved_id(id), "{id}");
            assert!(option(id, None).is_reserved(), "{id}");
        }
        assert!(!HarnessOption::is_reserved_id("speed"));
        assert!(option("speed", Some(OptionCategory::Model)).is_reserved());
        assert!(option("speed", Some(OptionCategory::ThoughtLevel)).is_reserved());
        assert!(option("speed", Some(OptionCategory::Mode)).is_reserved());
        assert!(!option("speed", Some(OptionCategory::Other("speed".into()))).is_reserved());
    }
}
