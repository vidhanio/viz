//! Canonical ACP configuration-option classification and display labels shared
//! by viz clients.

use std::borrow::Cow;

pub use viz_protocol::OptionRole;
use viz_protocol::{ConfigOption, DependentOption, OptionChoice, OptionKind, OptionValue};

/// The select option of `role` in a harness or thread catalog.
#[must_use]
pub fn select_option(options: &[ConfigOption], role: OptionRole) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.role() == role && option.kind == OptionKind::Select)
}

/// A model's thinking levels: the catalog's own option for its current model,
/// or the levels reported for another model.
#[derive(Debug, Clone, Copy)]
pub enum ModelLevels<'a> {
    /// The catalog's thinking option.
    Current(&'a ConfigOption),
    /// Levels reported for a model the catalog is not currently set to.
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

    /// Whether `value` is offered by these levels.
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
        thinking_choice_label(self.name(), value, name)
    }

    /// The selected level: `chosen` when these levels offer it, else their
    /// own value.
    #[must_use]
    pub fn value(self, chosen: Option<&'a str>) -> Option<&'a str> {
        let own = match self {
            Self::Current(option) => &option.value,
            Self::Model(option) => &option.value,
        };
        let own = match own {
            OptionValue::Select(value) => Some(value.as_str()),
            OptionValue::Boolean(_) => None,
        };
        [chosen, own]
            .into_iter()
            .flatten()
            .find(|value| self.has(value))
    }
}

/// Sub-provider of a model choice: its group, else the prefix of a
/// `provider/model` value.
#[must_use]
pub fn choice_group(choice: &OptionChoice) -> Option<&str> {
    choice
        .group
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| choice.value.split_once('/').map(|(provider, _)| provider))
}

/// Display name for a model choice, falling back to its raw value.
#[must_use]
pub fn model_name(choice: &OptionChoice) -> &str {
    let label = choice.name.trim();
    if label.is_empty() {
        &choice.value
    } else {
        label
    }
}

/// Human-readable provider heading for a runner group id.
#[must_use]
pub fn provider_name(group: &str) -> Cow<'_, str> {
    let known = match group {
        "openai" => "OpenAI",
        "openai-codex" => "OpenAI Codex",
        "openrouter" => "OpenRouter",
        "xai" => "xAI",
        "deepseek" => "DeepSeek",
        "github-copilot" => "GitHub Copilot",
        "google-vertex" => "Google Vertex",
        "google-gemini-cli" => "Gemini CLI",
        "amazon-bedrock" => "Amazon Bedrock",
        "azure-openai-responses" => "Azure OpenAI",
        "huggingface" => "Hugging Face",
        "zai" => "Z.ai",
        "opencode" => "OpenCode",
        "opencode-go" => "OpenCode Go",
        label if label.chars().any(char::is_uppercase) => label,
        id if id.contains(['-', '_']) => {
            let mut words = String::with_capacity(id.len());
            for word in id.split(['-', '_']).filter(|word| !word.is_empty()) {
                if !words.is_empty() {
                    words.push(' ');
                }
                words.push_str(&sentence_label(word));
            }
            return Cow::Owned(words);
        }
        label => return sentence_label(label),
    };
    Cow::Borrowed(known)
}

/// Capitalizes an all-lowercase label.
#[must_use]
pub fn sentence_label(label: &str) -> Cow<'_, str> {
    let mut chars = label.chars();
    match chars.next() {
        Some(first) if first.is_lowercase() && !chars.clone().any(char::is_uppercase) => {
            Cow::Owned(first.to_uppercase().chain(chars).collect())
        }
        _ => Cow::Borrowed(label),
    }
}

/// Display label for a thinking level value or name.
#[must_use]
pub fn thinking_label(label: &str) -> Cow<'_, str> {
    if is_xhigh(label) {
        Cow::Borrowed("Xhigh")
    } else {
        sentence_label(label)
    }
}

/// Whether `label` names the extra-high tier, which always displays as `Xhigh`.
#[must_use]
pub fn is_xhigh(label: &str) -> bool {
    ["xhigh", "x-high", "extra-high", "extra high", "extra"]
        .iter()
        .any(|id| label.eq_ignore_ascii_case(id))
}

/// Removes a redundant option-name prefix from a choice label.
#[must_use]
pub fn thinking_choice_label<'a>(option_name: &str, value: &'a str, name: &'a str) -> Cow<'a, str> {
    let name = name
        .split_once(':')
        .filter(|(prefix, _)| prefix.trim().eq_ignore_ascii_case(option_name))
        .map_or(name, |(_, rest)| rest)
        .trim();
    if is_xhigh(value) || name.is_empty() {
        thinking_label(value)
    } else {
        thinking_label(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_thinking_and_provider_labels() {
        assert_eq!(thinking_label("extra-high"), "Xhigh");
        assert_eq!(thinking_label("high"), "High");
        assert_eq!(provider_name("openai-codex"), "OpenAI Codex");
        assert_eq!(provider_name("custom_vendor"), "Custom Vendor");
    }
}
