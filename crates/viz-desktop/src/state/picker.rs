//! Pure derivations for runner configuration options: option roles, whose
//! options the picker edits, and a model's thinking levels and labels.

use std::borrow::Cow;

pub use viz_client::options::{
    ModelLevels, OptionRole, choice_group, model_name, provider_name, sentence_label,
    thinking_label,
};
use viz_client::{
    options::select_option,
    protocol::{ConfigOption, OptionValue, ThreadId},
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
    /// Effective value of `option`: the draft's choice if any, else the
    /// catalog's.
    #[must_use]
    pub fn value(self, option: &'a ConfigOption) -> Cow<'a, OptionValue> {
        match self {
            Self::Home | Self::Thread(_) => Cow::Borrowed(&option.value),
            Self::Draft(thread) => thread.launch.value(option),
        }
    }

    /// The thinking levels of the model this target uses.
    #[must_use]
    pub fn levels(self, options: &'a [ConfigOption]) -> Option<ModelLevels<'a>> {
        match self {
            Self::Draft(thread) => thread.launch.levels(options),
            Self::Home | Self::Thread(_) => {
                select_option(options, OptionRole::Thinking).map(ModelLevels::Current)
            }
        }
    }

    /// The selected level within `levels`.
    #[must_use]
    pub fn thinking(self, levels: ModelLevels<'a>) -> Option<&'a str> {
        match self {
            Self::Draft(thread) => thread.launch.thinking_in(levels),
            Self::Home | Self::Thread(_) => levels.value(None),
        }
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
        let model = select_option(options, OptionRole::Model);
        let levels = target
            .levels(options)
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
        let model = self.model?;
        match self.target {
            OptionTarget::Draft(thread) => thread.launch.model.as_deref(),
            OptionTarget::Home | OptionTarget::Thread(_) => None,
        }
        .or(match &model.value {
            OptionValue::Select(value) => Some(value),
            OptionValue::Boolean(_) => None,
        })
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
        let value = self.target.thinking(levels)?;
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
