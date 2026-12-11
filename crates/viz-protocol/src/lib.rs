//! The wire contract for viz servers and clients.
//!
//! Protocol types carry durable entries, live updates, and watch cursors.
//! Pure operations on those types define how every consumer interprets the
//! same wire data.
//!
//! Each request's params type implements [`Method`], which names the method on
//! the wire and its result type.

mod binding;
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

pub use binding::{InvalidBinding, ThreadBinding};
pub use catalog::{
    AgentInfo, ContextUsage, Harness, HarnessIcon, Project, ThreadWorktree, WorktreeTarget,
};
pub use connections::{
    AnswerChild, CancelChild, CancelDelivery, ChildQuestion, ChildThread, ChildThreads,
    ChildWaited, DelegateThread, DeliveryCancelled, Environment, EnvironmentList,
    EnvironmentStatus, ListChildren, ListEnvironments, Notification, ReadChild, ReadChildQuestion,
    ReadThreadState, Run, RunKind, RunState, RunStatus, ThreadStateResult, Unwatch, WaitChild,
    WaitEnd, WaitResult, WaitThread, WaitUntil, Watch, WorkspaceChange,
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
    CommandSource, ConfigOption, DependentChoice, DependentOption, ForkThread, LaunchThread,
    Launched, ListThreads, OptionChoice, OptionKind, OptionRole, OptionValue, Placement,
    SetupFailure, SetupFailureReason, SlashCommand, SubagentInfo, SubagentState, ThreadList,
    ThreadState, ThreadStatus, ThreadSummary, WorkItem,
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
pub const PROTOCOL_VERSION: u32 = 36;

/// The first request on every connection: the client's handshake.
pub const HELLO: &str = "hello";

/// Which authenticated callers may invoke a protocol method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodScope(u8);

impl MethodScope {
    /// A client of this environment: the desktop, the terminal and the CLI.
    pub const OPERATOR: Self = Self(1 << 0);
    /// Another environment, delegating to this one or reading its threads on
    /// behalf of its agents.
    pub const PEER: Self = Self(1 << 1);
    /// A thread's agent, through its MCP tools. Operations open to it are
    /// those tools, and each acts as the calling thread.
    pub const THREAD: Self = Self(1 << 2);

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
    /// How large the request or response can grow.
    const PAYLOAD: Payload;
    /// Reads the handler value when the caller does not need the revision.
    fn response_value(response: Self::WireResponse) -> Self::Response;
}

/// How large a method's request or response can grow, which decides whether
/// the server admits it under its bulk-transfer limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload {
    /// Bounded by page limits and ordinary field sizes.
    Small,
    /// Can carry a whole file, blob, entry or request body.
    Bulk,
}

mod private {
    pub trait Sealed {}
}

const OP: MethodScope = MethodScope::OPERATOR;
const OP_PEER: MethodScope = MethodScope::OPERATOR.union(MethodScope::PEER);
const THREAD: MethodScope = MethodScope::THREAD;
const OP_THREAD: MethodScope = MethodScope::OPERATOR.union(MethodScope::THREAD);
const OP_PEER_THREAD: MethodScope = OP_PEER.union(MethodScope::THREAD);

/// A successful workspace write and the sequence published by that write.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revisioned<T> {
    pub rev: u64,
    pub value: T,
}

macro_rules! methods {
    (@wire $response:ty, revisioned) => { Revisioned<$response> };
    (@wire $response:ty, plain) => { $response };
    (@value $response:ident, revisioned) => { $response.value };
    (@value $response:ident, plain) => { $response };
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident, $payload:ident;)*) => {
        $(
        impl private::Sealed for $params {}
        impl Method for $params {
            const NAME: &'static str = $name;
            const SCOPE: MethodScope = $scope;
            const PAYLOAD: Payload = Payload::$payload;
            type Response = $response;
            type WireResponse = methods!(@wire $response, $write);
            fn response_value(response: Self::WireResponse) -> Self::Response {
                methods!(@value response, $write)
            }
        }
        )*
    };
}

/// The operations registry: every wire method, supplied to a callback macro
/// that generates one surface from it.
///
/// Operations a CLI command projects directly sit in a `cli "<path>" <Group>`
/// block, each under its verb; the rest are `internal`. A row reads
///
/// ```text
/// <lane> <Params> => "<wire name>", <Response>, <scope>, <plain|revisioned>, <Small|Bulk>;
/// ```
///
/// The lane names the owner that handles the call: `service` for the shared
/// server, `session` and `checkout` for state owned by the caller's
/// connection. `revisioned` results carry the workspace revision their write
/// published. Pass `flat_operations, <callback>` for the rows alone.
#[macro_export]
macro_rules! operations {
    ($callback:ident $(, $next:ident)?) => {
        $callback! {
            $($next)?
            cli "env" EnvOperation {
                List: service $crate::ListEnvironments => "environments.list", EnvironmentList, OP_THREAD, plain, Small;
            }
            cli "thread" ThreadOperation {
                List: service $crate::ListThreads => "threads.list", ThreadList, OP_PEER, plain, Small;
                Read: service $crate::ListEntries => "thread.entries", EntryPage, OP_PEER, plain, Small;
                Stop: service $crate::StopThread => "thread.stop", Stopped, OP_PEER, plain, Small;
                Update: service $crate::UpdateThread => "thread.update", ThreadUpdated, OP_PEER, revisioned, Small;
                Move: service $crate::MoveThread => "thread.move", Moved, OP_PEER, plain, Small;
                Configure: service $crate::ConfigureThread => "thread.configure", Empty, OP, plain, Small;
                Search: service $crate::SearchThreads => "threads.search", SearchHits, OP_PEER, plain, Small;
                Fork: service $crate::ForkThread => "thread.fork", Launched, OP_PEER, plain, Small;
                RetrySetup: service $crate::RetrySetup => "thread.retry_setup", Empty, OP, plain, Small;
                Delete: service $crate::DeleteThread => "thread.delete", ThreadDeleted, OP, plain, Small;
            }
            cli "harness" HarnessOperation {
                List: service $crate::ListHarnesses => "harnesses.list", HarnessList, OP_PEER_THREAD, plain, Small;
                Options: service $crate::HarnessOptions => "harnesses.options", HarnessOptionsResult, OP_PEER, plain, Small;
            }
            cli "thread draft" DraftOperation {
                Read: service $crate::ReadDraft => "draft.read", Option<DraftBody>, OP, plain, Small;
                Set: service $crate::SaveDraft => "draft.save", DraftWritten, OP, revisioned, Small;
                Clear: service $crate::DeleteDraft => "draft.delete", DraftWritten, OP, revisioned, Small;
            }
            cli "project" ProjectOperation {
                Add: service $crate::CreateProject => "project.create", ProjectResult, OP_PEER, plain, Small;
                List: service $crate::ListProjects => "projects.list", ProjectList, OP_PEER, plain, Small;
                Branches: service $crate::ListBranches => "project.branches", BranchList, OP_PEER, plain, Small;
                Worktrees: service $crate::ListWorktrees => "worktrees.list", WorktreeList, OP_PEER, plain, Small;
                RemoveWorktree: service $crate::RemoveWorktree => "worktree.remove", Empty, OP_PEER, plain, Small;
                Diff: service $crate::ReadGitDiff => "git.diff", GitDiff, OP, plain, Small;
                Files: service $crate::SearchFiles => "files.search", FileList, OP, plain, Small;
            }
            internal {
                service $crate::ReadBlob => "blob.read", BlobContent, OP, plain, Bulk;
                service $crate::ReadFileBytes => "file.read", FileBytes, OP, plain, Bulk;
                service $crate::ReadEntry => "entry.read", EntryContent, OP_PEER, plain, Bulk;
                service $crate::ReadRequestBody => "request.body", RequestBody, OP_PEER, plain, Bulk;
                service $crate::PutBlob => "blob.put", BlobInfo, OP, plain, Bulk;
                service $crate::CancelChild => "agent.cancel", ChildThread, OP_THREAD, plain, Small;
                service $crate::DelegateThread => "agent.spawn", ChildThread, THREAD, plain, Small;
                service $crate::ListChildren => "agent.list", ChildThreads, THREAD, plain, Small;
                service $crate::ReadChild => "agent.show", ChildThread, THREAD, plain, Small;
                service $crate::ReadChildQuestion => "agent.question", ChildQuestion, THREAD, plain, Bulk;
                service $crate::AnswerChild => "agent.answer", AnsweredRequest, THREAD, plain, Small;
                service $crate::WaitChild => "agent.wait", ChildWaited, THREAD, plain, Small;
                service $crate::WaitThread => "thread.wait", WaitResult, OP_PEER, plain, Small;
                service $crate::ReadThreadState => "thread.state", ThreadStateResult, OP_PEER, plain, Small;
                service $crate::ListRequests => "requests.list", RequestPage, OP_PEER, plain, Small;
                service $crate::TriageThread => "thread.triage", Triaged, OP_PEER, revisioned, Small;
                service $crate::CancelWork => "thread.cancel_work", Empty, OP, plain, Small;
                service $crate::CancelDelivery => "delivery.cancel", DeliveryCancelled, OP_PEER, plain, Small;
                service $crate::RenameProject => "project.rename", Empty, OP_PEER, revisioned, Small;
                service $crate::BrowseFolders => "folders.browse", FolderEntries, OP, plain, Small;
                checkout $crate::WatchGit => "git.watch", GitSnapshot, OP, plain, Small;
                checkout $crate::UnwatchGit => "git.unwatch", Empty, OP, plain, Small;
                service $crate::ReadGitStatus => "git.status", GitStatus, OP, plain, Small;
                service $crate::RemoveProject => "project.remove", Empty, OP_PEER, plain, Small;
                service $crate::ReadFile => "files.read", FileContent, OP, plain, Small;
                service $crate::LaunchThread => "thread.launch", Launched, OP_PEER, plain, Small;
                service $crate::SendInput => "thread.send", Sent, OP_PEER, plain, Small;
                session $crate::Watch => "thread.watch", Snapshot<ThreadSnapshot>, OP, plain, Small;
                session $crate::WatchWorkspace => "workspace.watch", DirectoryPage, OP, plain, Small;
                session $crate::Unwatch => "thread.unwatch", Empty, OP, plain, Small;
                service $crate::AnswerRequest => "thread.answer", AnsweredRequest, OP_PEER, plain, Small;
            }
        }
    };
}

/// Hands the registry's rows to `$callback` without their CLI grouping.
#[macro_export]
macro_rules! flat_operations {
    (
        $callback:ident
        $(cli $path:literal $group:ident {
            $($verb:ident: $lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident, $payload:ident;)*
        })*
        internal {
            $($internal_lane:ident $internal_params:ty => $internal_name:literal, $internal_response:ty, $internal_scope:ident, $internal_write:ident, $internal_payload:ident;)*
        }
    ) => {
        $callback! {
            $($($lane $params => $name, $response, $scope, $write, $payload;)*)*
            $($internal_lane $internal_params => $internal_name, $internal_response, $internal_scope, $internal_write, $internal_payload;)*
        }
    };
}

operations!(flat_operations, methods);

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
    /// Who is calling.
    pub caller: Caller,
}

/// Who opens a connection, as its handshake claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Caller {
    /// A client of this environment's user.
    Operator,
    /// Another viz server.
    Peer(PeerHello),
    /// A thread's agent reaching its tools through `viz mcp`. Once the
    /// handshake succeeds, the connection carries newline-delimited MCP.
    Thread(ThreadBinding),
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
