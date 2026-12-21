//! Git branch/worktree listings and file browsing payloads.

use serde::{Deserialize, Serialize};

use crate::ThreadId;

/// Target checkout for Git inspection RPCs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitTarget {
    /// Inspect the working directory of a thread.
    Thread {
        /// Target thread identifier.
        thread_id: ThreadId,
    },
    /// Inspect a repository or worktree by filesystem path.
    Path {
        /// Absolute directory path on the serving machine.
        path: String,
    },
}

/// Branch entry returned by `GitBranches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitBranch {
    /// Branch name, without `refs/heads/` or `refs/remotes/`.
    pub name: String,
    /// Whether this is a remote-tracking branch.
    pub remote: bool,
    /// Whether this branch is currently checked out.
    pub current: bool,
}

/// Worktree entry returned by `GitWorktrees`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktree {
    /// Absolute filesystem path to the worktree root.
    pub path: String,
    /// Checked-out branch name (`None` when detached).
    pub branch: Option<String>,
    /// Whether this is the repository's primary worktree.
    pub main: bool,
    /// Whether this entry is the bare repository.
    pub bare: bool,
}

/// Entry kind returned by directory browsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
}

/// One filesystem entry returned by `FileBrowse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Base file or directory name.
    pub name: String,
    /// Path relative to the browsed root.
    pub path: String,
    /// Entry kind.
    pub kind: FileEntryKind,
    /// File size in bytes (`0` for directories).
    pub size: u64,
}

/// Text content returned by `FileRead`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContent {
    /// Path relative to the requested root.
    pub path: String,
    /// UTF-8 file contents.
    pub content: String,
    /// Whether the file was truncated at `max_bytes`.
    pub truncated: bool,
}
