//! The wire contract for viz servers and clients.
//!
//! Protocol types carry durable entries, live updates, and watch cursors.
//! Pure operations on those types define how every consumer interprets the
//! same wire data.
//!
//! Each request's params type implements [`Method`], which names the method on
//! the wire and its result type.

mod binding;
mod bots;
mod catalog;
mod connections;
mod drafts;
mod encoding;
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

pub use binding::{InvalidBinding, SegmentBinding};
pub use bots::{
    Bot, BotCommit, BotDefinition, BotDescriptor, BotHistory, BotHome, BotSchedule, BotSettings,
    CancelReminder, DiscordConnection, DiscordSettings, Dream, DreamIdle, DreamList, DreamSettings,
    DreamState, HistoryHit, HistoryHits, InvalidMessageRef, ListDreams, ListReminders, MessageRef,
    OpenBotHome, React, ReadBotHistory, Reminder, ReminderList, ReminderState, Reply, RevertBot,
    ScheduleSource, ScheduleTarget, ScheduleTiming, SearchHistory, SetReminder, ShowBot,
    StartDream, TokenSource, UnsentPart, UnsentState,
};
pub use catalog::{
    AgentInfo, CheckoutHead, ContextUsage, Harness, HarnessIcon, Project, ThreadWorktree,
    WorktreeTarget,
};
pub use connections::{
    AnswerChild, CancelChild, CancelDelivery, ChildQuestion, ChildThread, ChildThreads,
    ChildWaited, DeliveryCancelled, Environment, EnvironmentList, EnvironmentStatus, ListChildren,
    ListEnvironments, Notification, ReadChild, ReadChildQuestion, ReadThreadState, Run, RunKind,
    RunState, RunStatus, SendChild, SpawnChild, ThreadStateResult, ThreadWait, ThreadWaitEnd,
    ThreadWaited, ThreadsWaited, Unwatch, WaitChild, WaitEnd, WaitResult, WaitThread, WaitThreads,
    WaitUntil, Watch, WorkspaceChange,
};
pub use drafts::{DeleteDraft, Draft, DraftBody, DraftSummary, DraftWritten, ReadDraft, SaveDraft};
pub use encoding::{
    Encoded, Json, JsonNumber, JsonObject, JsonValue, WireBytes, decode, encode, encoded_len,
};
pub use folders::{BrowseFolders, FolderEntries, FolderEntry, FolderIssue};
pub use form::{FieldKind, FieldOption, FormParseError, QuestionField};
pub use git::{
    GitChangePaths, GitChanges, GitChangesFile, GitCheckout, GitDiff, GitDiffContent,
    GitDiffLineKind, GitFailure, GitFileDiff, GitFileKind, GitHunk, GitLineStats, GitObservation,
    GitStatus, ReadGitDiff, ReadGitStatus, UnwatchGit, WatchGit,
};
pub use history::{
    AttachmentCapabilities, BlobRef, Entry, EntryAnchor, EntryData, EntryPage, EntryReaction,
    HighlightSpan, ListEntries, PlanEntry, PlanPriority, PlanStatus, PromptAttachment, PromptCause,
    ReactionAuthor, RunCheckpoint, RunEnd, RunFailure, RunFailureCertainty, RunFailureReason,
    SearchHit, SearchHits, SearchThreads, StopReason, TaskOutcome, TurnTokens, TurnUsage,
    UsageCost,
};
pub use ids::{
    BlobDigest, BotHandle, DraftId, DreamId, EntryId, EnvironmentId, HarnessRequestId, HostId,
    IdParseError, IdempotencyKey, InvalidKey, ProjectId, ReminderId, RunId, SegmentId, ThreadId,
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
    ListBranches, ListProjects, ListRequests, ListWorktrees, MoveThread, Moved, OptionChange,
    Patch, ProjectList, ProjectResult, PutBlob, ReadBlob, ReadEntry, ReadFile, ReadFileBytes,
    ReadRequestBody, RemoveProject, RemoveWorktree, RenameProject, RequestPage, RetrySetup,
    SearchFiles, SendInput, Sent, StopScope, StopThread, Stopped, ThreadDeleted, UpdateThread,
    Worktree, WorktreeList,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
pub use stream::{
    Delta, DirectoryPage, GitSnapshot, NoticeSeverity, SessionNotice, Snapshot, ThreadChange,
    ThreadSnapshot, WatchGeneration, WatchWorkspace, WorkspaceSnapshot,
};
pub use threads::{
    ConfigOption, DependentChoice, DependentOption, ForkThread, LaunchIdentity, LaunchThread,
    Launched, ListThreads, NotOffered, OptionChoice, OptionControl, OptionRole, OptionValue,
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
pub const PROTOCOL_VERSION: u32 = 62;

/// The first request on every connection: the client's handshake.
pub const HELLO: &str = "hello";

/// Which authenticated callers may invoke a protocol method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodScope(u8);

impl MethodScope {
    /// A bot's agent, in its home thread. It has a thread's tools too.
    pub const BOT: Self = Self(1 << 3);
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
    /// Reads the handler value when the caller does not need the revision.
    fn response_value(response: Self::WireResponse) -> Self::Response;
}

mod private {
    pub trait Sealed {}
}

const OP: MethodScope = MethodScope::OPERATOR;
const PEER: MethodScope = MethodScope::PEER;
const OP_PEER: MethodScope = MethodScope::OPERATOR.union(MethodScope::PEER);
const THREAD: MethodScope = MethodScope::THREAD;
const OP_THREAD: MethodScope = MethodScope::OPERATOR.union(MethodScope::THREAD);
const BOT: MethodScope = MethodScope::BOT;
const OP_BOT: MethodScope = MethodScope::OPERATOR.union(MethodScope::BOT);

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
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident;)*) => {
        $(
        impl private::Sealed for $params {}
        impl Method for $params {
            const NAME: &'static str = $name;
            const SCOPE: MethodScope = $scope;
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
/// <lane> <Params> => "<wire name>", <Response>, <scope>, <plain|revisioned>;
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
                List: service $crate::ListEnvironments => "environments.list", EnvironmentList, OP_THREAD, plain;
            }
            cli "thread" ThreadOperation {
                List: service $crate::ListThreads => "threads.list", ThreadList, OP_PEER, plain;
                Read: service $crate::ListEntries => "thread.entries", EntryPage, OP_PEER, plain;
                Stop: service $crate::StopThread => "thread.stop", Stopped, OP_PEER, plain;
                Update: service $crate::UpdateThread => "thread.update", ThreadUpdated, OP_PEER, revisioned;
                Move: service $crate::MoveThread => "thread.move", Moved, OP_PEER, plain;
                Configure: service $crate::ConfigureThread => "thread.configure", Empty, OP, plain;
                Search: service $crate::SearchThreads => "threads.search", SearchHits, OP_PEER, plain;
                Fork: service $crate::ForkThread => "thread.fork", Launched, OP_PEER, plain;
                RetrySetup: service $crate::RetrySetup => "thread.retry_setup", Empty, OP, plain;
                Delete: service $crate::DeleteThread => "thread.delete", ThreadDeleted, OP, plain;
            }
            cli "harness" HarnessOperation {
                Options: service $crate::HarnessOptions => "harnesses.options", HarnessOptionsResult, OP_PEER, plain;
            }
            cli "bot" BotOperation {
                Show: service $crate::ShowBot => "bot.show", Bot, OP, plain;

                History: service $crate::ReadBotHistory => "bot.history", BotHistory, OP, plain;
                Revert: service $crate::RevertBot => "bot.revert", BotCommit, OP, plain;
                Home: service $crate::OpenBotHome => "bot.home", BotHome, OP, plain;
                Reminders: service $crate::ListReminders => "reminders.list", ReminderList, OP, plain;
                CancelReminder: service $crate::CancelReminder => "reminders.cancel", Reminder, OP_BOT, plain;
                Dream: service $crate::StartDream => "bot.dream", Dream, OP, plain;
                Dreams: service $crate::ListDreams => "bot.dreams", DreamList, OP, plain;
            }
            cli "thread draft" DraftOperation {
                Read: service $crate::ReadDraft => "draft.read", Option<DraftBody>, OP, plain;
                Set: service $crate::SaveDraft => "draft.save", DraftWritten, OP, revisioned;
                Clear: service $crate::DeleteDraft => "draft.delete", DraftWritten, OP, revisioned;
            }
            cli "project" ProjectOperation {
                Add: service $crate::CreateProject => "project.create", ProjectResult, OP_PEER, plain;
                List: service $crate::ListProjects => "projects.list", ProjectList, OP_PEER, plain;
                Branches: service $crate::ListBranches => "project.branches", BranchList, OP_PEER, plain;
                Worktrees: service $crate::ListWorktrees => "worktrees.list", WorktreeList, OP_PEER, plain;
                RemoveWorktree: service $crate::RemoveWorktree => "worktree.remove", Empty, OP_PEER, plain;
                Diff: service $crate::ReadGitDiff => "git.diff", GitDiff, OP, plain;
                Files: service $crate::SearchFiles => "files.search", FileList, OP, plain;
            }
            internal {
                service $crate::ReadBlob => "blob.read", BlobContent, OP, plain;
                service $crate::ReadFileBytes => "file.read", FileBytes, OP, plain;
                service $crate::ReadEntry => "entry.read", EntryContent, OP_PEER, plain;
                service $crate::ReadRequestBody => "request.body", RequestBody, OP_PEER, plain;
                service $crate::PutBlob => "blob.put", BlobInfo, OP, plain;
                service $crate::CancelChild => "agent.cancel", ChildThread, OP_THREAD, plain;
                service $crate::SetReminder => "remind", Reminder, BOT, plain;
                service $crate::SearchHistory => "history.search", HistoryHits, BOT, plain;
                service $crate::React => "react", Empty, BOT, plain;
                service $crate::Reply => "reply", Empty, BOT, plain;
                service $crate::SpawnChild => "agent.spawn", ChildThread, THREAD, plain;
                service $crate::SendChild => "agent.send", ChildThread, THREAD, plain;
                service $crate::ListChildren => "agent.list", ChildThreads, THREAD, plain;
                service $crate::ReadChild => "agent.show", ChildThread, THREAD, plain;
                service $crate::ReadChildQuestion => "agent.question", ChildQuestion, THREAD, plain;
                service $crate::AnswerChild => "agent.answer", AnsweredRequest, THREAD, plain;
                service $crate::WaitChild => "agent.wait", ChildWaited, THREAD, plain;
                service $crate::WaitThread => "thread.wait", WaitResult, OP_PEER, plain;
                service $crate::WaitThreads => "threads.wait", ThreadsWaited, PEER, plain;
                service $crate::ReadThreadState => "thread.state", ThreadStateResult, OP_PEER, plain;
                service $crate::ListRequests => "requests.list", RequestPage, OP_PEER, plain;
                service $crate::TriageThread => "thread.triage", Triaged, OP_PEER, revisioned;
                service $crate::CancelWork => "thread.cancel_work", Empty, OP, plain;
                service $crate::CancelDelivery => "delivery.cancel", DeliveryCancelled, OP_PEER, plain;
                service $crate::RenameProject => "project.rename", Empty, OP_PEER, revisioned;
                service $crate::BrowseFolders => "folders.browse", FolderEntries, OP, plain;
                checkout $crate::WatchGit => "git.watch", GitSnapshot, OP, plain;
                checkout $crate::UnwatchGit => "git.unwatch", Empty, OP, plain;
                service $crate::ReadGitStatus => "git.status", GitStatus, OP, plain;
                service $crate::RemoveProject => "project.remove", Empty, OP_PEER, plain;
                service $crate::ReadFile => "files.read", FileContent, OP, plain;
                service $crate::LaunchThread => "thread.launch", Launched, OP_PEER, plain;
                service $crate::SendInput => "thread.send", Sent, OP_PEER, plain;
                session $crate::Watch => "thread.watch", Snapshot<ThreadSnapshot>, OP, plain;
                session $crate::WatchWorkspace => "workspace.watch", DirectoryPage, OP, plain;
                session $crate::Unwatch => "thread.unwatch", Empty, OP, plain;
                service $crate::AnswerRequest => "thread.answer", AnsweredRequest, OP_PEER, plain;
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
            $($verb:ident: $lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident;)*
        })*
        internal {
            $($internal_lane:ident $internal_params:ty => $internal_name:literal, $internal_response:ty, $internal_scope:ident, $internal_write:ident;)*
        }
    ) => {
        $callback! {
            $($($lane $params => $name, $response, $scope, $write;)*)*
            $($internal_lane $internal_params => $internal_name, $internal_response, $internal_scope, $internal_write;)*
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
    /// A thread's agent reaching its tools through `viz mcp`, bound to the
    /// segment its session runs in. Once the handshake succeeds, the
    /// connection carries newline-delimited MCP.
    Thread(SegmentBinding),
    /// Another viz server opening its one link here. Once the handshake
    /// succeeds, the connection carries the link's sessions, each opened by
    /// that server and starting with a handshake of its own.
    Link {
        /// The calling environment.
        source: String,
    },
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

/// Tailnet admission outcome shared with proxied clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// `LocalAPI` could not identify both endpoints.
    Unidentified,
    /// Both addresses belong to one node.
    SameNode,
    /// At least one node has tags.
    Tagged,
    /// The nodes have different owners.
    OtherUser,
}

impl Refusal {
    /// Human-readable reason for a failed connection.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unidentified => "Tailnet identity unavailable",
            Self::SameNode => "Both endpoints belong to the same tailnet node",
            Self::Tagged => "Tagged tailnet nodes cannot connect",
            Self::OtherUser => "The tailnet nodes have different owners",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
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
    /// Tailnet admission failed.
    Refused(Refusal),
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
    /// The environment's persistent identity, minted with its database.
    pub environment_id: EnvironmentId,
    /// Identity of the machine serving workspace paths.
    pub host: HostId,
    /// Configured ACP harnesses, as last reported.
    pub harnesses: Vec<Harness>,
    /// Static descriptors of configured bots and retained repositories.
    pub bots: Vec<BotDescriptor>,
}
