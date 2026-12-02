//! Pure derivations for runner configuration options: option roles, whose
//! options the picker edits, and a model's thinking levels and labels.

use std::borrow::Cow;

pub use viz_client::options::{
    OptionRole, choice_group, is_xhigh, model_name, option_role, provider_name, sentence_label,
    thinking_label,
};
use viz_client::protocol::{
    ConfigOption, DependentOption, Harness, OptionKind, OptionValue, ThreadId,
};

use super::NewThread;

/// Whose options the composer shows: the Home composer, a fresh draft, or an
/// open thread.
#[derive(Debug, Clone, Copy)]
pub enum OptionTarget<'a> {
    /// Connected Home composer before a draft has been materialized.
    Home,
    /// Local unsent draft (options sent on launch).
    Draft(&'a NewThread),
    /// Existing server thread (options applied via `thread.configure`).
    Thread(ThreadId),
}

impl<'a> OptionTarget<'a> {
    /// Effective value of `option`: draft override if present, else runner's.
    #[must_use]
    pub fn value(self, option: &'a ConfigOption) -> &'a OptionValue {
        match self {
            Self::Home | Self::Thread(_) => &option.value,
            Self::Draft(thread) => thread.options.get(&option.id).unwrap_or(&option.value),
        }
    }
}

/// Thinking levels: the runner's own option for its current model, or the
/// levels reported for another model a draft picked.
#[derive(Debug, Clone, Copy)]
pub enum ModelLevels<'a> {
    /// Runner's current thinking option.
    Current(&'a ConfigOption),
    /// Model-dependent thinking levels cached in the catalog.
    Model(&'a DependentOption),
}

impl<'a> ModelLevels<'a> {
    /// Option identifier sent to `thread.configure`.
    #[must_use]
    pub fn id(self) -> &'a str {
        match self {
            Self::Current(option) => &option.id,
            Self::Model(option) => &option.id,
        }
    }

    /// Human-readable option name.
    #[must_use]
    pub fn name(self) -> &'a str {
        match self {
            Self::Current(option) => &option.name,
            Self::Model(option) => &option.name,
        }
    }

    /// Available `(value, name)` pairs.
    pub fn choices(self) -> impl ExactSizeIterator<Item = (&'a str, &'a str)> {
        let len = match self {
            Self::Current(option) => option.choices.len(),
            Self::Model(option) => option.choices.len(),
        };
        (0..len).map(move |index| match self {
            Self::Current(option) => {
                let choice = &option.choices[index];
                (choice.value.as_str(), choice.name.as_str())
            }
            Self::Model(option) => {
                let choice = &option.choices[index];
                (choice.value.as_str(), choice.name.as_str())
            }
        })
    }

    /// Whether `value` is offered by this level list.
    #[must_use]
    pub fn has(self, value: &str) -> bool {
        self.choices().any(|(choice, _)| choice == value)
    }

    /// Display label for `value`.
    #[must_use]
    pub fn label(self, value: &'a str) -> Cow<'a, str> {
        self.choices()
            .find(|(choice, _)| *choice == value)
            .map_or_else(
                || thinking_label(value),
                |(_, name)| self.choice_label(value, name),
            )
    }

    /// Cleans a runner choice label, stripping redundant option-name prefixes.
    #[must_use]
    pub fn choice_label(self, value: &'a str, name: &'a str) -> Cow<'a, str> {
        let name = name
            .split_once(':')
            .filter(|(prefix, _)| prefix.trim().eq_ignore_ascii_case(self.name()))
            .map_or(name, |(_, rest)| rest)
            .trim();
        if is_xhigh(value) || name.is_empty() {
            thinking_label(value)
        } else {
            thinking_label(name)
        }
    }

    /// Selected level: draft's override when valid for this model, else the
    /// runner's current value.
    #[must_use]
    pub fn value(self, target: OptionTarget<'a>) -> Option<&'a str> {
        let own = match self {
            Self::Current(option) => &option.value,
            Self::Model(option) => &option.value,
        };
        let chosen = match target {
            OptionTarget::Draft(thread) => thread.options.get(self.id()),
            OptionTarget::Home | OptionTarget::Thread(_) => None,
        };
        [chosen, Some(own)]
            .into_iter()
            .flatten()
            .find_map(|value| match value {
                OptionValue::Select(value) if self.has(value) => Some(value.as_str()),
                _ => None,
            })
    }
}

/// Derived model and thinking picker projection for a draft or thread.
#[derive(Debug)]
pub struct ModelPicker<'a> {
    /// Option owner target.
    pub target: OptionTarget<'a>,
    /// Model option, if advertised.
    pub model: Option<&'a ConfigOption>,
    /// Thinking-levels option for the selected model, if more than one choice.
    pub levels: Option<ModelLevels<'a>>,
}

impl<'a> ModelPicker<'a> {
    /// Builds a picker projection when `options` contain a model or thinking
    /// selector.
    #[must_use]
    pub fn new(target: OptionTarget<'a>, options: &'a [ConfigOption]) -> Option<Self> {
        let find = |wanted: OptionRole| {
            options
                .iter()
                .find(|option| option_role(option) == wanted && option.kind == OptionKind::Select)
        };
        let model = find(OptionRole::Model);
        let thinking = find(OptionRole::Thinking).map(ModelLevels::Current);
        let levels = match (target, model) {
            (OptionTarget::Draft(_), Some(model)) => match target.value(model) {
                OptionValue::Select(value) if *target.value(model) != model.value => model
                    .choices
                    .iter()
                    .find(|choice| choice.value == *value)
                    .and_then(|choice| choice.thinking.as_ref())
                    .map(ModelLevels::Model),
                _ => thinking,
            },
            _ => thinking,
        }
        .filter(|levels| levels.choices().len() > 1);
        (model.is_some() || levels.is_some()).then_some(Self {
            target,
            model,
            levels,
        })
    }

    /// Currently selected model wire value.
    #[must_use]
    pub fn model_value(&self) -> Option<&'a str> {
        match self.model.map(|model| self.target.value(model)) {
            Some(OptionValue::Select(value)) => Some(value),
            _ => None,
        }
    }

    /// Currently selected model display name.
    #[must_use]
    pub fn model_label(&self) -> Option<&'a str> {
        self.model.zip(self.model_value()).map(|(model, value)| {
            model
                .choices
                .iter()
                .find(|choice| choice.value == value)
                .map_or(value, model_name)
        })
    }

    /// Selected thinking level `(levels, label)`.
    #[must_use]
    pub fn level_selection(&self) -> Option<(ModelLevels<'a>, Cow<'a, str>)> {
        let levels = self.levels?;
        let value = levels.value(self.target)?;
        Some((levels, levels.label(value)))
    }

    /// Accessible trigger label combining model name and thinking level.
    #[must_use]
    pub fn label(&self) -> Cow<'a, str> {
        let model = self.model_label();
        let level = self.level_selection();
        match (model, level) {
            (Some(model), Some((_, level))) => Cow::Owned(format!("{model} · {level}")),
            (Some(model), None) => Cow::Borrowed(model),
            (None, Some((levels, level))) => {
                Cow::Owned(format!("{} · {level}", sentence_label(levels.name())))
            }
            (None, None) => Cow::Borrowed("Model"),
        }
    }
}

/// Whether `harness` has not yet reported thinking levels for `value`.
#[must_use]
pub fn unseen_model_levels(harness: &Harness, id: &str, value: &str) -> bool {
    harness
        .options
        .iter()
        .find(|option| option.id == id)
        .and_then(|model| model.choices.iter().find(|choice| choice.value == value))
        .is_some_and(|choice| {
            choice.value != harness_option_value(harness, id) && choice.thinking.is_none()
        })
}

fn harness_option_value<'a>(harness: &'a Harness, id: &str) -> &'a str {
    harness
        .options
        .iter()
        .find(|option| option.id == id)
        .and_then(|option| match &option.value {
            OptionValue::Select(value) => Some(value.as_str()),
            OptionValue::Boolean(_) => None,
        })
        .unwrap_or_default()
}

/// Option ids under which a draft may store thinking levels for `harness`.
#[must_use]
pub fn thinking_ids(harness: &Harness) -> Vec<String> {
    harness
        .options
        .iter()
        .flat_map(|option| match option_role(option) {
            OptionRole::Thinking => vec![option.id.clone()],
            OptionRole::Model => option
                .choices
                .iter()
                .filter_map(|choice| choice.thinking.as_ref().map(|levels| levels.id.clone()))
                .collect(),
            OptionRole::Hidden | OptionRole::Other => Vec::new(),
        })
        .collect()
}
