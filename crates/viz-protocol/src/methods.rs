//! Typed RPC methods: one params struct per wire method, its [`Request`]
//! variant, and the [`Response`] variant that carries its output.
//!
//! A params struct serializes flat under the `method` tag, so
//! `ThreadGet { id }` is `{"method": "thread.get", "id": "thr_…"}` on the
//! wire and a method without fields is just `{"method": "workspace.snapshot"}`.

use serde::{Deserialize, Serialize};

use crate::{
    AttachmentData, AttachmentInput, ChildSummary, EntryCursor, EntryPage, FileContent, FileEntry,
    GitBranch, GitTarget, GitWorktree, HarnessInfo, Method, Patch, RequestId, Response, SearchHit,
    SubscriptionUsage, ThreadBaseline, ThreadDeleted, ThreadDetail, ThreadId, ThreadRef,
    ThreadSettings, Timer, TimerId, TurnId, TurnSummary, UnexpectedResponse, WaitOutcome,
    WorktreeMode,
};

/// A [`Method`] a caller may send directly over a connection someone else
/// manages.
///
/// Every method is direct except the ones that change connection state the
/// owner tracks: the `hello` handshake and thread (un)subscription, which
/// mint and drop the subscription ids its event filtering depends on. Those
/// are marked `@connection` in the [`methods!`] table.
///
/// ```compile_fail
/// use viz_protocol::{DirectMethod, methods};
///
/// fn assert_direct<M: DirectMethod>() {}
/// assert_direct::<methods::Hello>();
/// ```
///
/// ```compile_fail
/// use viz_protocol::{DirectMethod, methods};
///
/// fn assert_direct<M: DirectMethod>() {}
/// assert_direct::<methods::ThreadSubscribe>();
/// ```
///
/// ```compile_fail
/// use viz_protocol::{DirectMethod, methods};
///
/// fn assert_direct<M: DirectMethod>() {}
/// assert_direct::<methods::ThreadUnsubscribe>();
/// ```
pub trait DirectMethod: Method {}

/// Defines each method's params struct, wires it into [`Request`], and
/// implements [`Method`] by matching the one [`Response`] variant that
/// answers it.
///
/// Every method also implements [`DirectMethod`] unless it is marked
/// `@connection` (connection-managed: only the connection owner sends it).
///
/// ```text
/// /// Docs.
/// "wire.name" => Name { field: Type, .. } -> Output { Response::Variant(x) => x };
/// "wire.name" => Unit -> Output { Response::Ok => () };
/// @connection "wire.name" => Name { .. } -> Output { .. };
/// ```
macro_rules! methods {
    (@direct $name:ident) => {
        impl DirectMethod for $name {}
    };
    (@direct $name:ident connection) => {};
    (@params $(#[doc = $doc:literal])* $name:ident) => {
        $(#[doc = $doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub struct $name;
    };
    (@params $(#[doc = $doc:literal])* $name:ident {
        $( $(#[$field_meta:meta])* $field:ident : $field_ty:ty ),*
    }) => {
        $(#[doc = $doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub struct $name {
            $( $(#[$field_meta])* pub $field: $field_ty, )*
        }
    };
    (
        $(
            $(#[doc = $doc:literal])*
            $(@$managed:ident)? $wire:literal => $name:ident
            $({
                $( $(#[$field_meta:meta])* $field:ident : $field_ty:ty ),* $(,)?
            })?
            -> $output:ty { $pattern:pat => $value:expr };
        )*
    ) => {
        $(
            methods!(@params $(#[doc = $doc])* $name $({ $( $(#[$field_meta])* $field: $field_ty ),* })?);
            methods!(@direct $name $($managed)?);

            impl From<$name> for Request {
                fn from(params: $name) -> Self {
                    Self::$name(params)
                }
            }

            impl Method for $name {
                const NAME: &'static str = $wire;
                type Output = $output;

                fn decode(response: Response) -> Result<$output, UnexpectedResponse> {
                    match response {
                        $pattern => Ok($value),
                        other => Err(UnexpectedResponse::new(Self::NAME, other)),
                    }
                }
            }
        )*

        /// Client-to-server RPC request: one variant per typed method.
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "method")]
        pub enum Request {
            $(
                $(#[doc = $doc])*
                #[serde(rename = $wire)]
                $name($name),
            )*
        }

        impl Request {
            /// Wire method name of this request.
            #[must_use]
            pub const fn method(&self) -> &'static str {
                match self {
                    $( Self::$name(_) => $wire, )*
                }
            }
        }
    };
}

methods! {
    /// Negotiate protocol version and read environment metadata.
    @connection "hello" => Hello {
        /// Protocol version spoken by the client.
        protocol_version: u32,
    } -> crate::Hello { Response::Hello(hello) => hello };

    /// Fetch the full workspace snapshot (threads, pinned repositories,
    /// harnesses, bots, subscriptions).
    "workspace.snapshot" => WorkspaceSnapshot
        -> crate::WorkspaceSnapshot { Response::WorkspaceSnapshot(snapshot) => snapshot };

    /// Force a fresh probe of subscription usage limits.
    "subscriptions.refresh" => SubscriptionsRefresh
        -> Vec<SubscriptionUsage> { Response::Subscriptions { subscriptions } => subscriptions };

    /// Re-read the harness catalog.
    "harnesses.refresh" => HarnessesRefresh
        -> Vec<HarnessInfo> { Response::Harnesses { harnesses } => harnesses };

    /// Create a new thread and optionally submit an initial prompt.
    ///
    /// A peer creating a remote child supplies the explicit `cwd` chosen for
    /// the destination machine and a `parent` reference so the destination can
    /// record `parent_env`/`parent_id`.
    "thread.launch" => ThreadLaunch {
        /// Explicit working directory on the target environment.
        cwd: String,
        /// Optional parent thread reference when this is a subagent child.
        parent: Option<ThreadRef>,
        /// Optional preallocated thread identifier for idempotent launches.
        thread_id: Option<ThreadId>,
        /// Optional preallocated identifier for the initial prompt turn.
        turn_id: Option<TurnId>,
        /// Optional initial title.
        title: Option<String>,
        /// Optional branch name to create an isolated managed worktree.
        worktree_branch: Option<String>,
        /// Optional harness identifier.
        harness: Option<String>,
        /// Initial desired harness settings.
        #[serde(default)]
        settings: ThreadSettings,
        /// Optional initial prompt to send immediately.
        prompt: Option<String>,
        /// Attachments for the initial prompt.
        attachments: Vec<AttachmentInput>,
    } -> ThreadDetail { Response::Thread(detail) => *detail };

    /// Read full live details for a thread.
    "thread.get" => ThreadGet {
        /// Target thread identifier.
        id: ThreadId,
    } -> ThreadDetail { Response::Thread(detail) => *detail };

    /// Read a page of transcript entries for a thread.
    ///
    /// Entries are ordered ascending by sequence number. `Latest` returns the
    /// newest page; `Before` pages backwards; `After` pages forwards.
    "thread.entries" => ThreadEntries {
        /// Target thread identifier.
        id: ThreadId,
        /// Page cursor.
        cursor: EntryCursor,
        /// Maximum number of entries to return.
        limit: Option<u32>,
    } -> EntryPage { Response::Entries(page) => page };

    /// Queue a prompt for a thread, starting a turn when it is idle.
    ///
    /// A client-chosen `turn_id` makes the send idempotent: resending the same
    /// `turn_id` to the same thread returns the existing turn.
    "thread.send" => ThreadSend {
        /// Target thread identifier.
        id: ThreadId,
        /// Prompt text.
        text: String,
        /// Inline base64 attachments.
        attachments: Vec<AttachmentInput>,
        /// Optional client-generated turn identifier for idempotent retries.
        #[serde(default)]
        turn_id: Option<TurnId>,
    } -> TurnSummary { Response::Turn(turn) => turn };

    /// Stop the currently running turn in a thread.
    "thread.stop" => ThreadStop {
        /// Target thread identifier.
        id: ThreadId,
    } -> () { Response::Ok => () };

    /// Update thread metadata or desired harness settings.
    "thread.update" => ThreadUpdate {
        /// Target thread identifier.
        id: ThreadId,
        /// Updated display title.
        title: Option<String>,
        /// Updated archive flag.
        archived: Option<bool>,
        /// Updated unread flag.
        unread: Option<bool>,
        /// Patch for the selected harness identifier.
        #[serde(default)]
        harness: Patch<String>,
        /// Replacement for the thread's desired settings when present;
        /// accepted at any time and applied from the next turn.
        settings: Option<ThreadSettings>,
    } -> ThreadDetail { Response::Thread(detail) => *detail };

    /// Move a thread to a new working directory.
    "thread.move" => ThreadMove {
        /// Target thread identifier.
        id: ThreadId,
        /// New working directory path.
        cwd: String,
    } -> ThreadDetail { Response::Thread(detail) => *detail };

    /// Fork a thread's transcript up to an optional entry sequence.
    "thread.fork" => ThreadFork {
        /// Source thread identifier.
        id: ThreadId,
        /// Copy entries up to and including this sequence number (all if
        /// `None`).
        up_to_seq: Option<i64>,
        /// Optional title for the forked thread.
        title: Option<String>,
        /// Optional branch name to create an isolated managed worktree for the
        /// forked thread.
        worktree_branch: Option<String>,
    } -> ThreadDetail { Response::Thread(detail) => *detail };

    /// Permanently delete a thread and its attachments.
    "thread.delete" => ThreadDelete {
        /// Target thread identifier.
        id: ThreadId,
    } -> ThreadDeleted { Response::ThreadDeleted(deleted) => deleted };

    /// Block until a thread settles or asks a question.
    "thread.wait" => ThreadWait {
        /// Target thread identifier.
        id: ThreadId,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    } -> WaitOutcome { Response::Wait { outcome } => outcome };

    /// Block until one turn reaches a terminal state; questions do not end
    /// this wait.
    "thread.wait_turn" => ThreadWaitTurn {
        /// Target thread identifier.
        id: ThreadId,
        /// Turn whose terminal outcome is awaited.
        turn_id: TurnId,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    } -> WaitOutcome { Response::Wait { outcome } => outcome };

    /// Remove a queued turn before it starts executing.
    "thread.cancel_queued" => ThreadCancelQueued {
        /// Target thread identifier.
        id: ThreadId,
        /// Queued turn identifier.
        turn_id: TurnId,
    } -> () { Response::Ok => () };

    /// Subscribe this connection to revisioned live events for a thread,
    /// returning the baseline they apply to.
    @connection "thread.subscribe" => ThreadSubscribe {
        /// Target thread identifier.
        id: ThreadId,
    } -> ThreadBaseline { Response::ThreadSubscribed(baseline) => baseline };

    /// Unsubscribe this connection from live events for a thread.
    @connection "thread.unsubscribe" => ThreadUnsubscribe {
        /// Target thread identifier.
        id: ThreadId,
    } -> () { Response::Ok => () };

    /// Answer a pending interactive ACP question on a thread.
    "question.answer" => QuestionAnswer {
        /// Thread owning the pending question.
        thread_id: ThreadId,
        /// Pending question identifier.
        request_id: RequestId,
        /// User or agent answer payload.
        answer: crate::QuestionAnswer,
    } -> () { Response::Ok => () };

    /// Spawn a child subagent thread locally or on a peer environment.
    ///
    /// This operation is routed to the daemon owning the parent thread. It
    /// resolves the destination environment and selects the destination
    /// working directory, then creates the child there through that peer's
    /// `thread.launch` with an explicit `cwd` and `parent` reference.
    "agent.spawn" => AgentSpawn {
        /// Local parent thread identifier.
        parent_id: ThreadId,
        /// Task prompt for the subagent.
        prompt: String,
        /// Optional subagent title.
        title: Option<String>,
        /// Optional target environment (`None` runs locally).
        env: Option<String>,
        /// Whether to inherit the working tree or create an isolated worktree.
        worktree: WorktreeMode,
        /// Optional harness identifier.
        harness: Option<String>,
        /// Desired harness settings for the subagent.
        #[serde(default)]
        settings: ThreadSettings,
        /// Optional idempotency key unique per parent thread.
        dedup_key: Option<String>,
    } -> ChildSummary { Response::Child(child) => child };

    /// List subagents spawned by a parent thread.
    "agent.list" => AgentList {
        /// Local parent thread identifier.
        parent_id: ThreadId,
    } -> Vec<ChildSummary> { Response::Children { children } => children };

    /// Show detailed status for one subagent.
    "agent.show" => AgentShow {
        /// Subagent thread reference.
        child: ThreadRef,
    } -> ChildSummary { Response::Child(child) => child };

    /// Build a child summary from a thread local to this environment.
    "agent.show_local" => AgentShowLocal {
        /// Local child thread identifier.
        thread_id: ThreadId,
    } -> ChildSummary { Response::Child(child) => child };

    /// Send a follow-up prompt to an existing subagent.
    "agent.send" => AgentSend {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Follow-up prompt text.
        text: String,
        /// Inline base64 attachments.
        attachments: Vec<AttachmentInput>,
    } -> TurnSummary { Response::Turn(turn) => turn };

    /// Wait until a subagent finishes or blocks on a question.
    "agent.wait" => AgentWait {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    } -> WaitOutcome { Response::Wait { outcome } => outcome };

    /// Answer a pending question raised by a subagent.
    "agent.answer" => AgentAnswer {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Pending question identifier.
        request_id: RequestId,
        /// Answer payload.
        answer: crate::QuestionAnswer,
    } -> () { Response::Ok => () };

    /// Cancel a running subagent turn.
    "agent.cancel" => AgentCancel {
        /// Subagent thread reference.
        child: ThreadRef,
    } -> () { Response::Ok => () };

    /// List local and remote-tracking branches for a Git repository.
    "git.branches" => GitBranches {
        /// Target checkout.
        target: GitTarget,
    } -> Vec<GitBranch> { Response::GitBranches { branches } => branches };

    /// List worktrees for a Git repository.
    "git.worktrees" => GitWorktrees {
        /// Target checkout.
        target: GitTarget,
    } -> Vec<GitWorktree> { Response::GitWorktrees { worktrees } => worktrees };

    /// Read a UTF-8 file relative to a root directory.
    "file.read" => FileRead {
        /// Base directory path.
        root: String,
        /// Relative file path inside `root`.
        path: String,
        /// Optional maximum byte cap before truncation.
        max_bytes: Option<u64>,
    } -> FileContent { Response::FileContent(content) => content };

    /// List entries in a directory relative to a root directory.
    "file.browse" => FileBrowse {
        /// Base directory path.
        root: String,
        /// Optional subdirectory relative to `root`.
        path: Option<String>,
    } -> Vec<FileEntry> { Response::Files { entries } => entries };

    /// Download a stored thread attachment by digest.
    "attachment.get" => AttachmentGet {
        /// Owning thread identifier.
        thread_id: ThreadId,
        /// Content digest of the attachment.
        digest: String,
    } -> AttachmentData { Response::Attachment(data) => data };

    /// Full-text search across transcript entries.
    "search" => Search {
        /// FTS5 query string.
        query: String,
        /// Optional thread filter.
        thread_id: Option<ThreadId>,
        /// Maximum number of hits to return.
        limit: Option<u32>,
    } -> Vec<SearchHit> { Response::SearchHits { hits } => hits };

    /// Schedule a one-shot reminder or recurring timer for a bot.
    "bot.remind" => BotRemind {
        /// Bot handle.
        bot: String,
        /// Trigger time as a Unix timestamp in milliseconds.
        due_at: i64,
        /// Optional 5-field cron expression for recurring timers.
        recurrence: Option<String>,
        /// Prompt delivered when the timer fires.
        prompt: String,
        /// Optional Discord channel identifier for routing replies.
        reply_to: Option<String>,
    } -> Timer { Response::Timer(timer) => timer };

    /// List scheduled reminders and timers.
    "bot.reminders" => BotReminders {
        /// Optional bot handle filter (`None` lists all bots).
        bot: Option<String>,
    } -> Vec<Timer> { Response::Timers { timers } => timers };

    /// Cancel a scheduled reminder or timer.
    "bot.cancel_reminder" => BotCancelReminder {
        /// Timer identifier to remove.
        id: TimerId,
    } -> () { Response::Ok => () };
}
