//! v1 legacy session modes, folded into the config option list.
//!
//! v1 harnesses may report modes beside their config options, change them with
//! `session/set_mode`, and announce changes with `current_mode_update`. v2 has
//! only config options, so the adapter presents a mode selector as one more
//! option, [`LEGACY_MODE`], and sets it with `session/set_mode`.

use serde_json::{Value, json};

use super::wire;
use crate::schema::SessionConfigOption;

/// The id of the option that stands for v1's legacy modes.
pub const LEGACY_MODE: &str = "_acp_mode";

/// The latest options and modes one v1 session reported.
#[derive(Debug, Default)]
pub struct Modes {
    options: Vec<SessionConfigOption>,
    state: Option<wire::SessionModeState>,
    /// A mode the harness reported before its modes were known.
    selected: Option<String>,
}

impl Modes {
    /// Records the options and modes a session open or probe reported, and
    /// returns the combined option list.
    pub fn opened(
        &mut self,
        options: Option<&[wire::SessionConfigOption]>,
        modes: Option<wire::SessionModeState>,
    ) -> Option<Vec<SessionConfigOption>> {
        let reported = options.is_some() || modes.is_some();
        if let Some(options) = options {
            self.set_options(options);
        }
        if let Some(mut modes) = modes {
            if let Some(selected) = self.selected.take() {
                modes.current_mode_id = wire::SessionModeId::new(selected);
            }
            self.state = Some(modes);
        }
        reported.then(|| self.options())
    }

    pub fn set_options(&mut self, options: &[wire::SessionConfigOption]) {
        self.options = options.iter().filter_map(option).collect();
    }

    pub fn select(&mut self, mode: String) {
        match &mut self.state {
            Some(modes) => modes.current_mode_id = wire::SessionModeId::new(mode),
            None => self.selected = Some(mode),
        }
    }

    /// The harness's options with a [`LEGACY_MODE`] selector, unless an option
    /// already offers the same choice.
    pub fn options(&self) -> Vec<SessionConfigOption> {
        let mut options = self.options.clone();
        if let Some(modes) = &self.state
            && !modes.available_modes.is_empty()
            && !options.iter().any(|option| duplicates(option, modes))
            && let Some(selector) = selector(modes)
        {
            options.push(selector);
        }
        options
    }
}

/// A v1 option in v2's shape, which renames `id` to `configId`.
fn option(option: &wire::SessionConfigOption) -> Option<SessionConfigOption> {
    let mut value = serde_json::to_value(option).ok()?;
    let object = value.as_object_mut()?;
    let id = object.remove("id")?;
    object.insert("configId".to_owned(), id);
    serde_json::from_value(value).ok()
}

/// Whether `option` already is the mode selector, or offers exactly the modes.
fn duplicates(option: &SessionConfigOption, modes: &wire::SessionModeState) -> bool {
    let value = serde_json::to_value(option).unwrap_or(Value::Null);
    if value.get("category").and_then(Value::as_str) == Some("mode")
        || option.config_id.0.as_ref() == "mode"
    {
        return true;
    }
    let choices: Vec<&str> = value
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|item| {
            item.get("options")
                .and_then(Value::as_array)
                .map_or_else(|| vec![item], |group| group.iter().collect())
        })
        .filter_map(|item| item.get("value").and_then(Value::as_str))
        .collect();
    choices.len() == modes.available_modes.len()
        && modes
            .available_modes
            .iter()
            .all(|mode| choices.contains(&mode.id.0.as_ref()))
}

fn selector(modes: &wire::SessionModeState) -> Option<SessionConfigOption> {
    let choices: Vec<Value> = modes
        .available_modes
        .iter()
        .map(|mode| {
            json!({
                "value": mode.id.0.as_ref(),
                "name": mode.name,
                "description": mode.description,
            })
        })
        .collect();
    serde_json::from_value(json!({
        "configId": LEGACY_MODE,
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": modes.current_mode_id.0.as_ref(),
        "options": choices,
    }))
    .ok()
}
