//! Harness catalog admission resolution and the single validated
//! [`ResolvedSettings`] token.

use std::collections::BTreeMap;

use viz_protocol::{
    HarnessOption, Knowledge, OptionChoice, OptionKind, OptionValue, ThreadSettings,
};

use super::{
    HarnessEntry, ResolvedSettings, SettingsError, is_reserved_option, is_reserved_option_id,
    model_option, thinking_option,
};

/// Result of validating settings against one ready catalog entry.
#[derive(Debug)]
pub enum Resolution {
    Admitted(ResolvedSettings),
    NeedsDiscovery {
        harness_id: String,
        model: String,
        effective: ThreadSettings,
    },
}

const RESERVED_OPTION_REASON: &str =
    "model, thinking, and mode options cannot be set as generic options";

/// Validates one ready catalog entry without performing discovery,
/// materializing concrete effective defaults for unset thread settings.
pub fn resolve_entry(
    harness_id: &str,
    defaults: &ThreadSettings,
    entry: &HarnessEntry,
    desired: &ThreadSettings,
) -> Result<Resolution, SettingsError> {
    let mut effective = desired.clone().or(defaults);
    let info = &entry.info;
    let model_option = model_option(&info.options);
    let advertised_model = entry
        .default_model
        .clone()
        .or_else(|| model_option.and_then(current_select_value));
    effective.model = effective.model.or(advertised_model);
    if let Some(model) = effective.model.as_deref() {
        let option = model_option.ok_or_else(|| {
            invalid(
                "model",
                format!("harness {harness_id} does not offer model selection"),
                Vec::new(),
            )
        })?;
        validate_select_offer("model", option, model)?;
    }
    validate_options(&info.options, &effective.options)?;
    populate_option_defaults(&info.options, &mut effective.options);
    let effective_model = effective
        .model
        .clone()
        .or_else(|| entry.default_model.clone())
        .or_else(|| model_option.and_then(current_select_value));
    if effective.thinking.is_none() {
        effective.thinking = default_thinking(entry, effective_model.as_deref());
    }
    if let Some(thinking) = effective.thinking.as_deref() {
        let Some(model) = effective_model else {
            return Err(invalid(
                "thinking",
                format!("harness {harness_id} has no model to determine thinking levels"),
                Vec::new(),
            ));
        };
        if !thinking_is_known(&info.model_thinking, &model, thinking)? {
            return Ok(Resolution::NeedsDiscovery {
                harness_id: harness_id.to_owned(),
                model,
                effective,
            });
        }
    }
    Ok(Resolution::Admitted(ResolvedSettings::new(
        harness_id.to_owned(),
        effective,
    )))
}

fn thinking_is_known(
    model_thinking: &BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
    model: &str,
    thinking: &str,
) -> Result<bool, SettingsError> {
    match model_thinking.get(model) {
        Some(Knowledge::Known(choices)) => {
            if choices.iter().any(|choice| choice.value == thinking) {
                Ok(true)
            } else {
                Err(invalid(
                    "thinking",
                    format!("unknown thinking level {thinking:?} for model {model:?}"),
                    choice_values(choices),
                ))
            }
        }
        Some(Knowledge::Unsupported) => Err(invalid(
            "thinking",
            format!("model {model:?} does not offer thinking levels"),
            Vec::new(),
        )),
        None | Some(Knowledge::Unknown) => Ok(false),
    }
}

fn populate_option_defaults(
    options: &[HarnessOption],
    effective: &mut BTreeMap<String, OptionValue>,
) {
    for option in options {
        if is_reserved_option(option) || effective.contains_key(&option.id) {
            continue;
        }
        let value = match &option.kind {
            OptionKind::Select { value, .. } => OptionValue::Select(value.clone()),
            OptionKind::Boolean { value } => OptionValue::Boolean(*value),
        };
        let _previous = effective.insert(option.id.clone(), value);
    }
}

fn default_thinking(entry: &HarnessEntry, model: Option<&str>) -> Option<String> {
    let model = model?;
    if entry
        .default_model
        .as_deref()
        .is_some_and(|default| default != model)
    {
        return None;
    }
    let option = thinking_option(&entry.info.options)?;
    let OptionKind::Select { value, .. } = &option.kind else {
        return None;
    };
    match entry.info.model_thinking.get(model) {
        Some(Knowledge::Known(choices)) if choices.iter().any(|choice| choice.value == *value) => {
            Some(value.clone())
        }
        _ => None,
    }
}

fn validate_select_offer(
    field: &str,
    option: &HarnessOption,
    value: &str,
) -> Result<(), SettingsError> {
    match &option.kind {
        OptionKind::Select { choices, .. } => {
            if choices.iter().any(|choice| choice.value == value) {
                Ok(())
            } else {
                Err(invalid(
                    field,
                    format!("unknown {field} {value:?}"),
                    choice_values(choices),
                ))
            }
        }
        OptionKind::Boolean { .. } => Err(invalid(
            field,
            format!("{field} option is not a select option"),
            Vec::new(),
        )),
    }
}

fn validate_options(
    options: &[HarnessOption],
    desired: &BTreeMap<String, OptionValue>,
) -> Result<(), SettingsError> {
    for (id, value) in desired {
        let field = format!("options.{id}");
        if is_reserved_option_id(id) {
            return Err(invalid(field, RESERVED_OPTION_REASON, Vec::new()));
        }
        let Some(option) = options.iter().find(|option| &option.id == id) else {
            return Err(invalid(
                field,
                format!("harness does not offer option {id:?}"),
                options
                    .iter()
                    .filter(|option| !is_reserved_option(option))
                    .map(|option| option.id.clone())
                    .collect(),
            ));
        };
        if is_reserved_option(option) {
            return Err(invalid(field, RESERVED_OPTION_REASON, Vec::new()));
        }
        match (&option.kind, value) {
            (OptionKind::Select { choices, .. }, OptionValue::Select(selected)) => {
                if !choices.iter().any(|choice| choice.value == *selected) {
                    return Err(invalid(
                        field,
                        format!("unknown value {selected:?} for option {id:?}"),
                        choice_values(choices),
                    ));
                }
            }
            (OptionKind::Boolean { .. }, OptionValue::Boolean(_)) => {}
            (OptionKind::Boolean { .. }, OptionValue::Select(_)) => {
                return Err(invalid(
                    field,
                    format!("option {id:?} is a boolean option"),
                    vec!["true".to_owned(), "false".to_owned()],
                ));
            }
            (OptionKind::Select { choices, .. }, OptionValue::Boolean(_)) => {
                return Err(invalid(
                    field,
                    format!("option {id:?} is a select option"),
                    choice_values(choices),
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_thinking_knowledge(
    harness_id: &str,
    model: &str,
    thinking: &str,
    knowledge: &Knowledge<Vec<OptionChoice>>,
) -> Result<(), SettingsError> {
    match knowledge {
        Knowledge::Known(choices) => {
            if choices.iter().any(|choice| choice.value == thinking) {
                Ok(())
            } else {
                Err(invalid(
                    "thinking",
                    format!("unknown thinking level {thinking:?} for model {model:?}"),
                    choice_values(choices),
                ))
            }
        }
        Knowledge::Unsupported => Err(invalid(
            "thinking",
            format!("model {model:?} does not offer thinking levels"),
            Vec::new(),
        )),
        Knowledge::Unknown => Err(SettingsError::Unavailable {
            harness: harness_id.to_owned(),
            message: format!("could not discover thinking levels for model {model:?}"),
        }),
    }
}

fn current_select_value(option: &HarnessOption) -> Option<String> {
    match &option.kind {
        OptionKind::Select { value, .. } => Some(value.clone()),
        OptionKind::Boolean { .. } => None,
    }
}

fn choice_values(choices: &[OptionChoice]) -> Vec<String> {
    choices.iter().map(|choice| choice.value.clone()).collect()
}

pub fn invalid(
    field: impl Into<String>,
    reason: impl Into<String>,
    offered: Vec<String>,
) -> SettingsError {
    SettingsError::Invalid {
        field: field.into(),
        reason: reason.into(),
        offered,
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
