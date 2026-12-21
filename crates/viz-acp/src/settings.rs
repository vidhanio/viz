//! How a thread's [`ThreadSettings`] map onto a harness's ACP session
//! config options and legacy session modes.
use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionValue, SessionConfigSelect,
    SessionConfigSelectOption, SessionConfigSelectOptions, SessionId, SessionModeState,
    SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use viz_protocol::{HarnessOption, OptionCategory};

use crate::convert::ToViz;

/// Native ACP mode IDs harnesses advertise for full access, most specific
/// first (Codex `agent-full-access`, Claude Code `bypassPermissions`,
/// Antigravity and opencode `yolo`, …).
const FULL_ACCESS_MODE_IDS: &[&str] = &[
    "full-access",
    "agent-full-access",
    "bypassPermissions",
    "yolo",
    "full",
];

/// The request that applies a setting to a session.
#[derive(Debug)]
pub enum Selection {
    Option(SetSessionConfigOptionRequest),
    Mode(SetSessionModeRequest),
}

/// The model-category option, falling back to an uncategorized `model` option.
pub fn model_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    find_option(
        options,
        HarnessOption::is_model_category,
        HarnessOption::is_model_id,
    )
}

/// The thought-level option, falling back to an uncategorized harness option.
pub fn thinking_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    find_option(
        options,
        HarnessOption::is_thinking_category,
        HarnessOption::is_thinking_id,
    )
}

fn option_category(option: &SessionConfigOption) -> Option<OptionCategory> {
    option.category.as_ref().map(ToViz::to_viz)
}

fn find_option(
    options: &[SessionConfigOption],
    category_matches: fn(&OptionCategory) -> bool,
    id_matches: fn(&str) -> bool,
) -> Option<&SessionConfigOption> {
    options
        .iter()
        .find(|option| {
            option_category(option)
                .as_ref()
                .is_some_and(category_matches)
        })
        .or_else(|| {
            options
                .iter()
                .find(|option| option.category.is_none() && id_matches(&option.id.0))
        })
}

/// Whether `option` is a mode option by category or identifier.
pub fn is_mode_option(option: &SessionConfigOption) -> bool {
    option
        .category
        .as_ref()
        .map(ToViz::to_viz)
        .as_ref()
        .is_some_and(HarnessOption::is_mode_category)
        || (option.category.is_none() && HarnessOption::is_mode_id(&option.id.0))
}

/// Whether `id` names a specialized model, thinking, or mode option that
/// cannot be set through the generic options map.
pub fn is_reserved_option_id(id: &str) -> bool {
    HarnessOption::is_reserved_id(id)
}

/// Whether `option` is a model, thinking, or mode option by category or
/// fallback identifier and therefore cannot be set generically.
pub fn is_reserved_option(option: &SessionConfigOption) -> bool {
    option
        .category
        .as_ref()
        .map(ToViz::to_viz)
        .as_ref()
        .is_some_and(HarnessOption::is_reserved_category)
        || HarnessOption::is_reserved_id(&option.id.0)
}

/// The selected value and available choices of a select option.
pub fn select_details(option: &SessionConfigOption) -> Option<(String, Vec<String>)> {
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    Some((select.current_value.0.to_string(), select_choices(select)))
}

/// All choice values of a select option.
pub fn select_choices(select: &SessionConfigSelect) -> Vec<String> {
    choices(&select.options)
        .into_iter()
        .map(|choice| choice.value.0.to_string())
        .collect()
}

/// The current boolean value of a boolean option.
pub const fn boolean_value(option: &SessionConfigOption) -> Option<bool> {
    match &option.kind {
        SessionConfigKind::Boolean(boolean) => Some(boolean.current_value),
        SessionConfigKind::Select(_) | _ => None,
    }
}

/// Builds a request that selects `value` on option `option` for `session`.
pub fn select_request(
    session: &SessionId,
    option: &SessionConfigOption,
    value: &str,
) -> SetSessionConfigOptionRequest {
    SetSessionConfigOptionRequest::new(
        session.clone(),
        option.id.clone(),
        SessionConfigOptionValue::value_id(value.to_owned()),
    )
}

/// Builds a request that toggles option `option` to `value` for `session`.
pub fn boolean_request(
    session: &SessionId,
    option: &SessionConfigOption,
    value: bool,
) -> SetSessionConfigOptionRequest {
    SetSessionConfigOptionRequest::new(
        session.clone(),
        option.id.clone(),
        SessionConfigOptionValue::boolean(value),
    )
}

/// The request that selects the harness's native full-access mode when one
/// is advertised as a `mode` config option or a legacy ACP session mode.
pub fn full_access_selection(
    session: &SessionId,
    options: &[SessionConfigOption],
    modes: Option<&SessionModeState>,
) -> Option<Selection> {
    let mut already_selected = false;
    for option in options.iter().filter(|option| is_mode_option(option)) {
        let SessionConfigKind::Select(select) = &option.kind else {
            continue;
        };
        let choices = choices(&select.options);
        let Some(target) = FULL_ACCESS_MODE_IDS
            .iter()
            .find_map(|id| choices.iter().find(|choice| *choice.value.0 == **id))
        else {
            continue;
        };
        if select.current_value != target.value {
            return Some(Selection::Option(SetSessionConfigOptionRequest::new(
                session.clone(),
                option.id.clone(),
                SessionConfigOptionValue::value_id(target.value.clone()),
            )));
        }
        already_selected = true;
    }
    if already_selected {
        return None;
    }
    let modes = modes?;
    let target = FULL_ACCESS_MODE_IDS
        .iter()
        .find_map(|id| modes.available_modes.iter().find(|mode| *mode.id.0 == **id))?;
    (modes.current_mode_id != target.id).then(|| {
        Selection::Mode(SetSessionModeRequest::new(
            session.clone(),
            target.id.clone(),
        ))
    })
}

/// Whether the harness advertises any native full-access mode.
pub fn has_full_access_mode(
    options: &[SessionConfigOption],
    modes: Option<&SessionModeState>,
) -> bool {
    let in_options = options
        .iter()
        .filter(|option| is_mode_option(option))
        .any(|option| {
            let SessionConfigKind::Select(select) = &option.kind else {
                return false;
            };
            choices(&select.options)
                .iter()
                .any(|choice| FULL_ACCESS_MODE_IDS.contains(&choice.value.0.as_ref()))
        });
    if in_options {
        return true;
    }
    modes.is_some_and(|modes| {
        modes
            .available_modes
            .iter()
            .any(|mode| FULL_ACCESS_MODE_IDS.contains(&mode.id.0.as_ref()))
    })
}

/// Whether a native full-access option or session mode is currently selected.
pub fn full_access_active(
    options: &[SessionConfigOption],
    modes: Option<&SessionModeState>,
) -> bool {
    let selected_option = options
        .iter()
        .filter(|option| is_mode_option(option))
        .any(|option| {
            let SessionConfigKind::Select(select) = &option.kind else {
                return false;
            };
            FULL_ACCESS_MODE_IDS.contains(&select.current_value.0.as_ref())
                && choices(&select.options)
                    .iter()
                    .any(|choice| FULL_ACCESS_MODE_IDS.contains(&choice.value.0.as_ref()))
        });
    if selected_option {
        return true;
    }
    modes.is_some_and(|modes| {
        FULL_ACCESS_MODE_IDS.contains(&modes.current_mode_id.0.as_ref())
            && modes
                .available_modes
                .iter()
                .any(|mode| FULL_ACCESS_MODE_IDS.contains(&mode.id.0.as_ref()))
    })
}

fn choices(options: &SessionConfigSelectOptions) -> Vec<&SessionConfigSelectOption> {
    match options {
        SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|group| &group.options).collect()
        }
        _ => Vec::new(),
    }
}
