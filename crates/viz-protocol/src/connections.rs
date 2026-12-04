//! Subscriptions, environment discovery, run outcomes, and delegated tasks.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    Delta, Empty, GitStatus, RunId, StreamId, TaskId, ThreadChange, ThreadId, ThreadState,
};

/// `thread.watch` params: read a baseline and start receiving thread deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Watch {
    pub stream: StreamId,
    /// The thread.
    pub thread: ThreadId,
}

/// `thread.unwatch` params: stop watching a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Unwatch {
    /// The thread.
    pub thread: ThreadId,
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

/// Notifications the server pushes on a session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "method", content = "params")]
pub enum Notification {
    #[serde(rename = "thread.delta")]
    ThreadDelta(Delta<ThreadChange>),
    #[serde(rename = "git.delta")]
    GitDelta(Delta<Option<GitStatus>>),
    #[serde(rename = "workspace.delta")]
    WorkspaceDelta(Delta<Vec<WorkspaceChange>>),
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

/// `thread.wait`: wait for run `run` to end, or without one for the thread to
/// go idle: no run open and no delegated task still owed. Returns the run
/// waited for, or the thread's latest.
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

/// A task a thread delegated, as the delegating side sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Task {
    pub id: TaskId,
    /// The thread that delegated it.
    pub parent: ThreadId,
    pub environment: String,
    /// The child thread, once launched.
    pub thread: Option<ThreadId>,
    pub status: TaskStatus,
    /// Whether its environment can be reached now: live presentation for
    /// gating links to the child, republished on every link transition. It
    /// never qualifies `status`, which stays the durable outcome.
    pub reachable: bool,
    pub title: String,
    pub result: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    /// Waiting to be launched.
    Pending,
    /// Its child is working.
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    /// Whether the task has an outcome.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// `task.cancel`: stop a task's child and everything it delegated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelTask {
    pub task: TaskId,
    /// When given, the thread that must have delegated the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

/// `task.delegate`: give a self-contained task to a new child of `parent`, or
/// to one of its existing children. The result arrives as a new input to
/// `parent` once the child finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DelegateTask {
    /// The delegating thread.
    pub parent: ThreadId,
    /// What the child should do. It sees nothing else of the parent.
    pub text: String,
    /// A short name for the task and its thread. Defaults to the start of
    /// `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The environment to run in; this one when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Where a new child runs; where the parent does when omitted.
    #[serde(default)]
    pub placement: crate::Placement,
    /// An existing child of `parent` to give the task to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    /// Ids of the parent's attachments to hand the child.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    /// Idempotency key: a retry with the same id returns the same task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::IdempotencyKey>,
}

/// `task.question`: the question a task's child is waiting on, wherever it
/// runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadTaskQuestion {
    pub task: TaskId,
}

/// `task.question` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskQuestion {
    /// The child's pending question, if it has one.
    pub question: Option<crate::RunRequest>,
}

/// `task.answer`: answer a task's child, as the thread that delegated it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnswerTask {
    pub task: TaskId,
    pub request: crate::HarnessRequestId,
    pub answer: crate::RequestAnswer,
}

/// `tasks.list`: the tasks `parent` delegated, or every task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListTasks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

/// `tasks.list` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskList {
    pub tasks: Vec<Task>,
}
