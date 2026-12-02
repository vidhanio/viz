//! Checkout status and bounded summaries of working-tree changes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ThreadId;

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

/// `git.diff` params: the unified patches of a thread's checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadGitDiff {
    pub thread: ThreadId,
}

/// `git.diff` result. Patches are cut off at
/// [`crate::limits::GIT_DIFF_BYTES`] together; files over 1 MiB show as
/// binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitDiff {
    /// HEAD against the index.
    pub staged: String,
    /// The index against the working tree, including untracked files.
    pub unstaged: String,
    /// The byte limit cut the patches short.
    pub truncated: bool,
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
    Hook,
    Unavailable,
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
    pub staged: Vec<GitChangesFile>,
    pub unstaged: Vec<GitChangesFile>,
}

impl GitChanges {
    /// Returns whether neither staged nor unstaged changes are present.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty()
    }

    /// Total number of change entries across staged and unstaged lists.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.staged.len() + self.unstaged.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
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
