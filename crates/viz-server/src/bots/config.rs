use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use viz_config::{Component, Secret};
use viz_protocol::ThreadSettings;

use super::Error;

// `name`, `harness`, and `settings` are creation defaults for a new home
// thread.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    pub(super) name: Option<String>,
    pub(super) harness: Option<String>,
    #[serde(default)]
    pub(super) settings: ThreadSettings,
    pub(super) instructions: Option<Instructions>,
    pub(super) discord: Option<DiscordDecl>,
    #[serde(default)]
    pub(super) schedule: Vec<Schedule>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum Instructions {
    Text(String),
    File { file: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiscordDecl {
    pub(super) token: Secret,
    pub(super) owner: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Schedule {
    pub(super) name: String,
    pub(super) cron: String,
    pub(super) prompt: String,
}

#[derive(Debug, Default)]
pub(super) struct Declarations(BTreeMap<String, Declaration>);

impl Declarations {
    /// Deserializes `[bots]` and checks each handle is one safe path component.
    ///
    /// # Errors
    /// Returns [`Error::Config`] or [`Error::Bot`] when loading or validation
    /// fails.
    pub(super) fn load(explicit: Option<&Path>) -> Result<Self, Error> {
        let declarations: BTreeMap<String, Declaration> = Component::Bots.load(explicit)?;
        for handle in declarations.keys() {
            validate_handle(handle)?;
        }
        Ok(Self(declarations))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &Declaration)> {
        self.0
            .iter()
            .map(|(handle, declaration)| (handle.as_str(), declaration))
    }
}

fn validate_handle(handle: &str) -> Result<(), Error> {
    let safe = !handle.is_empty()
        && handle != "."
        && handle != ".."
        && !handle.contains('/')
        && !handle.contains('\\')
        && !handle.contains('\0');
    if safe {
        Ok(())
    } else {
        Err(Error::bot(handle, "handle must be a safe path component"))
    }
}
