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
mod fork;
mod form;
mod git;
mod history;
mod ids;
mod interactions;
mod lifecycle;
pub mod limits;
pub mod peer;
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
    ContextUsage, Harness, HarnessIcon, HarnessSession, HarnessSessions, HarnessStatus,
    ImportSession, ListHarnessSessions, Project, ThreadWorktree, WorktreeTarget,
};
pub use connections::{
    CancelTask, ClearTasks, Cleared, DelegateAttachment, DelegateInput, DelegateTask, DeleteTask,
    Environment, EnvironmentList, EnvironmentStatus, ListEnvironments, ListTasks, Notification,
    ReadProject, ReadThreadState, Run, RunKind, RunState, RunStatus, Task, TaskList, TaskResult,
    TaskStatus, TaskStatusRequest, TaskStatusResult, ThreadStateResult, Unwatch, WaitResult,
    WaitThread, Watch, Watching, WorkspaceChange,
};
pub use content::{
    CONTENT_PROTOCOL_VERSION, ConnectionChannel, ContentFrameError, ContentRequest,
    ContentResponse, ContentVariant, decode_content_frame_offset, encode_content_frame,
};
pub use drafts::{DeleteDraft, Draft, DraftLaunch, DraftList, DraftTarget, ListDrafts, SaveDraft};
pub use fold::{FoldedEntry, TranscriptFold, starts_turn};
pub use folders::{
    BrowseFolders, CancelClone, ClonePhase, CloneState, CloneStatus, CreateFolder, FolderCreated,
    FolderEntries, FolderEntry, FolderIssue, InitRepository, ReadClone, StartClone,
};
pub use fork::{ForkPoint, ForkSource, ForkThread, Forked};
pub use form::{FieldKind, FieldOption, FormParseError, QuestionField, question_fields};
pub use git::{
    GitChanges, GitChangesFile, GitFailure, GitFileKind, GitLineStats, GitStatus, UnwatchGit,
    WatchGit,
};
pub use history::{
    AttachmentCapabilities, BlobRef, Entry, EntryAnchor, EntryData, EntryPage, HighlightSpan,
    ListEntries, PlanEntry, PlanPriority, PlanStatus, PromptAttachment, QueuedInput,
    RemoveQueuedInput, RunEnd, SearchHit, SearchHits, SearchThreads, SteerQueuedInput, StopReason,
    TurnTokens, TurnUsage, UpdateQueuedInput, UsageCost,
};
pub use ids::{
    BlobDigest, CloneId, DraftId, EntryId, HarnessRequestId, HostId, IdParseError, IdempotencyKey,
    InvalidKey, ProjectId, RunId, TaskId, ThreadId,
};
pub use interactions::{
    Access, AccessKind, AccessMode, AccessSource, AnswerRequest, AnsweredBy, FormValue,
    NativeAccess, PermissionKind, PermissionOption, RequestAnswer, RequestBody, RequestState,
    RunRequest, SetProjectAccess, SetThreadAccess, Withdrawal,
};
pub use lifecycle::{
    Attention, AutoSettle, Lifecycle, RetitleThread, SettledBy, Shelf, Standing, ThreadUpdated,
    TriageAction, TriageThread, Triaged,
};
pub use project_settings::{
    DefaultCheckout, ProjectAutoSettle, ProjectIcon, ProjectSettings, ProjectSettingsPatch,
};
pub use prompt::{Prompt, PromptAnchor, PromptRef};
pub use requests::{
    BlobInfo, BranchList, ConfigureThread, CreateProject, DeleteThread, Empty, FileBody,
    FileContent, FileList, FileRoot, FileSearchKind, FileSearchMatch, GitBranch, HarnessList,
    HarnessOptions, HarnessOptionsResult, LineWindow, ListBranches, ListHarnesses, ListProjects,
    ListWorktrees, MoveThread, Moved, Patch, ProjectList, ProjectResult, PromoteThread,
    PromotedThread, ReadFile, RemoveProject, RemoveWorktree, ResumeThread, SearchFiles, SendInput,
    SendMode, Sent, StopThread, UpdateProject, UpdateThread, Worktree, WorktreeList,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
pub use stream::{
    Delta, GitSnapshot, Snapshot, StreamId, ThreadChange, ThreadSnapshot, WatchWorkspace,
    WorkspaceSnapshot,
};
pub use threads::{
    CommandSource, ConfigOption, DependentChoice, DependentOption, LaunchThread, Launched,
    ListThreads, OptionChoice, OptionKind, OptionValue, Placement, SlashCommand, ThreadList,
    ThreadState, ThreadStatus, ThreadSummary,
};
pub use tool::{
    Exit, FileOperation, FileTarget, Location, Review, SearchMatch, Terminal, ToolCall,
    ToolCallStatus, ToolContent, ToolDiff, ToolPayload, VizLink,
};
pub use transcript::{
    Body, Compaction, CompactionStatus, ContentBlock, ContentKind, LiveDelta, LiveTextAppend,
    LiveTurn, Media, MediaBlob, Plan, PlanContent, Segment, TextKind, TranscriptEntry,
};
pub use uri::{EntityRef, UriParseError, VizUri};

/// The protocol version this crate speaks.
pub const PROTOCOL_VERSION: u32 = 10;

/// The range implemented by this build.
pub const PROTOCOL_RANGE: ProtocolRange = ProtocolRange {
    min: PROTOCOL_VERSION,
    max: PROTOCOL_VERSION,
};

/// Inclusive protocol versions supported by one side of the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolRange {
    pub min: u32,
    pub max: u32,
}

impl ProtocolRange {
    /// Selects the highest version in the intersection of the two ranges.
    #[must_use]
    pub fn negotiate(self, other: Self) -> Option<u32> {
        let min = self.min.max(other.min);
        let max = self.max.min(other.max);
        (min <= max).then_some(max)
    }
}

impl std::fmt::Display for ProtocolRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}..={}", self.min, self.max)
    }
}

/// WebSocket upgrade path on the Unix socket.
pub const RPC_PATH: &str = "/v2/rpc";

/// Capability bitmask declaring which authenticated caller classes may invoke
/// a protocol method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodScope(u8);

impl MethodScope {
    /// Local MCP adapters that bind the request to the thread grant.
    pub const AGENT: Self = Self(1 << 1);
    /// Initial connection handshake (`hello`).
    pub const HANDSHAKE: Self = Self(1 << 4);
    /// Full operator session (direct or peer-proxied desktop/CLI WebSocket).
    pub const OPERATOR: Self = Self(1 << 0);
    /// Server-to-server durable delegation RPC over an authenticated peer
    /// WebSocket.
    pub const PEER_DELEGATION: Self = Self(1 << 2);
    /// Workspace RPC exposed to MCP tools locally and over peer WebSocket
    /// connections.
    pub const PEER_TOOL: Self = Self(1 << 3);

    /// Combines two capability bitmasks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether `self` and `other` share at least one capability bit.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Human-readable scope labels emitted into `protocol/schema.json`.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.intersects(Self::HANDSHAKE) {
            out.push("handshake");
        }
        if self.intersects(Self::OPERATOR) {
            out.push("operator");
        }
        if self.intersects(Self::AGENT) {
            out.push("agent");
        }
        if self.intersects(Self::PEER_TOOL) {
            out.push("peer_tool");
        }
        if self.intersects(Self::PEER_DELEGATION) {
            out.push("peer_delegation");
        }
        out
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
const OP_AGENT: MethodScope = OP.union(MethodScope::AGENT);
const OP_PEER: MethodScope = MethodScope::OPERATOR.union(MethodScope::PEER_TOOL);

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
    (@schema peer, $entries:ident, $name:literal, $params:ty) => {};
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

/// Supplies the wire method declarations to a callback macro.
#[macro_export]
macro_rules! with_methods {
    ($callback:ident) => {
        $callback! {
            handshake $crate::HelloParams => "hello", Hello, MethodScope::HANDSHAKE;
            server $crate::ListEnvironments => "environments.list", EnvironmentList, OP_AGENT;
            tasks $crate::ListTasks => "tasks.list", TaskList, OP_AGENT;
            tasks $crate::TaskStatusRequest => "task.status", TaskStatusResult, OP_AGENT;
            tasks $crate::CancelTask => "task.cancel", TaskResult, OP_AGENT;
            tasks $crate::DelegateTask => "task.delegate", TaskResult, OP_AGENT;
            tasks $crate::DeleteTask => "task.delete", Empty, OP_AGENT;
            tasks $crate::ClearTasks => "tasks.clear", Cleared, OP_AGENT;
            workspace $crate::WaitThread => "thread.wait", WaitResult, OP_PEER;
            workspace $crate::ReadThreadState => "thread.state", ThreadStateResult, OP_PEER;
            workspace $crate::ReadProject => "project.read", ProjectResult, OP;
            workspace $crate::SteerQueuedInput => "queue.steer", Empty, OP;
            workspace $crate::UpdateQueuedInput => "queue.update", Empty, OP;
            workspace $crate::ListThreads => "threads.list", ThreadList, OP_PEER;
            workspace $crate::UpdateThread => "thread.update", ThreadUpdated, OP_PEER, revisioned;
            workspace $crate::RetitleThread => "thread.retitle", ThreadUpdated, OP_PEER;
            workspace $crate::TriageThread => "thread.triage", Triaged, OP_PEER, revisioned;
            workspace $crate::ConfigureThread => "thread.configure", Empty, OP;
            workspace $crate::StopThread => "thread.stop", Empty, OP_PEER;
            workspace $crate::DeleteThread => "thread.delete", Empty, OP;
            workspace $crate::ListProjects => "projects.list", ProjectList, OP_PEER;
            workspace $crate::ListDrafts => "drafts.list", DraftList, OP;
            workspace $crate::SaveDraft => "draft.save", Empty, OP, revisioned;
            workspace $crate::DeleteDraft => "draft.delete", Empty, OP, revisioned;
            workspace $crate::CreateProject => "project.create", ProjectResult, OP_PEER;
            workspace $crate::UpdateProject => "project.update", Empty, OP_PEER, revisioned;
            workspace $crate::BrowseFolders => "folders.browse", FolderEntries, OP;
            workspace $crate::CreateFolder => "folder.create", FolderCreated, OP;
            checkout $crate::WatchGit => "git.watch", GitSnapshot, OP;
            checkout $crate::UnwatchGit => "git.unwatch", Empty, OP;
            workspace $crate::InitRepository => "git.init", FolderCreated, OP;
            workspace $crate::StartClone => "project.clone", CloneStatus, OP;
            workspace $crate::ReadClone => "project.cloneStatus", CloneStatus, OP;
            workspace $crate::CancelClone => "project.cancelClone", CloneStatus, OP;
            workspace $crate::RemoveProject => "project.remove", Empty, OP_PEER;
            workspace $crate::ListHarnesses => "harnesses.list", HarnessList, OP_PEER;
            workspace $crate::HarnessOptions => "harnesses.options", HarnessOptionsResult, OP_PEER;
            workspace $crate::ListHarnessSessions => "harness.sessions", HarnessSessions, OP;
            workspace $crate::ImportSession => "thread.import", Launched, OP;
            workspace $crate::SearchFiles => "files.search", FileList, OP;
            workspace $crate::ReadFile => "files.read", FileContent, OP;
            workspace $crate::LaunchThread => "thread.launch", Launched, OP_PEER;
            workspace $crate::ForkThread => "thread.fork", Forked, OP_PEER;
            workspace $crate::SendInput => "thread.send", Sent, OP_PEER;
            workspace $crate::ResumeThread => "thread.resume", Sent, OP_PEER;
            session $crate::Watch => "thread.watch", Snapshot<ThreadSnapshot>, OP;
            session $crate::WatchWorkspace => "workspace.watch", Snapshot<WorkspaceSnapshot>, OP;
            session $crate::Unwatch => "thread.unwatch", Watching, OP;
            workspace $crate::SearchThreads => "threads.search", SearchHits, OP_PEER;
            workspace $crate::ListEntries => "thread.entries", EntryPage, OP_PEER;
            workspace $crate::AnswerRequest => "thread.answer", RunRequest, OP_AGENT;
            workspace $crate::SetThreadAccess => "thread.access", Empty, OP;
            workspace $crate::SetProjectAccess => "project.access", Empty, OP;
            workspace $crate::RemoveQueuedInput => "queue.remove", Empty, OP;
            workspace $crate::ListBranches => "project.branches", BranchList, OP_PEER;
            workspace $crate::ListWorktrees => "worktrees.list", WorktreeList, OP_PEER;
            workspace $crate::RemoveWorktree => "worktree.remove", Empty, OP_PEER;
            workspace $crate::MoveThread => "thread.move", Moved, OP_PEER;
            workspace $crate::PromoteThread => "thread.promoteProject", PromotedThread, OP;
            peer $crate::peer::ReceiveTask => "task.receive", peer::Received, MethodScope::PEER_DELEGATION;
            peer $crate::peer::RetractTask => "task.retract", Option<peer::Received>, MethodScope::PEER_DELEGATION;
            peer $crate::peer::ProgressRequest => "task.progress", peer::ProgressResult, MethodScope::PEER_DELEGATION;
            peer $crate::peer::FollowUp => "task.follow_up", bool, MethodScope::PEER_DELEGATION;
        }
    };
}

with_methods!(methods);

/// What kind of client is connecting; decides which notifications it receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    /// Full UI (desktop, mobile): watches whole threads.
    App,
    /// One-off command-line client.
    Cli,
}

/// Identifies a client in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientInfo {
    /// Client kind.
    pub kind: ClientKind,
    /// Client name.
    pub name: String,
}

/// `hello` params: the first request on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelloParams {
    /// Protocol versions supported by the client.
    pub supported: ProtocolRange,
    /// Who is connecting.
    pub client: ClientInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Traffic class for this WebSocket connection (defaults to control).
    #[serde(default, skip_serializing_if = "ConnectionChannel::is_control")]
    pub channel: ConnectionChannel,
}

/// `hello` result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct Hello {
    /// Protocol versions supported by the server.
    pub supported: ProtocolRange,
    /// Negotiated version, absent when the ranges do not overlap.
    pub protocol: Option<u32>,
    /// Server version.
    pub version: String,
    /// The selected environment.
    pub environment: String,
    /// Identity of the machine serving workspace paths.
    pub host: HostId,
}
