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
mod drafts;
mod encoding;
mod fold;
mod folders;
mod form;
mod git;
mod history;
mod ids;
mod interactions;
mod lifecycle;
pub mod limits;
mod prompt;
mod requests;
pub mod rpc;
mod stream;
mod threads;
mod tool;
mod transcript;
mod uri;

pub use catalog::{
    AgentInfo, ContextUsage, Harness, HarnessIcon, Project, ThreadWorktree, WorktreeTarget,
};
pub use connections::{
    AnswerChild, CancelChild, CancelDelivery, ChildQuestion, ChildThread, ChildThreads,
    DelegateThread, DeliveryCancelled, Environment, EnvironmentList, EnvironmentStatus,
    ListChildren, ListEnvironments, Notification, ReadChild, ReadChildQuestion, ReadThreadState,
    Run, RunKind, RunState, RunStatus, ThreadStateResult, Unwatch, WaitResult, WaitThread, Watch,
    WorkspaceChange,
};
pub use drafts::{
    DeleteDraft, Draft, DraftBody, DraftLaunch, DraftSummary, DraftTarget, DraftWritten, ReadDraft,
    SaveDraft,
};
pub use encoding::{
    Encoded, Json, JsonNumber, JsonObject, JsonValue, WireBytes, decode, encode, encoded_len,
};
pub use fold::{FoldedEntry, TranscriptFold, starts_turn};
pub use folders::{BrowseFolders, FolderEntries, FolderEntry, FolderIssue};
pub use form::{FieldKind, FieldOption, FormParseError, QuestionField};
pub use git::{
    GitChanges, GitChangesFile, GitCheckout, GitDiff, GitDiffContent, GitDiffLineKind, GitFailure,
    GitFileDiff, GitFileKind, GitHunk, GitLineStats, GitStatus, ReadGitDiff, ReadGitStatus,
    UnwatchGit, WatchGit,
};
pub use history::{
    AttachmentCapabilities, BlobRef, Entry, EntryAnchor, EntryData, EntryPage, HighlightSpan,
    ListEntries, PlanEntry, PlanPriority, PlanStatus, PromptAttachment, RunEnd, RunFailure,
    RunFailureCertainty, RunFailureReason, SearchHit, SearchHits, SearchThreads, StopReason,
    TaskOutcome, TurnTokens, TurnUsage, UsageCost,
};
pub use ids::{
    BlobDigest, DraftId, EntryId, HarnessRequestId, HostId, IdParseError, IdempotencyKey,
    InvalidKey, ProjectId, RunId, ThreadId,
};
pub use interactions::{
    AnswerRequest, AnsweredBy, AnsweredRequest, FormValue, RequestAnswer, RequestBody,
    RequestBodyView, RequestState, RunRequest, Withdrawal,
};
pub use lifecycle::{Lifecycle, Standing, ThreadUpdated, TriageAction, TriageThread, Triaged};
pub use prompt::{Prompt, PromptAnchor, PromptRef};
pub use requests::{
    BlobContent, BlobInfo, BranchList, CancelWork, ConfigureThread, CreateProject, DeleteThread,
    Empty, EntryContent, FileBody, FileBytes, FileContent, FileList, FileRoot, FileSearchKind,
    FileSearchMatch, GitBranch, HarnessList, HarnessOptions, HarnessOptionsResult, LineWindow,
    ListBranches, ListHarnesses, ListProjects, ListRequests, ListWorktrees, MoveThread, Moved,
    OptionChange, Patch, ProjectList, ProjectResult, PutBlob, ReadBlob, ReadEntry, ReadFile,
    ReadFileBytes, ReadRequestBody, RemoveProject, RemoveWorktree, RenameProject, RequestPage,
    RetrySetup, SearchFiles, SendInput, Sent, StopScope, StopThread, Stopped, ThreadDeleted,
    UpdateThread, Worktree, WorktreeList,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
pub use stream::{
    Delta, DirectoryPage, GitSnapshot, NoticeSeverity, SessionNotice, Snapshot, ThreadChange,
    ThreadSnapshot, WatchGeneration, WatchWorkspace, WorkspaceSnapshot,
};
pub use threads::{
    CapacityWait, CommandSource, ConfigOption, DependentChoice, DependentOption, ForkThread,
    LaunchThread, Launched, ListThreads, OptionChoice, OptionKind, OptionRole, OptionValue,
    Placement, SetupFailure, SetupFailureReason, SlashCommand, SubagentInfo, SubagentState,
    ThreadList, ThreadState, ThreadStatus, ThreadSummary, WorkItem,
};
pub use tool::{
    Exit, FileChange, FileOperation, FileTarget, Location, Review, SearchMatch, Terminal, ToolCall,
    ToolCallStatus, ToolContent, ToolDiff, ToolPayload,
};
pub use transcript::{
    Body, Compaction, CompactionStatus, ContentBlock, ContentKind, LiveDelta, LiveTextAppend,
    LiveTurn, Media, MediaBlob, Plan, PlanContent, Segment, SessionMessageRecord, TextKind,
    TranscriptEntry,
};
pub use uri::{EntityRef, UriParseError, VizUri};

/// The protocol version this crate speaks.
pub const PROTOCOL_VERSION: u32 = 33;

/// The first request on every connection: the client's handshake.
pub const HELLO: &str = "hello";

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
}

/// A request method: its params type, its name on the wire, its required
/// capability scope, and its result type. Sealed: the protocol defines every
/// method.
pub trait Method: Serialize + DeserializeOwned + Send + Sync + private::Sealed {
    /// The method name on the wire.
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

const OP: MethodScope = MethodScope::OPERATOR;
const OP_PEER: MethodScope = MethodScope::OPERATOR.union(MethodScope::PEER);

/// A successful workspace write and the sequence published by that write.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revisioned<T> {
    pub rev: u64,
    pub value: T,
}

macro_rules! methods {
    (@wire $response:ty, revisioned) => { Revisioned<$response> };
    (@wire $response:ty) => { $response };
    (@value $response:ident, revisioned) => { $response.value };
    (@value $response:ident) => { $response };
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
            server $crate::ReadBlob => "blob.read", BlobContent, OP;
            server $crate::ReadFileBytes => "file.read", FileBytes, OP;
            server $crate::ReadEntry => "entry.read", EntryContent, OP_PEER;
            server $crate::ReadRequestBody => "request.body", RequestBody, OP_PEER;
            server $crate::PutBlob => "blob.put", BlobInfo, OP_PEER;
            delegations $crate::CancelChild => "thread.cancel_child", ChildThread, OP;
            delegations $crate::DelegateThread => "thread.delegate", ChildThread, OP;
            delegations $crate::ListChildren => "threads.children", ChildThreads, OP;
            delegations $crate::ReadChild => "thread.child", ChildThread, OP;
            delegations $crate::ReadChildQuestion => "thread.child_question", ChildQuestion, OP;
            delegations $crate::AnswerChild => "thread.answer_child", AnsweredRequest, OP;
            workspace $crate::WaitThread => "thread.wait", WaitResult, OP_PEER;
            workspace $crate::ReadThreadState => "thread.state", ThreadStateResult, OP_PEER;
            workspace $crate::ListRequests => "requests.list", RequestPage, OP_PEER;
            workspace $crate::ListThreads => "threads.list", ThreadList, OP_PEER;
            workspace $crate::UpdateThread => "thread.update", ThreadUpdated, OP_PEER, revisioned;
            workspace $crate::TriageThread => "thread.triage", Triaged, OP_PEER, revisioned;
            workspace $crate::ConfigureThread => "thread.configure", Empty, OP;
            workspace $crate::StopThread => "thread.stop", Stopped, OP_PEER;
            workspace $crate::CancelWork => "thread.cancel_work", Empty, OP;
            workspace $crate::CancelDelivery => "delivery.cancel", DeliveryCancelled, OP_PEER;
            workspace $crate::RetrySetup => "thread.retry_setup", Empty, OP;
            workspace $crate::DeleteThread => "thread.delete", ThreadDeleted, OP;
            workspace $crate::ListProjects => "projects.list", ProjectList, OP_PEER;
            workspace $crate::ReadDraft => "draft.read", Option<DraftBody>, OP;
            workspace $crate::SaveDraft => "draft.save", DraftWritten, OP, revisioned;
            workspace $crate::DeleteDraft => "draft.delete", DraftWritten, OP, revisioned;
            workspace $crate::CreateProject => "project.create", ProjectResult, OP_PEER;
            workspace $crate::RenameProject => "project.rename", Empty, OP_PEER, revisioned;
            workspace $crate::BrowseFolders => "folders.browse", FolderEntries, OP;
            checkout $crate::WatchGit => "git.watch", GitSnapshot, OP;
            checkout $crate::UnwatchGit => "git.unwatch", Empty, OP;
            workspace $crate::ReadGitStatus => "git.status", GitStatus, OP;
            workspace $crate::ReadGitDiff => "git.diff", GitDiff, OP;
            workspace $crate::RemoveProject => "project.remove", Empty, OP_PEER;
            workspace $crate::ListHarnesses => "harnesses.list", HarnessList, OP_PEER;
            workspace $crate::HarnessOptions => "harnesses.options", HarnessOptionsResult, OP_PEER;
            workspace $crate::SearchFiles => "files.search", FileList, OP;
            workspace $crate::ReadFile => "files.read", FileContent, OP;
            workspace $crate::LaunchThread => "thread.launch", Launched, OP_PEER;
            workspace $crate::ForkThread => "thread.fork", Launched, OP_PEER;
            workspace $crate::SendInput => "thread.send", Sent, OP_PEER;
            session $crate::Watch => "thread.watch", Snapshot<ThreadSnapshot>, OP;
            session $crate::WatchWorkspace => "workspace.watch", DirectoryPage, OP;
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

/// The first request a client sends: the connection's handshake. `protocol`
/// stays its first field in every version, so a server reads it before the
/// rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloRequest {
    /// The protocol version the client speaks.
    pub protocol: u32,
    /// The environment to reach: this server when absent or equal to it, or a
    /// configured peer the server proxies to.
    pub environment: Option<String>,
    /// The calling environment when the caller is another viz server.
    pub peer: Option<PeerHello>,
}

/// A peer's identity on [`HelloRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHello {
    /// The calling environment.
    pub source: String,
    /// Whether the peer delegates (peer scope) rather than proxying its user
    /// (operator scope).
    pub delegation: bool,
}

/// Data on the error that refuses a [`HelloRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloError {
    /// The server speaks another protocol version.
    Protocol {
        /// The version the server speaks.
        server: u32,
    },
    /// The requested environment does not exist.
    UnknownEnvironment {
        /// The environment the client requested.
        expected: String,
        /// The environment that answered.
        actual: String,
    },
    /// The remote transport failed permanently and needs manual intervention.
    Ssh {
        /// OpenSSH diagnostic.
        message: String,
    },
}

/// The protocol version leading an encoded [`HelloRequest`] or [`Hello`],
/// whichever version encoded the rest.
///
/// # Errors
///
/// Returns an error when `encoded` does not start with a version.
pub fn leading_protocol(encoded: &[u8]) -> Result<u32, postcard::Error> {
    postcard::take_from_bytes(encoded).map(|(protocol, _rest)| protocol)
}

/// The serving environment, as the handshake's success reply describes it.
/// `protocol` stays its first field in every version, so a client reads it
/// before the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
