//! Subscriptions, environment discovery, run outcomes, and delegated tasks.

use serde::{Deserialize, Serialize};

use super::{
    Delta, Empty, GitStatus, RunFailure, RunId, ThreadChange, ThreadId, ThreadState,
    WatchGeneration,
};

/// `thread.watch` params: read a baseline and start receiving thread deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub stream: WatchGeneration,
    /// The thread.
    pub thread: ThreadId,
}

/// `thread.unwatch` params: stop watching a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unwatch {
    /// The thread.
    pub thread: ThreadId,
}

/// One incremental workspace entity mutation delivered inside
/// [`Notification::WorkspaceDelta`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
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
    /// closing the connection.
    Resync,
}

/// Notifications the server pushes on a session.
///
/// The change types are parameters only so the server can write changes it
/// encoded once per commit ([`crate::Encoded`]); everyone else reads the
/// defaults.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum Notification<Thread = ThreadChange, Workspace = WorkspaceChange> {
    #[serde(rename = "thread.delta")]
    ThreadDelta(Delta<Thread>),
    #[serde(rename = "git.delta")]
    GitDelta(Delta<Option<GitStatus>>),
    #[serde(rename = "workspace.delta")]
    WorkspaceDelta(Delta<Vec<Workspace>>),
    /// A harness's status or options changed; list harnesses again.
    #[serde(rename = "harnesses.changed")]
    HarnessesChanged(Empty),
}

/// List the configured server's environment and its peers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct ListEnvironments {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EnvironmentList {
    pub environments: Vec<Environment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Environment {
    pub id: String,
    pub url: Option<String>,
    pub status: EnvironmentStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentStatus {
    Local,
    Reachable,
    Unreachable,
}

/// `thread.wait`: wait for run `run` to end, or without one for the thread to
/// go idle: no run open and no delegated task still owed. Returns the run
/// waited for, or the thread's latest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitThread {
    pub thread: ThreadId,
    pub run: Option<RunId>,
    pub until: WaitUntil,
    pub timeout_ms: Option<u64>,
}

/// What ends a wait before its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitUntil {
    /// The work ends.
    Done,
    /// The work ends, or asks a question that blocks it.
    DoneOrQuestion,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct WaitResult {
    pub run: Option<Run>,
    pub end: WaitEnd,
}

/// Why a wait returned.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitEnd {
    /// The work ended.
    Done,
    /// The work is blocked on this open question. Its body may be deferred.
    Question(crate::RunRequest),
    /// The timeout elapsed first.
    TimedOut,
}

/// `thread.child_wait`: wait for subagent `thread`'s task to end, following
/// it from `run` across steering, or for its child to ask a question.
/// Answered by the environment that recorded the delegation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitChild {
    pub thread: ThreadId,
    pub run: Option<RunId>,
    pub timeout_ms: Option<u64>,
}

/// The task a [`WaitChild`] followed, and why the wait returned.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ChildWaited {
    pub task: ChildThread,
    pub end: WaitEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Run {
    pub id: RunId,
    pub thread: ThreadId,
    /// What started the run.
    pub kind: RunKind,
    pub state: RunState,
    pub usage: Option<crate::TurnUsage>,
    /// The classified reason a settled run stopped, for presentation and
    /// admission.
    pub failure: Option<RunFailure>,
}

/// The current state of a run and any result carried by that state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// An input: a prompt entry starts it and the ACP prompt response ends it.
    Prompt,
    /// The agent continued on its own after its turn ended, such as when a
    /// backgrounded command finished. A `continued` entry starts it; the
    /// server ends it when the agent goes quiet or an input is waiting.
    Unprompted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadThreadState {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ThreadStateResult {
    pub state: ThreadState,
}

/// A child thread as seen by the server that launched it. Its identity is
/// allocated before launch, even when the owner's server is offline.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ChildThread {
    pub id: ThreadId,
    /// The thread that delegated it.
    pub parent: ThreadId,
    pub environment: String,
    /// Whether the owner has acknowledged the launch.
    pub started: bool,
    /// The specific run delivered to the child, once acknowledged.
    pub run: Option<RunId>,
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

/// `delivery.cancel`: cancel this caller's keyed launch or send to `thread`.
///
/// Decided on the server that owns the thread; a delegating parent that lost
/// the delivery's reply calls it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelDelivery {
    pub thread: ThreadId,
    pub request_id: crate::IdempotencyKey,
}

/// How [`CancelDelivery`] was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryCancelled {
    /// Nothing was accepted under the key, and nothing ever will be.
    Fenced,
    /// The delivery was accepted first; the run it queued was told to stop.
    Accepted { launched: crate::Launched },
}

/// `thread.cancel_child`: stop a delegated child and its descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelChild {
    pub thread: ThreadId,
    /// When given, the thread that must have delegated the task.
    pub parent: Option<ThreadId>,
}

/// `thread.delegate`: start a child thread or send a new run to an existing
/// child. The parent can read the run's outcome through its child record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegateThread {
    /// The delegating thread.
    pub parent: ThreadId,
    /// What the child should do. It sees nothing else of the parent.
    pub text: String,
    /// A short name for the task and its thread. Defaults to the start of
    /// `text`.
    pub title: Option<String>,
    /// The environment to run in; this one when omitted.
    pub environment: Option<String>,
    /// Where a new child runs; where the parent does when omitted.
    pub placement: crate::Placement,
    /// An existing child of `parent` to give the task to.
    pub thread: Option<ThreadId>,
    /// Attachments of the parent's to hand the child, each as the parent's
    /// prompt references it: the stored blob with its own name and media
    /// type, which the child's prompt keeps.
    pub attachments: Vec<crate::BlobRef>,
    /// Idempotency key: a retry with the same id returns the same task.
    pub request_id: Option<crate::IdempotencyKey>,
}

/// Reads a child on its delegating server, optionally for a specific run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadChild {
    pub thread: ThreadId,
    pub run: Option<RunId>,
}

/// `thread.child_question`: the question a task's child is waiting on, wherever
/// it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadChildQuestion {
    pub thread: ThreadId,
    pub run: Option<RunId>,
}

/// `thread.child_question` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildQuestion {
    /// The child's pending question, if it has one.
    pub question: Option<crate::RunRequest>,
}

/// `thread.answer_child`: answer a task's child, as the thread that delegated
/// it. The answer is attributed to `parent`, and refused unless `parent`
/// delegated `thread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerChild {
    /// The delegating thread answering.
    pub parent: ThreadId,
    pub thread: ThreadId,
    pub request: crate::HarnessRequestId,
    pub answer: crate::RequestAnswer,
}

/// `threads.children`: the tasks `parent` delegated, or every task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListChildren {
    pub parent: Option<ThreadId>,
}

/// `threads.children` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildThreads {
    pub children: Vec<ChildThread>,
}
