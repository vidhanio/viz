//! Catalog-validated picker rows for models, thinking levels, harness options,
//! and pending draft attachments.

use std::collections::BTreeMap;

use viz_app::{
    DraftTarget, EnvId,
    protocol::{
        HarnessInfo, HarnessOption, HarnessProbeState, Knowledge, OptionChoice, OptionKind,
        OptionValue, ThreadSettings,
    },
};

use crate::{
    attach::{AttachmentMeta, format_size},
    dialog::{Item, SelectDialog},
};

/// Settings carried by new threads in one environment until changed again.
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
    ChooseModel {
        target: DraftTarget,
        harness: String,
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
}

/// What a catalog dialog lists, so it can be projected again when the catalog
/// changes underneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogKind {
    Models(DraftTarget),
    Thinking {
        target: DraftTarget,
        /// Why the last discovery failed, if it did.
        failure: Option<String>,
    },
    Options(DraftTarget),
    OptionChoices {
        target: DraftTarget,
        id: String,
    },
    Attachments(DraftTarget),
}

impl CatalogKind {
    #[must_use]
    pub const fn target(&self) -> &DraftTarget {
        match self {
            Self::Models(target)
            | Self::Options(target)
            | Self::Attachments(target)
            | Self::Thinking { target, .. }
            | Self::OptionChoices { target, .. } => target,
        }
    }
}

#[derive(Debug)]
pub struct CatalogDialog {
    pub kind: CatalogKind,
    pub select: SelectDialog<PickerAction>,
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

/// The model option in a raw option list, matching by category first and
/// reserved fallback ID second.
#[must_use]
pub fn model_option_in(options: &[HarnessOption]) -> Option<&HarnessOption> {
    HarnessOption::find_model_option(options)
}

/// The thinking option in a raw option list, matching by category first and
/// reserved fallback IDs second.
#[must_use]
pub fn thinking_option_in(options: &[HarnessOption]) -> Option<&HarnessOption> {
    HarnessOption::find_thinking_option(options)
}

fn model_choices(harness: &HarnessInfo) -> &[OptionChoice] {
    match model_option_in(&harness.options).map(|option| &option.kind) {
        Some(OptionKind::Select { choices, .. }) => choices,
        Some(OptionKind::Boolean { .. }) | None => &[],
    }
}

/// Effective model for a harness and optional explicit override.
#[must_use]
pub fn effective_model(harness: Option<&HarnessInfo>, explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::to_owned)
        .or_else(|| live_active_model(&harness?.options))
}

/// Live session's active model from its advertised config options.
#[must_use]
pub fn live_active_model(live_options: &[HarnessOption]) -> Option<String> {
    match &model_option_in(live_options)?.kind {
        OptionKind::Select { value, .. } => Some(value.clone()),
        OptionKind::Boolean { .. } => None,
    }
}

/// Human name of `model` on `harness`, falling back to its raw ID.
#[must_use]
pub fn model_name(harness: Option<&HarnessInfo>, model: &str) -> String {
    harness
        .into_iter()
        .flat_map(model_choices)
        .find(|choice| choice.value == model)
        .map_or_else(|| model.to_owned(), choice_label)
}

/// Human name of `harness`.
#[must_use]
pub fn harness_name(harness: &HarnessInfo) -> &str {
    match harness.name.trim() {
        "" => &harness.id,
        name => name,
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

/// Why `state` keeps a harness from being used, in two or three words.
#[must_use]
pub const fn harness_problem(state: &HarnessProbeState) -> Option<&'static str> {
    match state {
        HarnessProbeState::Unprobed
        | HarnessProbeState::Probing
        | HarnessProbeState::Ready
        | HarnessProbeState::Stale { .. } => None,
        HarnessProbeState::NeedsAuth { .. } => Some("Sign in required"),
        HarnessProbeState::Unavailable { .. } => Some("Unavailable"),
    }
}

/// Every harness's models in one list, the current harness first. A harness
/// that cannot offer models gets one row that retries it.
#[must_use]
pub fn model_picker_items(
    harnesses: &[HarnessInfo],
    current: Option<&HarnessInfo>,
    current_model: Option<&str>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    let effective = effective_model(current, current_model);
    let is_current = |harness: &HarnessInfo| current.is_some_and(|info| info.id == harness.id);
    let mut ordered: Vec<&HarnessInfo> = harnesses.iter().collect();
    ordered.sort_by_key(|harness| !is_current(harness));
    let mut items = Vec::new();
    for harness in ordered {
        let group = harness_name(harness).to_owned();
        let choices = model_choices(harness);
        let retry = |label: &'static str| {
            Item::new(
                group.clone(),
                label,
                PickerAction::RefreshCatalog {
                    env: target.env().clone(),
                },
            )
            .hint("retry")
        };
        if let Some(problem) = harness_problem(&harness.probe_state) {
            items.push(retry(problem));
            continue;
        }
        let choose = |model: Option<String>| PickerAction::ChooseModel {
            target: target.clone(),
            harness: harness.id.clone(),
            model,
        };
        if choices.is_empty() {
            items.push(match &harness.probe_state {
                HarnessProbeState::Unprobed | HarnessProbeState::Probing => retry("Loading…"),
                HarnessProbeState::Stale { .. } => retry("Unavailable"),
                _ => {
                    Item::new(group, "Default model", choose(None)).current_if(is_current(harness))
                }
            });
            continue;
        }
        items.extend(choices.iter().map(|choice| {
            Item::new(
                group.clone(),
                choice_label(choice),
                choose(Some(choice.value.clone())),
            )
            .hint(description(choice.description.as_deref()))
            .current_if(is_current(harness) && effective.as_deref() == Some(choice.value.as_str()))
        }));
    }
    items
}

/// The model's default plus each level it offers.
#[must_use]
pub fn thinking_picker_items(
    choices: &[OptionChoice],
    current: Option<&str>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    let choose = |thinking: Option<String>| PickerAction::ChooseThinking {
        target: target.clone(),
        thinking,
    };
    let mut items = vec![Item::new("", "Default", choose(None)).current_if(current.is_none())];
    items.extend(choices.iter().map(|choice| {
        Item::new("", choice_label(choice), choose(Some(choice.value.clone())))
            .hint(description(choice.description.as_deref()))
            .current_if(current == Some(choice.value.as_str()))
    }));
    items
}

/// The level after `current`, wrapping back to the model's default.
#[must_use]
pub fn next_thinking(choices: &[OptionChoice], current: Option<&str>) -> Option<String> {
    let next = current.map_or(0, |current| {
        choices
            .iter()
            .position(|choice| choice.value == current)
            .map_or(0, |index| index + 1)
    });
    choices.get(next).map(|choice| choice.value.clone())
}

/// Non-reserved options the target harness exposes, with their live values.
#[must_use]
pub fn option_picker_items(
    options: &[HarnessOption],
    current_options: &BTreeMap<String, OptionValue>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    options
        .iter()
        .filter(|option| !option.is_reserved())
        .filter_map(|option| {
            let label = match option.name.trim() {
                "" => option.id.clone(),
                name => name.to_owned(),
            };
            let current = current_options.get(&option.id);
            let (hint, action) = match &option.kind {
                OptionKind::Select { choices, .. } if choices.is_empty() => return None,
                OptionKind::Select { value, choices } => {
                    let selected = selected_choice(current, value);
                    let name = choices
                        .iter()
                        .find(|choice| choice.value == selected)
                        .map_or_else(|| selected.to_owned(), choice_label);
                    (
                        name,
                        PickerAction::OpenOptionChoices {
                            target: target.clone(),
                            id: option.id.clone(),
                        },
                    )
                }
                OptionKind::Boolean { value } => {
                    let enabled = match current {
                        Some(OptionValue::Boolean(enabled)) => *enabled,
                        Some(OptionValue::Select(_)) | None => *value,
                    };
                    (
                        if enabled { "on" } else { "off" }.to_owned(),
                        PickerAction::ChooseOption {
                            target: target.clone(),
                            id: option.id.clone(),
                            value: OptionValue::Boolean(!enabled),
                        },
                    )
                }
            };
            Some(Item::new("", label, action).hint(hint))
        })
        .collect()
}

/// Choice rows for one select option.
#[must_use]
pub fn option_choice_items(
    option: &HarnessOption,
    current: Option<&OptionValue>,
    target: &DraftTarget,
) -> Vec<Item<PickerAction>> {
    let OptionKind::Select { value, choices } = &option.kind else {
        return Vec::new();
    };
    let current = selected_choice(current, value);
    choices
        .iter()
        .map(|choice| {
            Item::new(
                "",
                choice_label(choice),
                PickerAction::ChooseOption {
                    target: target.clone(),
                    id: option.id.clone(),
                    value: OptionValue::Select(choice.value.clone()),
                },
            )
            .hint(description(choice.description.as_deref()))
            .current_if(current == choice.value)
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
        .map(|(index, attachment)| {
            Item::new(
                "",
                attachment.name.clone(),
                PickerAction::DetachAttachment {
                    target: target.clone(),
                    index,
                },
            )
            .hint(format_size(attachment.size))
        })
        .collect()
}

fn selected_choice<'a>(current: Option<&'a OptionValue>, default: &'a str) -> &'a str {
    match current {
        Some(OptionValue::Select(selected)) => selected,
        Some(OptionValue::Boolean(_)) | None => default,
    }
}

fn description(text: Option<&str>) -> &str {
    text.unwrap_or_default().trim()
}

fn choice_label(choice: &OptionChoice) -> String {
    match choice.name.trim() {
        "" => choice.value.clone(),
        name => name.to_owned(),
    }
}

#[cfg(test)]
mod tests;
