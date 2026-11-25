//! Subscriptions, environment discovery, run outcomes, and delegated tasks.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{BlobRef, Empty, Entry, EntryId, Origin, RunId, TaskId, ThreadId, ThreadState};

/// `thread.watch` params: start receiving
/// [`Notification::ThreadView`] for a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Watch {
    /// The thread.
    pub thread: ThreadId,
}

/// `thread.unwatch` params: stop watching a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Unwatch {
    /// The thread.
    pub thread: ThreadId,
}

/// `thread.watch` and `thread.unwatch` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Watching {
    /// Whether this client now watches the thread.
    pub watching: bool,
}

/// One incremental workspace entity mutation delivered inside
/// [`Notification::WorkspaceDelta`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceChange {
    /// A thread was created or its summary fields changed.
    ThreadUpsert { thread: Box<crate::ThreadSummary> },
    /// A thread was deleted.
    ThreadRemoved { thread: ThreadId },
    /// A project was created or updated.
    ProjectUpsert { project: Box<crate::Project> },
    /// A project was removed.
    ProjectRemoved { project: String },
    /// A draft was saved.
    DraftUpsert { draft: Box<crate::Draft> },
    /// A draft was discarded or sent.
    DraftRemoved { draft: crate::DraftId },
    /// A delegated task was created or updated.
    TaskUpsert { task: Box<Task> },
    /// A delegated task was dismissed or removed.
    TaskRemoved { task: TaskId },
    /// Broadcast lagged or a bulk change occurred; resync snapshots without
    /// closing the WebSocket.
    Resync,
}

/// Notifications pushed after hello.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "method", content = "params")]
pub enum Notification {
    #[serde(rename = "reply")]
    Reply {
        origin: Origin,
        thread: ThreadId,
        run: RunId,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "thread.view")]
    ThreadView {
        thread: ThreadId,
        entries: Vec<Entry>,
        reset: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<EntryId>,
    },
    #[serde(rename = "thread.state")]
    ThreadState {
        thread: ThreadId,
        state: Box<ThreadState>,
    },
    #[serde(rename = "git.changed")]
    GitChanged {
        thread: ThreadId,
        status: Option<crate::GitStatus>,
    },
    #[serde(rename = "thread.live")]
    ThreadLive {
        thread: ThreadId,
        delta: crate::LiveDelta,
    },
    /// Coalesced revisioned workspace entity deltas (threads, projects, tasks).
    #[serde(rename = "workspace.delta")]
    WorkspaceDelta {
        /// Monotonic workspace revision immediately preceding `changes`.
        #[serde(rename = "baseRev")]
        base_rev: u64,
        /// Monotonic workspace revision after applying `changes`.
        rev: u64,
        /// Deduplicated entity updates advancing from `base_rev` to `rev`.
        changes: Vec<WorkspaceChange>,
    },
    /// A harness's status or options changed; list harnesses again.
    #[serde(rename = "harnesses.changed")]
    HarnessesChanged(Empty),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListEnvironments {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct EnvironmentList {
    pub environments: Vec<Environment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Environment {
    pub id: String,
    pub url: Option<String>,
    pub status: EnvironmentStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentStatus {
    Local,
    Reachable,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaitThread {
    pub thread: ThreadId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaitResult {
    pub run: Option<Run>,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Run {
    pub id: RunId,
    pub thread: ThreadId,
    /// What started the run.
    pub kind: RunKind,
    #[serde(flatten)]
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::TurnUsage>,
}

/// The current state of a run and any result carried by that state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RunState {
    Queued,
    Running,
    Completed { answer: Option<String> },
    Failed { error: Option<String> },
    Cancelled,
    Interrupted { error: Option<String> },
}

impl RunState {
    /// The phase of a run without its result data.
    #[must_use]
    pub const fn status(&self) -> RunStatus {
        match self {
            Self::Queued => RunStatus::Queued,
            Self::Running => RunStatus::Running,
            Self::Completed { .. } => RunStatus::Completed,
            Self::Failed { .. } => RunStatus::Failed,
            Self::Cancelled => RunStatus::Cancelled,
            Self::Interrupted { .. } => RunStatus::Interrupted,
        }
    }
}

/// What started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// An input: a prompt entry starts it and the ACP prompt response ends it.
    Prompt,
    /// The agent continued on its own after its turn ended, such as when a
    /// backgrounded command finished. A `continued` entry starts it; the
    /// server ends it when the agent goes quiet or an input is waiting.
    Unprompted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadThreadState {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ThreadStateResult {
    pub state: ThreadState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadProject {
    pub project: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTasks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct TaskList {
    /// Monotonic workspace revision at or before this snapshot was read.
    pub rev: u64,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Task {
    pub id: TaskId,
    pub parent: ThreadId,
    pub environment: String,
    pub thread: Option<ThreadId>,
    pub run: Option<RunId>,
    pub status: TaskStatus,
    pub reachable: bool,
    pub title: String,
    pub result: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskStatusRequest {
    #[schemars(length(min = 1))]
    pub task: TaskId,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wait: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 120_000))]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusResult {
    pub task: Task,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelTask {
    #[schemars(length(min = 1))]
    pub task: TaskId,
}

/// Remove a task from its parent's list once it is over and its result
/// delivered. Its thread stays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteTask {
    #[schemars(length(min = 1))]
    pub task: TaskId,
}

/// Remove every task of a thread that is over and whose result was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClearTasks {
    pub parent: ThreadId,
}

/// `tasks.clear` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Cleared {
    /// How many tasks were removed.
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct TaskResult {
    pub task: Task,
}

/// Parameters for delegating a task from a parent thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DelegateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Placement of a new child thread. Omit to inherit the parent's checkout.
    #[serde(default)]
    pub placement: crate::Placement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    #[schemars(length(min = 1))]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<DelegateAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::IdempotencyKey>,
    /// A short name for the task and its new thread. Defaults to the start of
    /// `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 200))]
    pub title: Option<String>,
}

/// An attachment supplied with a delegated task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DelegateAttachment {
    /// A blob staged by the caller on the content channel.
    Staged { reference: BlobRef },
    /// An attachment already belonging to the parent thread.
    Stored { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DelegateTask {
    pub parent: ThreadId,
    #[serde(flatten)]
    pub input: DelegateInput,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}
