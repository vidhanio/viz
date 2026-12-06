//! The wire contract for viz servers and clients.
//!
//! Protocol types carry durable entries, live updates, and watch cursors.
//! Pure operations on those types define how every consumer interprets the
//! same wire data.
//!
//! Each request's params type implements [`Method`], which names the method on
//! the wire and its result type.

mod catalog;
mod connections;
mod content;
mod drafts;
mod fold;
mod folders;
mod form;
mod git;
mod history;
mod ids;
mod interactions;
mod lifecycle;
pub mod limits;
mod project_settings;
mod prompt;
mod requests;
pub mod rpc;
mod stream;
mod threads;
mod tool;
mod transcript;
mod uri;

pub use catalog::{
    ContextUsage, Harness, HarnessIcon, HarnessSession, HarnessSessions, ImportSession,
    ListHarnessSessions, Project, ThreadWorktree, WorktreeTarget,
};
pub use connections::{
    AnswerChild, CancelChild, CancelDelivery, CancelledDelivery, ChildQuestion, ChildThread,
    ChildThreads, DelegateThread, Environment, EnvironmentList, EnvironmentStatus, ListChildren,
    ListEnvironments, Notification, ReadChild, ReadChildQuestion, ReadThreadState, Run, RunKind,
    RunState, RunStatus, ThreadStateResult, Unwatch, WaitResult, WaitThread, Watch,
    WorkspaceChange,
};
pub use content::{
    CONTENT_PROTOCOL_VERSION, ContentFrameError, ContentRequest, ContentResponse, ContentVariant,
    decode_content_frame_offset, encode_content_frame,
};
pub use drafts::{
    DeleteDraft, Draft, DraftBody, DraftLaunch, DraftSaved, DraftSummary, DraftTarget, ReadDraft,
    SaveDraft,
};
pub use fold::{FoldedEntry, TranscriptFold, starts_turn};
pub use folders::{BrowseFolders, FolderEntries, FolderEntry, FolderIssue};
pub use form::{FieldKind, FieldOption, FormParseError, QuestionField, question_fields};
pub use git::{
    GitChanges, GitChangesFile, GitDiff, GitDiffContent, GitDiffLineKind, GitFailure, GitFileDiff,
    GitFileKind, GitHunk, GitLineStats, GitStatus, ReadGitDiff, UnwatchGit, WatchGit,
};
pub use history::{
    AttachmentCapabilities, BlobRef, Entry, EntryAnchor, EntryData, EntryPage, HighlightSpan,
    ListEntries, PlanEntry, PlanPriority, PlanStatus, PromptAttachment, RunEnd, RunFailure,
    RunFailureCertainty, RunFailureReason, SearchHit, SearchHits, SearchThreads, StopReason,
    TaskOutcome, TurnTokens, TurnUsage, UsageCost,
};
pub use ids::{
    BlobDigest, DraftId, EntryId, HarnessRequestId, HostId, IdParseError, IdempotencyKey,
    InvalidKey, JournalEpoch, LegacyTaskId, ProjectId, RunId, ThreadId,
};
pub use interactions::{
    AnswerRequest, AnsweredBy, AnsweredRequest, FormValue, RequestAnswer, RequestBody,
    RequestBodyView, RequestState, RunRequest, Withdrawal,
};
pub use lifecycle::{
    Attention, Lifecycle, Shelf, Standing, ThreadUpdated, TriageAction, TriageThread, Triaged,
};
pub use project_settings::{
    DefaultCheckout, DirectoryEdit, ProjectIcon, ProjectSettings, ProjectSettingsPatch,
};
pub use prompt::{Prompt, PromptAnchor, PromptRef};
pub use requests::{
    BlobInfo, BranchList, ConfigureThread, CreateProject, DeleteThread, Empty, FileBody,
    FileContent, FileList, FileRoot, FileSearchKind, FileSearchMatch, GitBranch, HarnessList,
    HarnessOptions, HarnessOptionsResult, LineWindow, ListBranches, ListHarnesses, ListProjects,
    ListQueue, ListRequests, ListWorktrees, MoveThread, Moved, OptionChange, Patch, ProjectList,
    ProjectResult, QueuePage, QueuedInput, ReadFile, ReleaseQueue, RemoveProject,
    RemoveQueuedInput, RemoveWorktree, RequestPage, RetrySetup, SearchFiles, SendInput, Sent,
    StopScope, StopThread, Stopped, UpdateProject, UpdateThread, Worktree, WorktreeList,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
pub use stream::{
    Delta, GitSnapshot, JournalCursor, Snapshot, StreamId, ThreadChange, ThreadSnapshot, WatchPage,
    WatchWorkspace, WorkspaceSnapshot,
};
pub use threads::{
    CapacityWait, CommandSource, ConfigOption, DependentChoice, DependentOption, LaunchThread,
    Launched, ListThreads, OptionChoice, OptionKind, OptionRole, OptionValue, Placement,
    QueuedInputSummary, SetupFailure, SetupFailureReason, SlashCommand, ThreadList, ThreadState,
    ThreadStatus, ThreadSummary,
};
pub use tool::{
    Exit, FileOperation, FileTarget, Location, Review, SearchMatch, Terminal, ToolCall,
    ToolCallStatus, ToolContent, ToolDiff, ToolPayload,
};
pub use transcript::{
    Body, Compaction, CompactionStatus, ContentBlock, ContentKind, LiveDelta, LiveTextAppend,
    LiveTurn, Media, MediaBlob, Plan, PlanContent, Segment, TextKind, TranscriptEntry,
};
pub use uri::{EntityRef, UriParseError, VizUri};

/// The protocol version this crate speaks.
pub const PROTOCOL_VERSION: u32 = 27;

/// WebSocket upgrade path on the Unix socket.
pub const RPC_PATH: &str = "/v2/rpc";

/// Headers of the WebSocket upgrade, which is the whole handshake: once it
/// succeeds the socket carries only RPC traffic.
///
/// A request names the protocol it speaks and, optionally, the environment
/// it wants; a peer adds its own identity. A `101` answers with the serving
/// environment's [`Hello`]. A rejection is an HTTP error whose body explains
/// it: `4xx` when retrying cannot help, `5xx` when it may. A protocol
/// mismatch carries the server's [`PROTOCOL`](upgrade::PROTOCOL) header.
pub mod upgrade {
    /// Request: the client's protocol version. Response: the server's.
    pub const PROTOCOL: &str = "x-viz-protocol";
    /// Request: the environment to reach; this server when absent, or a
    /// peer the server proxies to. Response: the environment reached.
    pub const ENVIRONMENT: &str = "x-viz-environment";
    /// Request: the calling peer environment.
    pub const PEER: &str = "x-viz-peer";
    /// Request: the calling peer delegates (peer scope), rather than proxying
    /// its user (operator scope).
    pub const PEER_RPC: &str = "x-viz-peer-rpc";
    /// Response: the server's version.
    pub const VERSION: &str = "x-viz-version";
    /// Response: identity of the machine serving workspace paths.
    pub const HOST: &str = "x-viz-host";
}

/// Which authenticated callers may invoke a protocol method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodScope(u8);

impl MethodScope {
    /// A client of this environment: the desktop, the terminal, `viz send`,
    /// and the agents of this environment's threads through their tools.
    pub const OPERATOR: Self = Self(1 << 0);
    /// Another environment, delegating to this one or reading its threads on
    /// behalf of its agents.
    pub const PEER: Self = Self(1 << 1);

    /// Combines two scopes.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `self` and `other` share a caller.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Scope labels written into `protocol/schema.json`.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        [(Self::OPERATOR, "operator"), (Self::PEER, "peer")]
            .into_iter()
            .filter(|(scope, _)| self.intersects(*scope))
            .map(|(_, name)| name)
            .collect()
    }
}

/// A request method: its params type, its name on the wire, its required
/// capability scope, and its result type. Sealed: the protocol defines every
/// method.
pub trait Method: Serialize + DeserializeOwned + Send + Sync + private::Sealed {
    /// The JSON-RPC method name.
    const NAME: &'static str;
    /// Caller scopes allowed to invoke this method.
    const SCOPE: MethodScope;
    /// The value returned by a handler.
    type Response: Clone + DeserializeOwned + Serialize;
    /// The complete wire result, including a revision for workspace writes.
    type WireResponse: Clone + DeserializeOwned + Serialize;
    /// Reads the handler value when the caller does not need the revision.
    fn response_value(response: Self::WireResponse) -> Self::Response;
}

mod private {
    pub trait Sealed {}
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
pub(crate) const fn is_false(value: &bool) -> bool {
    !*value
}

const OP: MethodScope = MethodScope::OPERATOR;
const OP_PEER: MethodScope = MethodScope::OPERATOR.union(MethodScope::PEER);

/// A successful workspace write and the sequence published by that write.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Revisioned<T> {
    pub rev: u64,
    pub value: T,
}

macro_rules! methods {
    (@wire $response:ty, revisioned) => { Revisioned<$response> };
    (@wire $response:ty) => { $response };
    (@value $response:ident, revisioned) => { $response.value };
    (@value $response:ident) => { $response };
    (@revisioned revisioned) => { true };
    (@revisioned) => { false };
    (@schema $lane:ident, $entries:ident, $name:literal, $params:ty) => {
        $entries.insert($name.to_owned(), serde_json::json!({
            "scopes": <$params as Method>::SCOPE.names(),
            "params": schemars::schema_for!($params),
            "result": schemars::schema_for!(<$params as Method>::WireResponse),
        }));
    };
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:expr $(, $revision:ident)?;)*) => {
        $(
        impl private::Sealed for $params {}
        impl Method for $params {
            const NAME: &'static str = $name;
            const SCOPE: MethodScope = $scope;
            type Response = $response;
            type WireResponse = methods!(@wire $response $(, $revision)?);
            fn response_value(response: Self::WireResponse) -> Self::Response {
                methods!(@value response $(, $revision)?)
            }
        }
        )*

        /// Whether the socket must fence this method's result with its workspace revision.
        #[must_use]
        pub fn publishes_revision(method: &str) -> bool {
            match method {
                $($name => methods!(@revisioned $($revision)?),)*
                _ => false,
            }
        }

        /// Input and output schemas for every public wire method.
        #[must_use]
        pub fn method_schemas() -> serde_json::Value {
            let mut entries = serde_json::Map::new();
            $(methods!(@schema $lane, entries, $name, $params);)*
            serde_json::Value::Object(entries)
        }
    };
}

/// Supplies the wire method declarations to a callback macro. Each starts
/// with the server's dispatch lane: the service or per-connection state that
/// handles it.
#[macro_export]
macro_rules! with_methods {
    ($callback:ident) => {
        $callback! {
            server $crate::ListEnvironments => "environments.list", EnvironmentList, OP;
            delegations $crate::CancelChild => "thread.cancelChild", ChildThread, OP;
            delegations $crate::DelegateThread => "thread.delegate", ChildThread, OP;
            delegations $crate::ListChildren => "threads.children", ChildThreads, OP;
            delegations $crate::ReadChild => "thread.child", ChildThread, OP;
            delegations $crate::ReadChildQuestion => "thread.childQuestion", ChildQuestion, OP;
            delegations $crate::AnswerChild => "thread.answerChild", AnsweredRequest, OP;
            workspace $crate::CancelDelivery => "thread.cancelDelivery", CancelledDelivery, OP_PEER;
            workspace $crate::WaitThread => "thread.wait", WaitResult, OP_PEER;
            workspace $crate::ReadThreadState => "thread.state", ThreadStateResult, OP_PEER;
            workspace $crate::ListRequests => "requests.list", RequestPage, OP_PEER;
            workspace $crate::ListQueue => "queue.list", QueuePage, OP_PEER;
            workspace $crate::ListThreads => "threads.list", ThreadList, OP_PEER;
            workspace $crate::UpdateThread => "thread.update", ThreadUpdated, OP_PEER, revisioned;
            workspace $crate::TriageThread => "thread.triage", Triaged, OP_PEER, revisioned;
            workspace $crate::ConfigureThread => "thread.configure", Empty, OP;
            workspace $crate::StopThread => "thread.stop", Stopped, OP_PEER;
            workspace $crate::RetrySetup => "thread.retrySetup", Empty, OP;
            workspace $crate::ReleaseQueue => "thread.releaseQueue", Empty, OP;
            workspace $crate::DeleteThread => "thread.delete", Empty, OP;
            workspace $crate::ListProjects => "projects.list", ProjectList, OP_PEER;
            workspace $crate::ReadDraft => "draft.read", Option<DraftBody>, OP;
            workspace $crate::SaveDraft => "draft.save", DraftSaved, OP, revisioned;
            workspace $crate::DeleteDraft => "draft.delete", Empty, OP, revisioned;
            workspace $crate::CreateProject => "project.create", ProjectResult, OP_PEER;
            workspace $crate::UpdateProject => "project.update", ProjectResult, OP_PEER, revisioned;
            workspace $crate::BrowseFolders => "folders.browse", FolderEntries, OP;
            checkout $crate::WatchGit => "git.watch", GitSnapshot, OP;
            checkout $crate::UnwatchGit => "git.unwatch", Empty, OP;
            workspace $crate::ReadGitDiff => "git.diff", GitDiff, OP;
            workspace $crate::RemoveProject => "project.remove", Empty, OP_PEER;
            workspace $crate::ListHarnesses => "harnesses.list", HarnessList, OP_PEER;
            workspace $crate::HarnessOptions => "harnesses.options", HarnessOptionsResult, OP_PEER;
            workspace $crate::ListHarnessSessions => "harness.sessions", HarnessSessions, OP;
            workspace $crate::ImportSession => "thread.import", Launched, OP;
            workspace $crate::SearchFiles => "files.search", FileList, OP;
            workspace $crate::ReadFile => "files.read", FileContent, OP;
            workspace $crate::LaunchThread => "thread.launch", Launched, OP_PEER;
            workspace $crate::SendInput => "thread.send", Sent, OP_PEER;
            workspace $crate::RemoveQueuedInput => "thread.dequeue", QueuedInput, OP_PEER;
            session $crate::Watch => "thread.watch", WatchPage<ThreadSnapshot, ThreadChange>, OP;
            session $crate::WatchWorkspace => "workspace.watch", WatchPage<Vec<WorkspaceChange>, WorkspaceChange>, OP;
            session $crate::Unwatch => "thread.unwatch", Empty, OP;
            workspace $crate::SearchThreads => "threads.search", SearchHits, OP_PEER;
            workspace $crate::ListEntries => "thread.entries", EntryPage, OP_PEER;
            workspace $crate::AnswerRequest => "thread.answer", AnsweredRequest, OP_PEER;
            workspace $crate::ListBranches => "project.branches", BranchList, OP_PEER;
            workspace $crate::ListWorktrees => "worktrees.list", WorktreeList, OP_PEER;
            workspace $crate::RemoveWorktree => "worktree.remove", Empty, OP_PEER;
            workspace $crate::MoveThread => "thread.move", Moved, OP_PEER;
        }
    };
}

with_methods!(methods);

/// The serving environment, as the upgrade response describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// Protocol version spoken by the server.
    pub protocol: u32,
    /// Server version.
    pub version: String,
    /// The selected environment.
    pub environment: String,
    /// Identity of the machine serving workspace paths.
    pub host: HostId,
}
