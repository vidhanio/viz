//! Catalog-validated picker construction for harness, model, thinking,
//! custom harness options, and pending draft attachments.

use std::collections::BTreeMap;

use viz_app::{
    EnvId, ThreadKey,
    protocol::{
        HarnessInfo, HarnessOption, HarnessProbeState, Knowledge, OptionCategory, OptionChoice,
        OptionKind, OptionValue, ThreadSettings,
    },
};

use crate::{
    attach::{AttachmentMeta, format_size},
    dialog::Item,
};

/// Which composer draft a picker or command writes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftTarget {
    /// An active thread's saved draft and thread settings.
    Thread(ThreadKey),
    /// The new-thread draft for one environment.
    New(EnvId),
}

impl DraftTarget {
    /// Environment owning the target draft.
    #[must_use]
    pub const fn env(&self) -> &EnvId {
        match self {
            Self::Thread(key) => &key.env,
            Self::New(env) => env,
        }
    }
}

/// Pending settings applied to the next `thread.launch` from a new draft.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewThreadSettings {
    pub harness: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub options: BTreeMap<String, OptionValue>,
}

impl NewThreadSettings {
    /// Desired settings carried into `thread.launch`.
    #[must_use]
    pub fn thread_settings(&self) -> ThreadSettings {
        ThreadSettings {
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            options: self.options.clone(),
        }
    }
}

/// Action selected from one catalog picker dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerAction {
    ChooseHarness {
        target: DraftTarget,
        harness: String,
    },
    ChooseModel {
        target: DraftTarget,
        model: Option<String>,
    },
    ChooseThinking {
        target: DraftTarget,
        thinking: Option<String>,
    },
    ChooseOption {
        target: DraftTarget,
        id: String,
        value: OptionValue,
    },
    OpenHarnessPicker {
        target: DraftTarget,
    },
    OpenThinkingPicker {
        target: DraftTarget,
    },
    OpenOptionsPicker {
        target: DraftTarget,
    },
    OpenOptionChoices {
        target: DraftTarget,
        id: String,
    },
    RefreshCatalog {
        env: EnvId,
    },
    DetachAttachment {
        target: DraftTarget,
        index: usize,
    },
    Noop,
}

/// The active harness from a catalog, falling back to the default harness.
#[must_use]
pub fn effective_harness<'a>(
    harnesses: &'a [HarnessInfo],
    selected: Option<&str>,
) -> Option<&'a HarnessInfo> {
    selected
        .and_then(|id| harnesses.iter().find(|harness| harness.id == id))
        .or_else(|| harnesses.iter().find(|harness| harness.default))
        .or_else(|| harnesses.first())
}

/// The model-category option advertised by `harness`.
#[must_use]
pub fn model_option(harness: &HarnessInfo) -> Option<&HarnessOption> {
    model_option_in(&harness.options)
}

/// The model option in a raw option list, matching by category first and
/// reserved fallback ID second.
#[must_use]
pub fn model_option_in(options: &[HarnessOption]) -> Option<&HarnessOption> {
    category_or_id(options, &OptionCategory::Model, &["model"])
}

/// The thinking option in a raw option list, matching by category first and
/// reserved fallback IDs second.
#[must_use]
pub fn thinking_option_in(options: &[HarnessOption]) -> Option<&HarnessOption> {
    category_or_id(
        options,
        &OptionCategory::ThoughtLevel,
        &["thought_level", "reasoning_effort", "effort", "thinking"],
    )
}

fn category_or_id<'a>(
    options: &'a [HarnessOption],
    category: &OptionCategory,
    ids: &[&str],
) -> Option<&'a HarnessOption> {
    options
        .iter()
        .find(|option| option.category.as_ref() == Some(category))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.category.is_none() && ids.contains(&option.id.as_str()))
        })
}

/// Whether `option` is reserved by model/thinking/mode controls.
#[must_use]
pub fn is_reserved_option(option: &HarnessOption) -> bool {
    matches!(
        option.category,
        Some(OptionCategory::Model | OptionCategory::ThoughtLevel | OptionCategory::Mode)
    ) || matches!(
        option.id.as_str(),
        "model" | "mode" | "thought_level" | "reasoning_effort" | "effort" | "thinking"
    )
}

/// Effective model for a harness and optional explicit override.
#[must_use]
pub fn effective_model(harness: Option<&HarnessInfo>, explicit: Option<&str>) -> Option<String> {
    explicit.map(str::to_owned).or_else(|| {
        let option = model_option(harness?)?;
        match &option.kind {
            OptionKind::Select { value, .. } => Some(value.clone()),
            OptionKind::Boolean { .. } => None,
        }
    })
}

/// Live session's active model from its advertised config options.
#[must_use]
pub fn live_active_model(live_options: &[HarnessOption]) -> Option<String> {
    let option = model_option_in(live_options)?;
    match &option.kind {
        OptionKind::Select { value, .. } => Some(value.clone()),
        OptionKind::Boolean { .. } => None,
    }
}

/// Catalog thinking knowledge for one model, consulting live-session options
/// only when the live session is actually running the requested model.
#[must_use]
pub fn thinking_choices(
    harness: Option<&HarnessInfo>,
    model: Option<&str>,
    live_options: &[HarnessOption],
) -> Knowledge<Vec<OptionChoice>> {
    let live_matches = model.is_some() && live_active_model(live_options).as_deref() == model;
    if live_matches && let Some(option) = thinking_option_in(live_options) {
        match &option.kind {
            OptionKind::Select { choices, .. } if !choices.is_empty() => {
                return Knowledge::Known(choices.clone());
            }
            OptionKind::Boolean { .. } => return Knowledge::Unsupported,
            OptionKind::Select { .. } => {}
        }
    }
    let Some((harness, model)) = harness.zip(model) else {
        return Knowledge::Unknown;
    };
    harness
        .model_thinking
        .get(model)
        .cloned()
        .unwrap_or(Knowledge::Unknown)
}

/// Human-readable probe badge with failure/auth reason when present.
#[must_use]
pub fn probe_badge(state: &HarnessProbeState) -> String {
    match state {
        HarnessProbeState::Unprobed => "Unprobed".into(),
        HarnessProbeState::Probing => "Probing".into(),
        HarnessProbeState::Ready => "✓ Ready".into(),
        HarnessProbeState::Stale { message } => format!("! Stale: {}", message.trim()),
        HarnessProbeState::NeedsAuth { message } => format!("? NeedsAuth: {}", message.trim()),
        HarnessProbeState::Unavailable { message } => {
            format!("✗ Unavailable: {}", message.trim())
        }
    }
}

/// Harness picker rows with probe badges, reasons, current check, and a
/// catalog refresh action.
#[must_use]
pub fn harness_picker_items(
    harnesses: &[HarnessInfo],
    current: Option<&str>,
    target: &DraftTarget,
    env: &EnvId,
) -> Vec<Item<PickerAction>> {
    let effective_current = current.or_else(|| {
        harnesses
            .iter()
            .find(|harness| harness.default)
            .map(|harness| harness.id.as_str())
    });
    let mut items = Vec::new();
    for harness in harnesses {
        let is_current = effective_current == Some(harness.id.as_str());
        let name = if harness.name.trim().is_empty() {
            harness.id.clone()
        } else {
            format!("{} ({})", harness.name.trim(), harness.id)
        };
        let badge = probe_badge(&harness.probe_state);
        let hint = if is_current {
            format!("✓ current · {badge}")
        } else {
            badge
        };
        items.push(Item {
            group: "Harnesses",
            label: name,
            hint,
            value: PickerAction::ChooseHarness {
                target: target.clone(),
                harness: harness.id.clone(),
            },
        });
    }
    items.push(Item {
        group: "Catalog",
        label: "Refresh catalog".into(),
        hint: "re-probe configured harnesses".into(),
        value: PickerAction::RefreshCatalog { env: env.clone() },
    });
    items
}

/// Model picker rows for the selected harness, plus harness switch, thinking,
/// and custom option entry points.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "model picker rows include default, choices with descriptions, and subpicker entries"
)]
pub fn model_picker_items(
    harness: Option<&HarnessInfo>,
    current_model: Option<&str>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    let default_model = harness.and_then(|info| {
        let option = model_option(info)?;
        match &option.kind {
            OptionKind::Select { value, .. } => Some(value.as_str()),
            OptionKind::Boolean { .. } => None,
        }
    });
    let effective = current_model.or(default_model);
    let default_hint = match (current_model, default_model) {
        (None, Some(value)) => format!("✓ current · harness default {value}"),
        (None, None) => "✓ current · harness default".into(),
        (Some(_), Some(value)) => format!("clear override · default {value}"),
        (Some(_), None) => "clear explicit override".into(),
    };
    let mut items = vec![Item {
        group: "Models",
        label: "Default".into(),
        hint: default_hint,
        value: PickerAction::ChooseModel {
            target: target.clone(),
            model: None,
        },
    }];
    let choices = harness
        .and_then(model_option)
        .and_then(|option| match &option.kind {
            OptionKind::Select { choices, .. } => Some(choices.clone()),
            OptionKind::Boolean { .. } => None,
        })
        .unwrap_or_default();
    if choices.is_empty() {
        items.push(Item {
            group: "Models",
            label: "No models advertised".into(),
            hint: "harness catalog offers no model choices".into(),
            value: PickerAction::Noop,
        });
    }
    for choice in choices {
        let label = choice_label(&choice);
        let mut hint_parts = Vec::new();
        if effective == Some(choice.value.as_str()) {
            hint_parts.push("✓ current".to_owned());
        }
        if label != choice.value {
            hint_parts.push(choice.value.clone());
        }
        if let Some(description) = choice
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            hint_parts.push(description.to_owned());
        }
        items.push(Item {
            group: "Models",
            label,
            hint: hint_parts.join(" · "),
            value: PickerAction::ChooseModel {
                target: target.clone(),
                model: Some(choice.value),
            },
        });
    }
    items.extend([
        Item {
            group: "Harness",
            label: "Switch harness…".into(),
            hint: "choose a different harness".into(),
            value: PickerAction::OpenHarnessPicker {
                target: target.clone(),
            },
        },
        Item {
            group: "Harness",
            label: "Thinking level…".into(),
            hint: "choose the thinking level".into(),
            value: PickerAction::OpenThinkingPicker {
                target: target.clone(),
            },
        },
        Item {
            group: "Harness",
            label: "Custom options…".into(),
            hint: "configure harness-specific options".into(),
            value: PickerAction::OpenOptionsPicker {
                target: target.clone(),
            },
        },
    ]);
    items
}

/// Thinking-level rows from catalog knowledge or live session options.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "thinking picker rows cover known choices, unsupported status, and unknown refresh state"
)]
pub fn thinking_picker_items(
    harness: Option<&HarnessInfo>,
    model: Option<&str>,
    current_thinking: Option<&str>,
    live_options: &[HarnessOption],
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    match thinking_choices(harness, model, live_options) {
        Knowledge::Known(choices) => {
            let mut items = vec![Item {
                group: "Thinking",
                label: "Default".into(),
                hint: if current_thinking.is_none() {
                    "✓ current · model default".into()
                } else {
                    "clear explicit override".into()
                },
                value: PickerAction::ChooseThinking {
                    target: target.clone(),
                    thinking: None,
                },
            }];
            for choice in choices {
                let label = choice_label(&choice);
                let mut hint_parts = Vec::new();
                if current_thinking == Some(choice.value.as_str()) {
                    hint_parts.push("✓ current".to_owned());
                }
                if label != choice.value {
                    hint_parts.push(choice.value.clone());
                }
                if let Some(description) = choice
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    hint_parts.push(description.to_owned());
                }
                items.push(Item {
                    group: "Thinking",
                    label,
                    hint: hint_parts.join(" · "),
                    value: PickerAction::ChooseThinking {
                        target: target.clone(),
                        thinking: Some(choice.value),
                    },
                });
            }
            items
        }
        Knowledge::Unsupported => vec![Item {
            group: "Thinking",
            label: "No thinking levels".into(),
            hint: format!(
                "model {} does not expose thinking levels",
                model.unwrap_or("(default)")
            ),
            value: PickerAction::Noop,
        }],
        Knowledge::Unknown => vec![
            Item {
                group: "Status",
                label: "Thinking level unknown".into(),
                hint: model.map_or_else(
                    || "no model selected".to_owned(),
                    |value| format!("model {value} is not discovered yet"),
                ),
                value: PickerAction::Noop,
            },
            Item {
                group: "Catalog",
                label: "Refresh catalog".into(),
                hint: "re-probe harnesses (HarnessesRefresh)".into(),
                value: PickerAction::RefreshCatalog {
                    env: target.env().clone(),
                },
            },
        ],
    }
}

/// Non-reserved custom option rows for the target harness.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "custom option rows format select, boolean, and text fallback entries in one builder"
)]
pub fn option_picker_items(
    harness: Option<&HarnessInfo>,
    current_options: &BTreeMap<String, OptionValue>,
    live_options: &[HarnessOption],
    target: &DraftTarget,
    env: &EnvId,
) -> Vec<Item<PickerAction>> {
    let options = harness
        .filter(|info| !info.options.is_empty())
        .map_or(live_options, |info| info.options.as_slice());
    let mut items = Vec::new();
    let mut custom_count = 0_usize;
    for option in options.iter().filter(|option| !is_reserved_option(option)) {
        custom_count = custom_count.saturating_add(1);
        let label = if option.name.trim().is_empty() {
            option.id.clone()
        } else {
            option.name.trim().to_owned()
        };
        let description = option
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let (hint, action) = match &option.kind {
            OptionKind::Select { value, choices } => {
                let current = current_options.get(&option.id).map_or_else(
                    || value.clone(),
                    |explicit| match explicit {
                        OptionValue::Select(selected) => selected.clone(),
                        OptionValue::Boolean(enabled) => enabled.to_string(),
                    },
                );
                let mut hint = if choices.is_empty() {
                    format!("{}={} · no choices", option.id, current)
                } else {
                    format!("{}={} · choose", option.id, current)
                };
                if let Some(description) = description {
                    hint.push_str(" · ");
                    hint.push_str(description);
                }
                let action = if choices.is_empty() {
                    PickerAction::Noop
                } else {
                    PickerAction::OpenOptionChoices {
                        target: target.clone(),
                        id: option.id.clone(),
                    }
                };
                (hint, action)
            }
            OptionKind::Boolean { value } => {
                let enabled =
                    current_options
                        .get(&option.id)
                        .map_or(*value, |explicit| match explicit {
                            OptionValue::Boolean(enabled) => *enabled,
                            OptionValue::Select(_) => *value,
                        });
                let mut hint = format!(
                    "{}={} · toggle",
                    option.id,
                    if enabled { "on" } else { "off" }
                );
                if let Some(description) = description {
                    hint.push_str(" · ");
                    hint.push_str(description);
                }
                (
                    hint,
                    PickerAction::ChooseOption {
                        target: target.clone(),
                        id: option.id.clone(),
                        value: OptionValue::Boolean(!enabled),
                    },
                )
            }
        };
        items.push(Item {
            group: "Options",
            label,
            hint,
            value: action,
        });
    }
    if custom_count == 0 {
        items.push(Item {
            group: "Options",
            label: "No custom options".into(),
            hint: "harness exposes no extra options".into(),
            value: PickerAction::Noop,
        });
    }
    items.push(Item {
        group: "Catalog",
        label: "Refresh catalog".into(),
        hint: "re-probe configured harnesses".into(),
        value: PickerAction::RefreshCatalog { env: env.clone() },
    });
    items
}

/// Nested choice rows for one select custom option.
#[must_use]
pub fn option_choice_items(
    option: &HarnessOption,
    current: Option<&OptionValue>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    let OptionKind::Select { value, choices } = &option.kind else {
        return Vec::new();
    };
    let current_value = current
        .and_then(|current| match current {
            OptionValue::Select(selected) => Some(selected.as_str()),
            OptionValue::Boolean(_) => None,
        })
        .unwrap_or(value.as_str());
    choices
        .iter()
        .map(|choice| {
            let label = choice_label(choice);
            let mut hint_parts = Vec::new();
            if current_value == choice.value {
                hint_parts.push("✓ current".to_owned());
            }
            if label != choice.value {
                hint_parts.push(choice.value.clone());
            }
            if let Some(description) = choice
                .description
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                hint_parts.push(description.to_owned());
            }
            Item {
                group: "Values",
                label,
                hint: hint_parts.join(" · "),
                value: PickerAction::ChooseOption {
                    target: target.clone(),
                    id: option.id.clone(),
                    value: OptionValue::Select(choice.value.clone()),
                },
            }
        })
        .collect()
}

/// Pending attachment rows for the `/detach` picker.
#[must_use]
pub fn attachment_picker_items(
    attachments: &[AttachmentMeta],
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| Item {
            group: "Attachments",
            label: attachment.name.clone(),
            hint: format!("{} · {}", format_size(attachment.size), attachment.mime),
            value: PickerAction::DetachAttachment {
                target: target.clone(),
                index,
            },
        })
        .collect()
}

fn choice_label(choice: &OptionChoice) -> String {
    if choice.name.trim().is_empty() {
        choice.value.clone()
    } else {
        choice.name.trim().to_owned()
    }
}

#[cfg(test)]
mod tests;
