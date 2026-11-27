//! Checkout status and bounded summaries of working-tree changes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ThreadId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitStatusRequest {
    pub thread: ThreadId,
}

/// Subscribe to checkout status on the current WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchGit {
    pub stream: crate::StreamId,
    pub thread: ThreadId,
}

/// Release a checkout status subscription on the current WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnwatchGit {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitStatus {
    pub checkout: String,
    pub branch: Option<String>,
    pub changes: GitChanges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitFailure {
    Busy,
    Dirty,
    Conflicted,
    Cancelled,
    NotRepository,
    Invalid,
    Authentication,
    HostKey,
    Command,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitChangesRequest {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitLineStats {
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitChanges {
    pub stats: GitLineStats,
    pub incomplete: bool,
    pub files: Vec<GitChangesFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitChangesFile {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub kind: GitFileKind,
    pub incomplete: bool,
    pub stats: Option<GitLineStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitFileKind {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    TypeChanged,
    Conflicted,
    Untracked,
    Other,
}
