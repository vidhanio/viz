//! Subscriptions, environment discovery, run outcomes, and delegated tasks.

use serde::{Deserialize, Serialize};

use super::{
    Delta, GitObservation, HarnessList, RunFailure, RunId, ThreadChange, ThreadId, ThreadState,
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
    GitDelta(Delta<GitObservation>),
    #[serde(rename = "workspace.delta")]
    WorkspaceDelta(Delta<Vec<Workspace>>),
    /// The harness catalog changed; carries the current configured harnesses.
    #[serde(rename = "harnesses.changed")]
    HarnessesChanged(HarnessList),
}

/// List the configured server's environment and its peers.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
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

/// `threads.wait`: wait for any of `waits` to end.
///
/// Each wait ends as `thread.wait` with `until: done` would. The call returns
/// as soon as any ends, with every one ended by then, or with none at the
/// timeout. One call follows all of a peer's children, so following them
/// holds one request whatever their number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitThreads {
    /// At most [`limits::MAX_THREAD_WAITS`](crate::limits::MAX_THREAD_WAITS).
    pub waits: Vec<ThreadWait>,
    pub timeout_ms: u64,
}

/// One wait in a [`WaitThreads`]: for run `run` to end, or without one for
/// the thread to go idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadWait {
    pub thread: ThreadId,
    pub run: Option<RunId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadsWaited {
    pub ended: Vec<ThreadWaited>,
}

/// A wait of a [`WaitThreads`] that ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadWaited {
    pub wait: ThreadWait,
    pub end: ThreadWaitEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadWaitEnd {
    /// The work ended; `run` is the run waited for, or the thread's latest.
    Done(Option<Run>),
    /// The wait failed, as `thread.wait` would have.
    Failed(crate::rpc::RpcError),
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

/// Wait for a subagent to finish its task or ask you a question.
///
/// Returns whichever comes first, with the task's status and result. Across
/// later tasks you gave the subagent, the wait follows the newest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WaitChild {
    /// The subagent.
    pub thread: ThreadId,
    /// The task to wait for; the subagent's latest when omitted.
    pub run: Option<RunId>,
    /// How long to wait at most, in milliseconds.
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

/// Stop a subagent's task, and the subagents it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelChild {
    /// The subagent.
    pub thread: ThreadId,
}

/// Start a subagent on a self-contained task.
///
/// A subagent is a child thread that runs while you keep working,
/// possibly with another harness or model, in a new worktree, or on another
/// environment. Nothing about it is sent to you: wait for it or read it to
/// learn how it went. Give it more work with `agent_send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpawnChild {
    /// The task. The subagent sees nothing else of yours.
    pub text: String,
    /// A short name for the task and its thread; the start of `text` when
    /// omitted.
    pub title: Option<String>,
    /// The environment to run in; yours when omitted.
    pub environment: Option<String>,
    /// Where the subagent runs; where you do when omitted.
    #[serde(default)]
    pub placement: crate::Placement,
    /// Checkout selection. Omit to inherit the parent thread's checkout.
    #[serde(default)]
    pub worktree: Option<crate::WorktreeTarget>,
    /// Configured runner. Omit to use the workspace default.
    #[serde(default)]
    pub harness: Option<String>,
    /// Model, as the harness lists it. Omit for the harness's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Thinking level, as the model lists it. Omit for the model's default.
    #[serde(default)]
    pub thinking: Option<String>,
    /// A key of yours for this task: a retry under the same key returns the
    /// same task rather than starting another.
    pub request_id: Option<crate::IdempotencyKey>,
}

/// Give one of your subagents another task, once its last one has reached
/// it. It keeps its thread, environment and everything it has done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SendChild {
    /// The subagent.
    pub thread: ThreadId,
    /// The task.
    pub text: String,
    /// A short name for the task; the start of `text` when omitted.
    pub title: Option<String>,
    /// A key of yours for this task: a retry under the same key returns the
    /// same task rather than sending it again.
    pub request_id: Option<crate::IdempotencyKey>,
}

/// Read a subagent's task: its status and, once it ends, its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReadChild {
    /// The subagent.
    pub thread: ThreadId,
    /// The task; the subagent's latest when omitted.
    pub run: Option<RunId>,
}

/// Read the question a subagent is waiting on you to answer, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReadChildQuestion {
    /// The subagent.
    pub thread: ThreadId,
    /// The task; the subagent's latest when omitted.
    pub run: Option<RunId>,
}

/// `agent.question` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildQuestion {
    /// The child's pending question, if it has one, with its whole body.
    pub question: Option<crate::RunRequest<crate::RequestBody>>,
}

/// Answer the question a subagent is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AnswerChild {
    /// The subagent.
    pub thread: ThreadId,
    /// The question's id.
    pub request: crate::HarnessRequestId,
    pub answer: crate::RequestAnswer,
}

/// List your subagents, each with its latest task's status and result.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct ListChildren {}

/// `agent.list` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildThreads {
    pub children: Vec<ChildThread>,
}
