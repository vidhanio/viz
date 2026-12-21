//! How a thread's [`ThreadSettings`] map onto a harness's ACP session
//! config options and legacy session modes.
use std::fmt;

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption, SessionConfigSelectOptions, SessionId, SessionModeState,
    SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use viz_protocol::{OptionValue, ThreadSettings};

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

/// One thing a thread's settings ask of its harness session.
#[derive(Debug, Clone, Copy)]
pub enum Setting<'a> {
    Model(&'a str),
    Thinking(&'a str),
    Option(&'a str, &'a OptionValue),
}

/// The request that applies a [`Setting`] to a session.
#[derive(Debug)]
pub enum Selection {
    Option(SetSessionConfigOptionRequest),
    Mode(SetSessionModeRequest),
}

impl<'a> Setting<'a> {
    /// Option IDs harnesses use for a setting without tagging its ACP
    /// category.
    const MODEL_IDS: &'static [&'static str] = &["model"];
    const MODE_IDS: &'static [&'static str] = &["mode"];
    const THINKING_IDS: &'static [&'static str] =
        &["thought_level", "reasoning_effort", "effort", "thinking"];

    /// Every setting in `settings`, in the order they are applied.
    pub fn all(settings: &'a ThreadSettings) -> impl Iterator<Item = Self> {
        let model = settings.model.as_deref().map(Self::Model);
        let thinking = settings.thinking.as_deref().map(Self::Thinking);
        let options = settings
            .options
            .iter()
            .map(|(id, value)| Self::Option(id, value));
        model.into_iter().chain(thinking).chain(options)
    }

    /// The request that puts `session` in this setting, or `None` when it is
    /// already there or the harness offers nothing that matches.
    pub fn selection(
        self,
        session: &SessionId,
        options: &[SessionConfigOption],
    ) -> Option<Selection> {
        let option = self.option(options)?;
        let value = self.value(option)?;
        let request = SetSessionConfigOptionRequest::new(session.clone(), option.id.clone(), value);
        Some(Selection::Option(request))
    }

    fn option(self, options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
        let (category, ids) = match self {
            Self::Model(_) => (SessionConfigOptionCategory::Model, Self::MODEL_IDS),
            Self::Thinking(_) => (
                SessionConfigOptionCategory::ThoughtLevel,
                Self::THINKING_IDS,
            ),
            Self::Option(id, _) => {
                if is_mode_id(id) {
                    return None;
                }
                return options
                    .iter()
                    .find(|option| *option.id.0 == *id && !is_mode_option(option));
            }
        };
        options
            .iter()
            .find(|option| option.category.as_ref() == Some(&category))
            .or_else(|| {
                options
                    .iter()
                    .find(|option| option.category.is_none() && ids.contains(&option.id.0.as_ref()))
            })
    }

    /// The value to select on `option`, unless it is already selected.
    fn value(self, option: &SessionConfigOption) -> Option<SessionConfigOptionValue> {
        match (&option.kind, self) {
            (SessionConfigKind::Select(select), setting) => {
                let value = setting.select_value()?;
                (*select.current_value.0 != *value)
                    .then(|| SessionConfigOptionValue::value_id(value.to_owned()))
            }
            (SessionConfigKind::Boolean(boolean), Self::Option(_, OptionValue::Boolean(value))) => {
                (boolean.current_value != *value).then(|| SessionConfigOptionValue::boolean(*value))
            }
            _ => None,
        }
    }

    fn select_value(self) -> Option<&'a str> {
        match self {
            Self::Model(value) | Self::Thinking(value) => Some(value),
            Self::Option(_, OptionValue::Select(value)) => Some(value),
            Self::Option(_, OptionValue::Boolean(_)) => None,
        }
    }
}

fn is_mode_id(id: &str) -> bool {
    Setting::MODE_IDS.contains(&id)
}

fn is_mode_option(option: &SessionConfigOption) -> bool {
    option.category.as_ref() == Some(&SessionConfigOptionCategory::Mode)
        || is_mode_id(option.id.0.as_ref())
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

fn choices(options: &SessionConfigSelectOptions) -> Vec<&SessionConfigSelectOption> {
    match options {
        SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|group| &group.options).collect()
        }
        _ => Vec::new(),
    }
}

impl fmt::Display for Setting<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(model) => write!(f, "model {model}"),
            Self::Thinking(level) => write!(f, "thinking {level}"),
            Self::Option(id, OptionValue::Select(value)) => write!(f, "{id} {value}"),
            Self::Option(id, OptionValue::Boolean(value)) => write!(f, "{id} {value}"),
        }
    }
}
