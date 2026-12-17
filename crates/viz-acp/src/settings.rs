//! How a thread's [`ThreadSettings`] map onto a harness's ACP session
//! config options and legacy session modes.
use std::fmt;

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption, SessionConfigSelectOptions, SessionId, SessionModeId,
    SessionModeState, SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use viz_protocol::{AccessMode, OptionValue, ThreadSettings};

/// One thing a thread's settings ask of its harness session.
#[derive(Debug, Clone, Copy)]
pub enum Setting<'a> {
    Model(&'a str),
    Thinking(&'a str),
    Access(AccessMode),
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

    /// Mode IDs harnesses advertise for each access, most specific first
    /// (Codex `agent-full-access`/`read-only`, Claude Code
    /// `bypassPermissions`/`plan`, Antigravity and opencode `yolo`, …).
    const fn mode_ids(access: AccessMode) -> &'static [&'static str] {
        match access {
            AccessMode::FullAccess => &[
                "full-access",
                "agent-full-access",
                "bypassPermissions",
                "yolo",
                "full",
            ],
            AccessMode::ReadOnly => &["read-only", "plan"],
        }
    }

    /// Every setting in `settings`, in the order they are applied. Access
    /// is always applied, so an unset access still selects the default.
    pub fn all(settings: &'a ThreadSettings) -> impl Iterator<Item = Self> {
        let model = settings.model.as_deref().map(Self::Model);
        let thinking = settings.thinking.as_deref().map(Self::Thinking);
        let access = Self::Access(settings.access.unwrap_or_default());
        let options = settings
            .options
            .iter()
            .map(|(id, value)| Self::Option(id, value));
        model
            .into_iter()
            .chain(thinking)
            .chain(std::iter::once(access))
            .chain(options)
    }

    /// The request that puts `session` in this setting, or `None` when it is
    /// already there or the harness offers nothing that matches.
    pub fn selection(
        self,
        session: &SessionId,
        options: &[SessionConfigOption],
        modes: Option<&SessionModeState>,
    ) -> Option<Selection> {
        if let Some(option) = self.option(options) {
            let value = self.value(option)?;
            let request =
                SetSessionConfigOptionRequest::new(session.clone(), option.id.clone(), value);
            return Some(Selection::Option(request));
        }
        let mode = self.mode(modes?)?;
        Some(Selection::Mode(SetSessionModeRequest::new(
            session.clone(),
            mode,
        )))
    }

    fn option(self, options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
        let (category, ids) = match self {
            Self::Model(_) => (SessionConfigOptionCategory::Model, Self::MODEL_IDS),
            Self::Thinking(_) => (
                SessionConfigOptionCategory::ThoughtLevel,
                Self::THINKING_IDS,
            ),
            Self::Access(_) => (SessionConfigOptionCategory::Mode, Self::MODE_IDS),
            Self::Option(id, _) => return options.iter().find(|option| *option.id.0 == *id),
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
            (SessionConfigKind::Select(select), Self::Access(access)) => {
                let choices = Self::choices(&select.options);
                let target = Self::mode_ids(access)
                    .iter()
                    .find_map(|id| choices.iter().find(|choice| *choice.value.0 == **id))?;
                (select.current_value != target.value)
                    .then(|| SessionConfigOptionValue::value_id(target.value.clone()))
            }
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
            Self::Access(_) | Self::Option(_, OptionValue::Boolean(_)) => None,
        }
    }

    /// The legacy session mode for an access, for harnesses without a mode
    /// config option.
    fn mode(self, modes: &SessionModeState) -> Option<SessionModeId> {
        let Self::Access(access) = self else {
            return None;
        };
        let target = Self::mode_ids(access)
            .iter()
            .find_map(|id| modes.available_modes.iter().find(|mode| *mode.id.0 == **id))?;
        (modes.current_mode_id != target.id).then(|| target.id.clone())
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
}

impl fmt::Display for Setting<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(model) => write!(f, "model {model}"),
            Self::Thinking(level) => write!(f, "thinking {level}"),
            Self::Access(AccessMode::FullAccess) => f.write_str("the full-access mode"),
            Self::Access(AccessMode::ReadOnly) => f.write_str("the read-only mode"),
            Self::Option(id, OptionValue::Select(value)) => write!(f, "{id} {value}"),
            Self::Option(id, OptionValue::Boolean(value)) => write!(f, "{id} {value}"),
        }
    }
}
