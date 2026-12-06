//! Requests for updating threads, projects, and worktrees.

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    EntryId, Harness, HarnessRequestId, OptionValue, Project, QueuedInputSummary, RunId,
    RunRequest, RunState, ThreadId, ThreadWorktree, WorktreeTarget,
};

/// A tri-state field patch: omit to keep, `null` to clear, or a value to set.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Patch<T> {
    /// Leave the existing value unchanged (omitted on the wire).
    #[default]
    Keep,
    /// Clear the existing value (`null` on the wire).
    Clear,
    /// Replace the existing value.
    Set(T),
}

impl<T> Patch<T> {
    /// Whether this patch leaves the field unchanged.
    #[must_use]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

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

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep => Err(serde::ser::Error::custom("Patch::Keep must be omitted")),
            Self::Clear => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|value| value.map_or(Self::Clear, Self::Set))
    }
}

/// Empty successful response or notification params.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params serialize as a JSON object"
)]
pub struct Empty {}

/// Rename a thread, or file it under another project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateThread {
    /// The thread to change.
    pub thread: ThreadId,
    /// Omit to keep the title, set it to name the thread, or `null` to let the
    /// harness or the latest prompt name it again.
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub title: Patch<String>,
    /// Omit to leave the project alone; `null` clears it.
    #[serde(default, skip_serializing_if = "Patch::is_keep")]
    pub project: Patch<String>,
}

/// Apply one ordered batch of configuration changes to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigureThread {
    /// The thread to configure.
    pub thread: ThreadId,
    /// Changes to apply in order. A model may introduce the options that follow
    /// it.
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopThread {
    /// The thread to stop.
    pub thread: ThreadId,
    /// What to stop; the running turn when omitted.
    #[serde(default)]
    pub scope: StopScope,
    /// Idempotency key scoped to the caller and operation. A retry must use
    /// the same input and returns the original result.
    #[serde(rename = "requestId", skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::IdempotencyKey>,
}

/// `thread.stop` result: the run the stop addressed and its state afterwards.
///
/// `Running` means the stop intent committed and the harness has not ended
/// yet. A terminal state means the addressed run is no longer open: either
/// settlement committed first, or this stop cancelled a queued run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// The run the stop addressed: the running attempt when there is one, or
    /// the thread's latest run when none is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<RunState>,
}

/// Retry opening a thread's ACP session after a setup failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrySetup {
    /// The thread whose setup failed.
    pub thread: ThreadId,
}

/// Release queued inputs held by an interrupt so they run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseQueue {
    /// The thread whose held queue to release.
    pub thread: ThreadId,
}

/// What [`StopThread`] stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopScope {
    /// Interrupt the running turn. Queued inputs stay queued but are held:
    /// they wait for the next input, which runs together with them.
    #[default]
    Turn,
    /// Stop one run, running or queued.
    Run { run: RunId },
    /// Stop the running turn, cancel every queued input, and stop the
    /// thread's delegated tasks.
    All,
}

/// Delete a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteThread {
    /// The thread to delete.
    pub thread: ThreadId,
    /// Also remove the worktree viz created for the thread, when it is clean
    /// and no other thread uses it. Its branch is kept.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub remove_worktree: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Offset within the filtered branch list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Maximum number of branches to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
#[serde(rename_all = "camelCase")]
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

/// Remove a clean, unused worktree that viz created. Its branch is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveWorktree {
    /// Absolute path of the worktree root.
    pub path: String,
    /// Discard uncommitted changes and untracked files in it.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub force: bool,
}

/// List projects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params serialize as a JSON object"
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Update a project's display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProject {
    /// Preferences to merge into the project settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<crate::ProjectSettingsPatch>,
    /// Project id.
    pub project: String,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The project returned after creation or an update.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProjectResult {
    /// The resulting project.
    pub project: Project,
}

/// Remove a project directory from the project list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveProject {
    /// Project id.
    pub project: String,
}

/// List configured ACP runners.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params serialize as a JSON object"
)]
pub struct ListHarnesses {}

/// ACP runners returned by `harnesses.list`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HarnessList {
    /// Configured ACP runners.
    pub harnesses: Vec<Harness>,
}

/// Fetch the runner's options for a model before creating a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessOptions {
    /// Configured runner name.
    pub harness: String,
    /// Model option value.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
#[serde(tag = "kind", rename_all = "snake_case")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<FileRoot>,
    /// Absolute path, `~`-prefixed path, or path relative to `root`.
    pub path: String,
    /// Optional 1-based line window for text files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<LineWindow>,
}

/// Preview payload returned by `files.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContent {
    /// Resolved path on the server.
    pub path: String,
    /// Detected MIME media type.
    pub mime: String,
    /// Total file size in bytes on disk.
    pub size: u64,
    /// Typed preview body.
    pub body: FileBody,
}

/// Typed content payload returned by `files.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_lines: Option<u32>,
        /// Whether the returned content excludes part of the file.
        #[serde(default)]
        truncated: bool,
        /// Whether additional lines follow this window.
        #[serde(default)]
        has_more: bool,
    },
    /// Raster or vector image whose bytes are fetched via `file.read`.
    Image,
    /// Non-text binary file or image exceeding the preview byte limit.
    Binary {
        /// Whether an image exceeded the inline preview size ceiling.
        #[serde(default)]
        too_large: bool,
    },
}

/// Metadata for one content-addressed attachment visible to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobInfo {
    #[serde(flatten)]
    pub reference: crate::BlobRef,
    /// Decoded byte length on disk.
    pub size: u64,
}

/// `thread.send` params. Input sent to a busy thread steers it: the running
/// turn stops, and this input waits in the thread state's `queue`, after any
/// inputs already waiting, until the turn has stopped.
///
/// Without a prompt, asks the agent to pick up where its last turn stopped,
/// as after a rate limit or a failure: the thread shows a `resumed` marker in
/// place of a prompt, and the agent receives a short instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendInput {
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<crate::Prompt>,
    /// Idempotency key scoped to the caller and operation. A retry must use
    /// the same input and returns the original result.
    #[serde(rename = "requestId", skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::IdempotencyKey>,
}

/// A user input waiting for the thread's running turn to stop. It has no
/// transcript entry until its run starts.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct QueuedInput {
    pub run: RunId,
    pub prompt: crate::Prompt,
}

/// `requests.list` params: pending questions after `after`, in id order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRequests {
    pub thread: ThreadId,
    /// Return requests with an id greater than this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<HarnessRequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

/// One page of pending questions. `next` is the cursor for the following page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPage {
    pub requests: Vec<RunRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<HarnessRequestId>,
}

/// `queue.list` params: queued inputs after `after`, in run order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListQueue {
    pub thread: ThreadId,
    /// Return inputs whose run is greater than this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

/// One page of queued inputs. `next` is the cursor for the following page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePage {
    pub inputs: Vec<QueuedInputSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<RunId>,
}

/// `queue.remove` params: cancel a queued input before it runs. Fails once its
/// run has started. Returns the removed input, so a client can put it back in
/// the composer to edit and resend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveQueuedInput {
    pub thread: ThreadId,
    pub run: RunId,
}

/// `thread.send` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Sent {
    /// The run the input became.
    pub run: RunId,
}

/// Requested representation of a stored attachment or workspace image file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentVariant {
    /// Original unmodified bytes.
    #[default]
    Original,
    /// Server-rendered raster thumbnail constrained to fit within
    /// `max_px × max_px` (`64..=2048`). Non-raster images such as SVG return
    /// original bytes unmodified.
    Preview {
        /// Maximum width and height in physical pixels.
        #[serde(rename = "maxPx")]
        max_px: u32,
    },
}

/// Bytes carried as a base64 string inside an ordinary JSON-RPC value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base64Bytes(pub Vec<u8>);

impl Serialize for Base64Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::prelude::BASE64_STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Base64Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        base64::prelude::BASE64_STANDARD
            .decode(encoded)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// `attachment.read` params: the whole attachment, or a preview thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadAttachment {
    /// Thread owning the attachment (membership verified on every read).
    pub thread: ThreadId,
    /// Attachment identifier within `thread`.
    pub attachment: String,
    /// Original bytes or thumbnail variant.
    #[serde(default)]
    pub variant: ContentVariant,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `attachment.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentContent {
    /// Media type of the returned bytes.
    pub mime: String,
    /// Whole attachment bytes.
    pub data: Base64Bytes,
}

/// `file.read` params: the whole file, or a preview thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFileBytes {
    /// Optional workspace root used to resolve relative paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<FileRoot>,
    /// Absolute path, `~`-prefixed path, or path relative to `root`.
    pub path: String,
    /// Original bytes or thumbnail variant.
    #[serde(default)]
    pub variant: ContentVariant,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `file.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBytes {
    /// Media type of the returned bytes.
    pub mime: String,
    /// Whole file bytes.
    pub data: Base64Bytes,
}

/// `entry.read` params: one stored transcript entry's serialized payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadEntry {
    /// Thread owning the entry (membership verified on every read).
    pub thread: ThreadId,
    /// Stored entry row id.
    pub entry: EntryId,
    /// Most decoded bytes the caller will accept.
    pub max_bytes: u64,
}

/// `entry.read` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryContent {
    /// Row revision the bytes were read at.
    pub revision: u64,
    /// Serialized entry payload.
    pub data: Base64Bytes,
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

/// `blob.stage` params: upload one whole blob before referencing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageBlob {
    /// Display name.
    pub name: String,
    /// Media type.
    pub mime: String,
    /// Whole blob bytes.
    pub data: Base64Bytes,
}
