//! Canonical ACP configuration-option classification and display labels shared
//! by viz clients.

use std::borrow::Cow;

use viz_protocol::{ConfigOption, OptionChoice};

/// Semantic role of a runner configuration option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionRole {
    /// Model selector.
    Model,
    /// Reasoning / thinking effort level.
    Thinking,
    /// Mode or permission policy hidden from general settings.
    Hidden,
    /// Additional runner-specific option shown under general settings.
    Other,
}

/// Classifies an ACP option category string into its [`OptionRole`].
#[must_use]
pub fn category_role(category: Option<&str>) -> OptionRole {
    match category {
        Some("model") => OptionRole::Model,
        Some("thought_level" | "effort") => OptionRole::Thinking,
        Some("mode" | "permission" | "permissions") => OptionRole::Hidden,
        _ => OptionRole::Other,
    }
}

/// Classifies `option` by its ACP category.
#[must_use]
pub fn option_role(option: &ConfigOption) -> OptionRole {
    category_role(option.category.as_deref())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_option_categories() {
        assert_eq!(category_role(Some("model")), OptionRole::Model);
        assert_eq!(category_role(Some("thought_level")), OptionRole::Thinking);
        assert_eq!(category_role(Some("effort")), OptionRole::Thinking);
        assert_eq!(category_role(Some("mode")), OptionRole::Hidden);
        assert_eq!(category_role(Some("permission")), OptionRole::Hidden);
        assert_eq!(category_role(Some("permissions")), OptionRole::Hidden);
        assert_eq!(category_role(Some("speed")), OptionRole::Other);
        assert_eq!(category_role(None), OptionRole::Other);
    }

    #[test]
    fn formats_thinking_and_provider_labels() {
        assert_eq!(thinking_label("extra-high"), "Xhigh");
        assert_eq!(thinking_label("high"), "High");
        assert_eq!(provider_name("openai-codex"), "OpenAI Codex");
        assert_eq!(provider_name("custom_vendor"), "Custom Vendor");
    }
}
