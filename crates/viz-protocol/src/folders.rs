//! Server-hosted folder browsing and project provisioning requests.

use std::{borrow::Cow, fmt};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::CloneId;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreateFolder {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderCreated {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitRepository {
    pub path: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StartClone {
    pub url: String,
    pub path: String,
    pub name: Option<String>,
}

impl fmt::Debug for StartClone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartClone")
            .field("url", &redact_url(&self.url))
            .field("path", &self.path)
            .field("name", &self.name)
            .finish()
    }
}

fn redact_url(raw: &str) -> Cow<'_, str> {
    if let Ok(mut parsed) = url::Url::parse(raw)
        && (!parsed.username().is_empty() || parsed.password().is_some())
    {
        if !parsed.username().is_empty() {
            let _ = parsed.set_username("redacted");
        }
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("redacted"));
        }
        return Cow::Owned(parsed.into());
    }
    Cow::Borrowed(raw)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadClone {
    pub id: CloneId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelClone {
    pub id: CloneId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ClonePhase {
    Preparing,
    Counting,
    Compressing,
    Receiving,
    Resolving,
    CheckingOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CloneState {
    Running {
        phase: ClonePhase,
        percent: Option<u8>,
    },
    Completed {
        project: String,
    },
    Failed {
        message: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CloneStatus {
    pub id: CloneId,
    pub state: CloneState,
}
