//! Checkout status and bounded summaries of working-tree changes.

use serde::{Deserialize, Serialize};

use crate::ThreadId;

/// Subscribe to checkout status on the current connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchGit {
    pub stream: crate::WatchGeneration,
    pub thread: ThreadId,
}

/// Release a checkout status subscription on the current connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwatchGit {
    pub thread: ThreadId,
}

/// The checkout a one-shot Git read inspects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitCheckout {
    /// The checkout a thread runs in.
    Thread { thread: ThreadId },
    /// A registered project's own checkout, or, with `worktree`, another
    /// worktree of its repository. Needs no thread.
    Project {
        /// Project path.
        project: String,
        /// Absolute path of a worktree root of the project's repository.
        worktree: Option<String>,
    },
}

/// `git.status` params: a checkout's branch and changed files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadGitStatus {
    pub checkout: GitCheckout,
}

/// `git.diff` params: the changes in a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadGitDiff {
    pub checkout: GitCheckout,
}

/// `git.diff` result, bounded across both lists by
/// [`crate::limits::GIT_DIFF_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiff {
    /// HEAD against the index.
    pub staged: Vec<GitFileDiff>,
    /// The index against the working tree, including untracked files.
    pub unstaged: Vec<GitFileDiff>,
    /// The budget cut the diff short between files or hunks.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileDiff {
    pub file: GitChangesFile,
    pub old_mode: Option<u16>,
    pub new_mode: Option<u16>,
    pub content: GitDiffContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffContent {
    Text(Vec<GitHunk>),
    /// Binary or above the per-file size limit.
    Binary,
    Submodule,
    /// No text diff is available, for example on an unmerged path.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHunk {
    /// The starts are 1-based. An empty side has length zero.
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    /// Text retains its line terminator, including an unterminated final line.
    pub lines: Vec<(GitDiffLineKind, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffLineKind {
    Context,
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitObservation {
    Status(GitStatus),
    Failed(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    pub checkout: String,
    pub branch: Option<String>,
    pub changes: GitChanges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLineStats {
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitChangesFile {
    pub paths: GitChangePaths,
    pub kind: GitFileKind,
    pub incomplete: bool,
    pub stats: Option<GitLineStats>,
}

/// Path identities on the two sides of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChangePaths {
    Added(String),
    Deleted(String),
    Same(String),
    Moved { old: String, new: String },
}

impl GitChangePaths {
    /// Both paths for a diff header, repeating the path for a one-sided change.
    #[must_use]
    pub fn display_paths(&self) -> (&str, &str) {
        match self {
            Self::Added(path) | Self::Deleted(path) | Self::Same(path) => (path, path),
            Self::Moved { old, new } => (old, new),
        }
    }

    /// The destination path, or the original path for a deletion.
    #[must_use]
    pub fn path(&self) -> &str {
        self.display_paths().1
    }

    /// The source path when it displays differently from the destination.
    #[must_use]
    pub fn previous_path(&self) -> Option<&str> {
        let (old, new) = self.display_paths();
        (old != new).then_some(old)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
