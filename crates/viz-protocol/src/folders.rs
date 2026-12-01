//! Server-hosted folder browsing for selecting project directories.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowseFolders {
    /// A directory or a typed path to complete. Relative paths use the project
    /// or server directory.
    pub path: Option<String>,
    pub project: Option<String>,
    pub show_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderEntry {
    pub path: String,
    pub name: String,
    pub git: bool,
    pub project: bool,
    pub issue: Option<FolderIssue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum FolderIssue {
    PermissionDenied,
    NotFound,
    NotDirectory,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderEntries {
    pub path: String,
    pub parent: Option<String>,
    pub home: Option<String>,
    pub git: bool,
    pub project: bool,
    pub completion: Option<String>,
    pub entries: Vec<FolderEntry>,
    pub issue: Option<FolderIssue>,
}
