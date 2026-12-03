//! Canonical ACP configuration-option classification and display labels shared
//! by viz clients.

use std::borrow::Cow;

pub use viz_protocol::OptionRole;
use viz_protocol::{ConfigOption, Harness, OptionChoice};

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

/// Copies known model-specific effort options that a refreshed catalog omitted.
pub fn retain_model_effort(target: &mut [ConfigOption], source: &[ConfigOption]) {
    for option in target
        .iter_mut()
        .filter(|option| option.role() == OptionRole::Model)
    {
        let Some(previous) = source.iter().find(|previous| previous.id == option.id) else {
            continue;
        };
        for choice in option
            .choices
            .iter_mut()
            .filter(|choice| choice.thinking.is_none())
        {
            if let Some(prior) = previous
                .choices
                .iter()
                .find(|prior| prior.value == choice.value)
            {
                choice.thinking.clone_from(&prior.thinking);
            }
        }
    }
}

/// Preserves learned model effort options while replacing the harness roster.
pub fn retain_harness_effort(target: &mut [Harness], source: &[Harness]) {
    for harness in target {
        if let Some(prior) = source.iter().find(|prior| prior.id == harness.id) {
            retain_model_effort(&mut harness.options, &prior.options);
        }
    }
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
