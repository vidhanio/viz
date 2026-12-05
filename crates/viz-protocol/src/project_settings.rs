//! Editable project preferences and icon responses.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{OptionValue, Patch, WorktreeTarget};

/// Stored project preferences. Optional defaults inherit from the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectSettings {
    pub icon: ProjectIcon,
    pub order: Option<i64>,
    pub archived: bool,
    pub default_harness: Option<String>,
    pub default_model: Option<String>,
    pub default_options: BTreeMap<String, OptionValue>,
    pub default_checkout: DefaultCheckout,
    pub base_branch: Option<String>,
    pub branch_prefix: Option<String>,
    pub additional_directories: Vec<String>,
}

impl ProjectSettings {
    /// The checkout a thread in this project starts in, as the server
    /// launches it and clients display it: `requested`, or the project's
    /// default checkout when the caller left it to inherit (`None`). A new
    /// worktree without a base starts from the project's base branch; with
    /// neither, from its source checkout's HEAD.
    #[must_use]
    pub fn checkout(&self, requested: Option<&WorktreeTarget>) -> WorktreeTarget {
        match requested {
            Some(WorktreeTarget::New { base: None, branch }) => WorktreeTarget::New {
                base: self.base_branch.clone(),
                branch: branch.clone(),
            },
            Some(target) => target.clone(),
            None => match self.default_checkout {
                DefaultCheckout::Local => WorktreeTarget::Local,
                DefaultCheckout::NewWorktree => WorktreeTarget::New {
                    base: self.base_branch.clone(),
                    branch: None,
                },
            },
        }
    }
}

/// A patch omits untouched fields. Nullable preferences use explicit set or
/// clear.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectSettingsPatch {
    pub icon: Option<ProjectIcon>,
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub order: Patch<i64>,
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub default_harness: Patch<String>,
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub default_model: Patch<String>,
    pub default_options: Option<BTreeMap<String, OptionValue>>,
    pub default_checkout: Option<DefaultCheckout>,
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub base_branch: Patch<String>,
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub branch_prefix: Patch<String>,
    /// Edit the complete list in one operation. A projected project can be
    /// patched without resending directories it did not include.
    pub additional_directories: Option<DirectoryEdit>,
}

/// One change to a project's additional directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryEdit {
    /// Add one directory, resolved against the project checkout.
    Add(String),
    /// Remove one directory by its exact stored text.
    Remove(String),
    /// Replace the complete list, resolving every path.
    Replace(Vec<String>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DefaultCheckout {
    #[default]
    Local,
    NewWorktree,
}

/// Icon selection advertised in project summaries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProjectIcon {
    #[default]
    Automatic,
    Lucide {
        name: String,
        color: String,
    },
    Emoji {
        emoji: String,
    },
}
