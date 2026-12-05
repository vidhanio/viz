//! Subscriptions, environment discovery, run outcomes, and delegated tasks.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    Delta, Empty, GitStatus, RunFailure, RunId, StreamId, ThreadChange, ThreadId, ThreadState,
};

/// `thread.watch` params: read a baseline and start receiving thread deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Watch {
    pub stream: StreamId,
    /// The thread.
    pub thread: ThreadId,
    pub since: Option<crate::JournalCursor>,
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
    ThreadUpsert {
        thread: Box<crate::ThreadSummary>,
    },
    /// A thread was deleted.
    ThreadRemoved {
        thread: ThreadId,
    },
    /// A project was created or updated.
    ProjectUpsert {
        project: Box<crate::Project>,
    },
    /// A project was removed.
    ProjectRemoved {
        project: String,
    },
    DraftSummaryUpsert {
        draft: Box<crate::DraftSummary>,
    },
    /// A hydrated draft was saved.
    DraftUpsert {
        draft: Box<crate::Draft>,
    },
    /// A draft was discarded or sent.
    DraftRemoved {
        draft: crate::DraftId,
    },
    /// A delegated task was created or updated.
    ChildUpsert {
        child: Box<ChildThread>,
    },
    /// A delegated task was dismissed or removed.
    ChildRemoved {
        thread: ThreadId,
    },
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
    /// The classified reason a settled run stopped, for presentation and
    /// admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<RunFailure>,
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
    #[serde(alias = "pending")]
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}
impl RunStatus {
    /// Whether the run has reached an outcome.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadThreadState {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ThreadStateResult {
    pub state: ThreadState,
}

/// A child thread as seen by the server that launched it. Its identity is
/// allocated before launch, even when the owner's server is offline.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ChildThread {
    pub id: ThreadId,
    /// The thread that delegated it.
    pub parent: ThreadId,
    pub environment: String,
    /// Whether the owner has acknowledged the launch.
    pub started: bool,
    /// The specific run delivered to the child, once acknowledged.
    pub run: Option<RunId>,
    /// Historical links written before subagents used thread IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub legacy_task_ids: Vec<crate::LegacyTaskId>,
    pub status: RunStatus,
    /// Whether its environment can be reached now: live presentation for
    /// gating links to the child, republished on every link transition. It
    /// never qualifies `status`, which stays the durable outcome.
    pub reachable: bool,
    pub title: String,
    pub result: Option<String>,
    pub error: Option<String>,
}

impl ChildThread {
    /// The thread can be opened after its owner acknowledges the launch.
    #[must_use]
    pub const fn open_thread(&self) -> Option<ThreadId> {
        if self.started { Some(self.id) } else { None }
    }
}

/// Fences an unacknowledged child delivery on its owning server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelDelivery {
    pub thread: ThreadId,
    pub parent: ThreadId,
    pub request_id: crate::IdempotencyKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelledDelivery {
    /// The delivery that already committed, if any. Its child was told to stop.
    pub launched: Option<crate::Launched>,
}

/// `thread.cancelChild`: stop a delegated child and its descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelChild {
    pub thread: ThreadId,
    /// When given, the thread that must have delegated the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

/// `thread.delegate`: start a child thread or send a new run to an existing
/// child. The parent can read the run's outcome through its child record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DelegateThread {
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

/// Reads a child on its delegating server, optionally for a specific run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadChild {
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
}

/// `thread.childQuestion`: the question a task's child is waiting on, wherever
/// it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadChildQuestion {
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
}

/// `thread.childQuestion` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChildQuestion {
    /// The child's pending question, if it has one.
    pub question: Option<crate::RunRequest>,
}

/// `thread.answerChild`: answer a task's child, as the thread that delegated
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnswerChild {
    pub thread: ThreadId,
    pub request: crate::HarnessRequestId,
    pub answer: crate::RequestAnswer,
}

/// `threads.children`: the tasks `parent` delegated, or every task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListChildren {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ThreadId>,
}

/// `threads.children` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChildThreads {
    pub children: Vec<ChildThread>,
}
