//! Requests for updating threads, projects, and worktrees.

use serde::{Deserialize, Serialize};

use super::{
    EntryId, Harness, HarnessRequestId, OptionValue, Project, RunId, RunRequest, ThreadId,
    ThreadWorktree, WorktreeTarget,
};

/// A tri-state field patch: keep, clear, or set the existing value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Patch<T> {
    /// Leave the existing value unchanged.
    #[default]
    Keep,
    /// Clear the existing value.
    Clear,
    /// Replace the existing value.
    Set(T),
}

impl<T> Patch<T> {
    /// Apply this patch to an optional field.
    #[must_use]
    pub fn apply(self, previous: Option<T>) -> Option<T> {
        match self {
            Self::Keep => previous,
            Self::Clear => None,
            Self::Set(value) => Some(value),
        }
    }
}

/// Empty successful response or notification params.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct Empty {}

/// Rename a thread, or file it under another project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateThread {
    /// The thread to change.
    pub thread: ThreadId,
    /// Omit to keep the title, set it to name the thread, or `null` to let the
    /// harness or the latest prompt name it again.
    pub title: Patch<String>,
    /// Omit to leave the project alone; `null` clears it.
    pub project: Patch<String>,
}

/// Apply one ordered batch of configuration changes to a thread. The batch
/// waits for input sent before it, and input sent after waits for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigureThread {
    /// The thread to configure.
    pub thread: ThreadId,
    /// Moves the thread to this harness: its next session starts there,
    /// seeded with the thread's history, as a launch would start it.
    pub harness: Option<String>,
    /// Changes to apply in order. A model may introduce the options that follow
    /// it. With `harness`, the options the new session starts with.
    pub changes: Vec<OptionChange>,
}

/// The value selected for one harness option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChange {
    /// The option id.
    pub option: String,
    /// The new option value.
    pub value: OptionValue,
}

/// Stop work on a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopThread {
    /// The thread to stop.
    pub thread: ThreadId,
    /// What to stop; the running turn when omitted.
    pub scope: StopScope,
}

/// Cancel one piece of a thread's live work — a subagent session, a
/// terminal, or a tool call — without stopping the rest of its turn. Only
/// work the harness lets the user cancel is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelWork {
    /// The thread owning the live ACP session.
    pub thread: ThreadId,
    pub item: crate::WorkItem,
}

/// `thread.stop` result: the run the stop addressed and its state afterwards.
///
/// `Running` means the stop intent committed and the harness has not ended
/// yet. A terminal state means the addressed run is no longer open: either
/// settlement committed first, or this stop cancelled a queued run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// The run the stop addressed, as it stands after the stop: the running
    /// attempt when there is one, or the thread's latest run when none is
    /// running. `None` when the thread has never run.
    pub run: Option<crate::Run>,
}

/// Retry opening a thread's ACP session after its setup failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct RetrySetup {
    /// The thread whose setup failed.
    pub thread: ThreadId,
}

/// What [`StopThread`] stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopScope {
    /// Interrupt the running turn and move any pending user input into the
    /// thread's draft.
    #[default]
    Turn,
    /// Stop one run, running or queued.
    Run { run: RunId },
    /// Stop the running turn, cancel pending runs (moving any pending user
    /// input into the thread's draft), and stop the thread's delegated tasks.
    All,
}

/// Delete a thread and its history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct DeleteThread {
    /// The thread to delete.
    pub thread: ThreadId,
    /// Also remove the worktree viz created for the thread, when it is clean
    /// and no other thread uses it. Its branch is kept.
    #[cfg_attr(feature = "cli", arg(long))]
    pub remove_worktree: bool,
}

/// `thread.delete` result. The thread is deleted in every case; only the
/// worktree's fate differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDeleted {
    /// No worktree removal was asked for.
    Kept,
    /// The thread's worktree was removed; its branch is kept.
    Removed { path: String },
    /// Removing the worktree failed after the deletion committed. Git still
    /// lists it, so `worktree.remove` can retry.
    RemovalFailed { path: String, error: String },
}

/// Move an idle thread to another checkout of its project's repository. The
/// harness reopens its session there, or starts a new one primed with the
/// transcript when it cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveThread {
    /// The thread to move.
    pub thread: ThreadId,
    /// Where to move it.
    pub worktree: WorktreeTarget,
}

/// `thread.move` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    /// The new working directory.
    pub cwd: String,
    /// The worktree it now runs in; `None` in the project's checkout.
    pub worktree: Option<ThreadWorktree>,
}

/// List a project's local and remote-tracking branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListBranches {
    /// Project path.
    pub project: String,
    /// Case-insensitive substring to match.
    pub query: Option<String>,
    /// Offset within the filtered branch list.
    pub offset: Option<usize>,
    /// Maximum number of branches to return.
    pub limit: Option<u16>,
}

/// `project.branches` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BranchList {
    /// Short names usable as a worktree base, local branches first.
    pub branches: Vec<GitBranch>,
    pub default: Option<String>,
    pub next: Option<usize>,
}

/// A branch usable as a worktree base.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct GitBranch {
    /// Short name, such as `main` or `origin/main`.
    pub name: String,
    /// Whether this is a remote-tracking branch.
    pub remote: bool,
    /// The currently tracked branch, if configured.
    pub upstream: Option<String>,
    /// A local branch checked out in a different worktree.
    pub checked_out_elsewhere: bool,
}

/// List the worktrees of a project's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListWorktrees {
    /// Project path.
    pub project: String,
}

/// `worktrees.list` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct WorktreeList {
    /// The main checkout first, then linked worktrees.
    pub worktrees: Vec<Worktree>,
}

/// One checkout of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Worktree {
    /// Absolute path of the worktree root.
    pub path: String,
    /// Checked-out branch; `None` on a detached HEAD.
    pub branch: Option<String>,
    /// Whether this is the repository's main checkout.
    pub main: bool,
    /// Whether viz created it, so `worktree.remove` may remove it.
    pub managed: bool,
    /// Threads running in it.
    pub threads: Vec<ThreadId>,
}

/// Remove a clean worktree viz created that no thread uses. Its branch is
/// kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct RemoveWorktree {
    /// The worktree's root directory.
    pub path: String,
    /// Also discard its uncommitted changes and untracked files.
    #[cfg_attr(feature = "cli", arg(long))]
    pub force: bool,
}

/// List registered projects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct ListProjects {}

/// Projects returned by `projects.list`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProjectList {
    /// Monotonic workspace revision at or before this snapshot was read.
    pub rev: u64,
    /// All projects.
    pub projects: Vec<Project>,
}

/// Add a project directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProject {
    /// Existing directory; `~` expands to the server's home directory.
    pub path: String,
    /// Display name; omit to use the directory name.
    pub name: Option<String>,
}

/// Rename a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameProject {
    /// Project path.
    pub project: String,
    /// New display name.
    pub name: String,
}

/// The project returned after creation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProjectResult {
    /// The resulting project.
    pub project: Project,
}

/// Remove a project directory from the project list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveProject {
    /// Project path.
    pub project: String,
}

/// List the harnesses this environment runs, and their options.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct ListHarnesses {}

/// ACP runners returned by `harnesses.list`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HarnessList {
    /// Configured ACP runners.
    pub harnesses: Vec<Harness>,
}

/// Show a harness's options for a model, such as its thinking levels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct HarnessOptions {
    /// The configured harness.
    pub harness: String,
    /// The model's option value.
    pub model: String,
}

/// The runner as `harnesses.list` would return it after learning the model's
/// options. Clients replace their copy of this harness with it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HarnessOptionsResult {
    /// The runner's catalog entry, including the model's thinking levels.
    pub harness: Harness,
}

/// Search a thread's working directory or a registered project for files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFiles {
    pub root: FileRoot,
    /// Fuzzy path query.
    pub query: String,
    /// Limit from 1 to 200; omit to use the server default.
    pub limit: Option<u16>,
}

/// Search results from `files.search`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FileList {
    /// Matches ordered by score, then path.
    pub files: Vec<FileSearchMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FileSearchMatch {
    /// Path relative to the thread's working directory.
    pub path: String,
    pub kind: FileSearchKind,
    pub score: u32,
    /// Sorted grapheme indices in the relative path, for highlighting.
    pub positions: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileSearchKind {
    File,
    Directory,
}

/// Directory root used to search files or resolve relative file paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRoot {
    /// Use the thread's working directory.
    Thread {
        /// Owning thread id.
        thread: ThreadId,
    },
    /// Use a registered project directory.
    Project {
        /// Registered project path.
        project: String,
    },
}

/// Bounded 1-based line window requested from a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineWindow {
    /// 1-based starting line number.
    pub start: u32,
    /// Maximum number of lines to return.
    pub count: u32,
}

/// Read a regular file on the server for in-app preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFile {
    /// Optional workspace root used to resolve relative paths.
    pub root: Option<FileRoot>,
    /// Absolute path, `~`-prefixed path, or path relative to `root`.
    pub path: String,
    /// Optional 1-based line window for text files.
    pub window: Option<LineWindow>,
}

/// File payload returned by `files.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContent {
    /// Resolved path on the server.
    pub path: String,
    /// Detected MIME media type.
    pub mime: String,
    /// Total file size in bytes on disk.
    pub size: u64,
    /// Typed file body.
    pub body: FileBody,
}

/// Typed content payload returned by `files.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileBody {
    /// UTF-8 text or source code (possibly windowed).
    Text {
        /// Returned UTF-8 text slice.
        text: String,
        /// 1-based line number of the first line in `text`.
        start_line: u32,
        /// Number of lines in `text`.
        line_count: u32,
        /// Total line count when the window reaches EOF.
        total_lines: Option<u32>,
        /// Whether the returned content excludes part of the file.
        truncated: bool,
        /// Whether additional lines follow this window.
        has_more: bool,
    },
    /// Raster or vector image whose bytes are fetched via `file.read`.
    Image,
    /// Non-text binary file or image exceeding the preview byte limit.
    Binary {
        /// Whether an image exceeded the inline preview size ceiling.
        too_large: bool,
    },
}

/// Metadata for one content-addressed attachment visible to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobInfo {
    pub reference: crate::BlobRef,
    /// Decoded byte length on disk.
    pub size: u64,
}

/// `thread.send` params.
///
/// Input sent to a busy thread steers it: the running turn stops at the next
/// point with no open tool call, and this input runs next. Sending again before
/// it starts appends to that single pending input.
///
/// Without a prompt, asks the agent to pick up where its last turn stopped,
/// as after a rate limit or a failure: the thread shows a `resumed` marker in
/// place of a prompt, and the agent receives a short instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendInput {
    pub thread: ThreadId,
    pub prompt: Option<crate::Prompt>,
    /// Idempotency key scoped to the caller and thread. Retrying with the same
    /// key returns the existing run.
    pub request_id: Option<crate::IdempotencyKey>,
}

/// `requests.list` params: pending questions after `after`, in id order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRequests {
    pub thread: ThreadId,
    /// Return requests with an id greater than this one.
    pub after: Option<HarnessRequestId>,
    pub limit: Option<u16>,
}

/// One page of pending questions. `next` is the cursor for the following page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPage {
    pub requests: Vec<RunRequest>,
    pub next: Option<HarnessRequestId>,
}

/// `thread.send` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Sent {
    /// The run the input became.
    pub run: RunId,
}

/// `blob.read` params: read one content-addressed blob by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadBlob {
    /// Canonical lowercase SHA-256 hex digest.
    pub blob: crate::BlobDigest,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `blob.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobContent {
    /// Media type of the returned bytes.
    pub mime: String,
    /// Whole blob bytes.
    pub data: crate::WireBytes,
}

/// `file.read` params: the whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFileBytes {
    /// Optional workspace root used to resolve relative paths.
    pub root: Option<FileRoot>,
    /// Absolute path, `~`-prefixed path, or path relative to `root`.
    pub path: String,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `file.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBytes {
    /// Media type of the returned bytes.
    pub mime: String,
    /// Whole file bytes.
    pub data: crate::WireBytes,
}

/// `entry.read` params: one stored transcript entry, whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadEntry {
    /// Thread owning the entry (membership verified on every read).
    pub thread: ThreadId,
    /// Stored entry row id.
    pub entry: EntryId,
    /// Most encoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `entry.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryContent {
    /// Row revision the entry was read at.
    pub revision: u64,
    pub reactions: Vec<crate::EntryReaction>,
    /// The whole stored entry.
    pub data: crate::EntryData,
}

/// `request.body` params: the whole body of a pending harness question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequestBody {
    /// Thread owning the request.
    pub thread: ThreadId,
    /// Harness request id.
    pub request: HarnessRequestId,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `blob.put` params: store one whole content-addressed blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutBlob {
    /// Display name.
    pub name: String,
    /// Media type.
    pub mime: String,
    /// Whole blob bytes.
    pub data: crate::WireBytes,
}
