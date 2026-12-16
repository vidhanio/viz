//! JSON wire envelope, typed RPC requests and responses, errors, and push
//! events.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use crate::{
    ids::{EntryId, RequestId, ThreadId, TimerId, TurnId},
    types::{
        AttachmentData, AttachmentInput, ChildSummary, DeltaKind, Entry, EntryCursor, FileContent,
        FileEntry, GitBranch, GitDiff, GitStatus, GitTarget, GitWorktree, HarnessOption, Hello,
        NoticeLevel, OptionValue, Patch, PermissionPolicy, QuestionAnswer, SearchHit, SlashCommand,
        SubscriptionUsage, ThreadDeleted, ThreadDetail, ThreadLiveState, ThreadRef, Timer,
        TurnSummary, WaitOutcome, WorkspaceSnapshot, WorktreeMode,
    },
};

/// Single frame envelope exchanged over `[u32 big-endian len][UTF-8 JSON]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMessage {
    /// Client-to-server RPC request correlated by `id`.
    Request {
        /// Monotonic per-connection request identifier.
        id: u64,
        /// Request payload.
        request: Request,
    },
    /// Server-to-client reply matching a prior request `id`.
    Response {
        /// Request identifier being answered.
        id: u64,
        /// Typed success response or RPC error.
        result: Result<Response, RpcError>,
    },
    /// Server-to-client asynchronous push event.
    Event {
        /// Event payload.
        event: Event,
    },
}

/// Machine-readable RPC error category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Referenced resource does not exist.
    NotFound,
    /// Request parameters failed validation.
    InvalidInput,
    /// Operation conflicted with current state.
    Conflict,
    /// Peer, harness, or dependency is currently unavailable.
    Unavailable,
    /// Unexpected internal server failure.
    Internal,
    /// Operation timed out before completing.
    Timeout,
}

impl ErrorCode {
    /// Short snake-case label for display and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
            Self::Timeout => "timeout",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error returned by the server inside [`WireMessage::Response`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct RpcError {
    /// Machine-readable error category.
    pub code: ErrorCode,
    /// Human-readable error message.
    pub message: String,
}

impl RpcError {
    /// Constructs a new RPC error with the given code and message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Constructs a [`ErrorCode::NotFound`] error.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// Constructs an [`ErrorCode::InvalidInput`] error.
    #[must_use]
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    /// Constructs a [`ErrorCode::Conflict`] error.
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    /// Constructs an [`ErrorCode::Unavailable`] error.
    #[must_use]
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    /// Constructs an [`ErrorCode::Internal`] error.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// Constructs a [`ErrorCode::Timeout`] error.
    #[must_use]
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Timeout, message)
    }
}

/// Typed client-to-server RPC request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum Request {
    /// Negotiate protocol version and read environment metadata.
    #[serde(rename = "hello")]
    Hello {
        /// Protocol version spoken by the client.
        protocol_version: u32,
    },
    /// Fetch the full workspace snapshot (threads, pinned repositories,
    /// harnesses, bots, subscriptions).
    #[serde(rename = "workspace.snapshot")]
    WorkspaceSnapshot,
    /// Force a fresh probe of subscription usage limits.
    #[serde(rename = "subscriptions.refresh")]
    SubscriptionsRefresh,
    /// Create a new thread and optionally submit an initial prompt.
    ///
    /// A peer creating a remote child supplies the explicit `cwd` chosen for
    /// the destination machine and a `parent` reference so the destination can
    /// record `parent_env`/`parent_id`.
    #[serde(rename = "thread.launch")]
    ThreadLaunch {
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
        /// Optional model identifier.
        model: Option<String>,
        /// Initial desired harness options.
        options: BTreeMap<String, OptionValue>,
        /// Optional permission policy override; omitted uses the configured
        /// bot or harness default.
        permissions: Option<PermissionPolicy>,
        /// Optional initial prompt to send immediately.
        prompt: Option<String>,
        /// Attachments for the initial prompt.
        attachments: Vec<AttachmentInput>,
    },
    /// Read full live details for a thread.
    #[serde(rename = "thread.get")]
    ThreadGet {
        /// Target thread identifier.
        id: ThreadId,
    },
    /// Read a page of transcript entries for a thread.
    ///
    /// Entries are ordered ascending by sequence number. `Latest` returns the
    /// newest page; `Before` pages backwards; `After` pages forwards.
    #[serde(rename = "thread.entries")]
    ThreadEntries {
        /// Target thread identifier.
        id: ThreadId,
        /// Page cursor.
        cursor: EntryCursor,
        /// Maximum number of entries to return.
        limit: Option<u32>,
    },
    /// Queue a prompt for a thread, starting a turn when it is idle.
    #[serde(rename = "thread.send")]
    ThreadSend {
        /// Target thread identifier.
        id: ThreadId,
        /// Prompt text.
        text: String,
        /// Inline base64 attachments.
        attachments: Vec<AttachmentInput>,
    },
    /// Stop the currently running turn in a thread.
    #[serde(rename = "thread.stop")]
    ThreadStop {
        /// Target thread identifier.
        id: ThreadId,
    },
    /// Steer the busy turn of a thread with additional input.
    #[serde(rename = "thread.steer")]
    ThreadSteer {
        /// Target thread identifier.
        id: ThreadId,
        /// Steering input text.
        text: String,
        /// Inline base64 attachments.
        attachments: Vec<AttachmentInput>,
    },
    /// Update thread metadata or desired harness options.
    #[serde(rename = "thread.update")]
    ThreadUpdate {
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
        /// Patch for the selected model identifier.
        #[serde(default)]
        model: Patch<String>,
        /// Replacement for the complete desired-options map when present.
        options: Option<BTreeMap<String, OptionValue>>,
        /// Replacement permission policy when present.
        permissions: Option<PermissionPolicy>,
    },
    /// Move a thread to a new working directory.
    #[serde(rename = "thread.move")]
    ThreadMove {
        /// Target thread identifier.
        id: ThreadId,
        /// New working directory path.
        cwd: String,
    },
    /// Fork a thread's transcript up to an optional entry sequence.
    #[serde(rename = "thread.fork")]
    ThreadFork {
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
    },
    /// Permanently delete a thread and its attachments.
    #[serde(rename = "thread.delete")]
    ThreadDelete {
        /// Target thread identifier.
        id: ThreadId,
    },
    /// Block until a thread settles or asks a question.
    #[serde(rename = "thread.wait")]
    ThreadWait {
        /// Target thread identifier.
        id: ThreadId,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    },
    /// Block until one turn reaches a terminal state; questions do not end
    /// this wait.
    #[serde(rename = "thread.wait_turn")]
    ThreadWaitTurn {
        /// Target thread identifier.
        id: ThreadId,
        /// Turn whose terminal outcome is awaited.
        turn_id: TurnId,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    },
    /// Remove a queued turn before it starts executing.
    #[serde(rename = "thread.cancel_queued")]
    ThreadCancelQueued {
        /// Target thread identifier.
        id: ThreadId,
        /// Queued turn identifier.
        turn_id: TurnId,
    },
    /// Subscribe this connection to live entries and stream deltas for a
    /// thread, returning the current detail and latest entries page.
    #[serde(rename = "thread.subscribe")]
    ThreadSubscribe {
        /// Target thread identifier.
        id: ThreadId,
    },
    /// Unsubscribe this connection from live events for a thread.
    #[serde(rename = "thread.unsubscribe")]
    ThreadUnsubscribe {
        /// Target thread identifier.
        id: ThreadId,
    },
    /// Answer a pending interactive ACP question on a thread.
    #[serde(rename = "question.answer")]
    QuestionAnswer {
        /// Thread owning the pending question.
        thread_id: ThreadId,
        /// Pending question identifier.
        request_id: RequestId,
        /// User or agent answer payload.
        answer: QuestionAnswer,
    },
    /// Spawn a child subagent thread locally or on a peer environment.
    ///
    /// This operation is routed to the daemon owning the parent thread. It
    /// resolves the destination environment and selects the destination
    /// working directory, then creates the child there through that peer's
    /// `thread.launch` with an explicit `cwd` and `parent` reference.
    #[serde(rename = "agent.spawn")]
    AgentSpawn {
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
        /// Optional model identifier.
        model: Option<String>,
        /// Optional idempotency key unique per parent thread.
        dedup_key: Option<String>,
    },
    /// List subagents spawned by a parent thread.
    #[serde(rename = "agent.list")]
    AgentList {
        /// Local parent thread identifier.
        parent_id: ThreadId,
    },
    /// Show detailed status for one subagent.
    #[serde(rename = "agent.show")]
    AgentShow {
        /// Subagent thread reference.
        child: ThreadRef,
    },
    /// Build a child summary from a thread local to this environment.
    #[serde(rename = "agent.show_local")]
    AgentShowLocal {
        /// Local child thread identifier.
        thread_id: ThreadId,
    },
    /// Send a follow-up prompt to an existing subagent.
    #[serde(rename = "agent.send")]
    AgentSend {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Follow-up prompt text.
        text: String,
        /// Inline base64 attachments.
        attachments: Vec<AttachmentInput>,
    },
    /// Wait until a subagent finishes or blocks on a question.
    #[serde(rename = "agent.wait")]
    AgentWait {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Optional wait timeout in milliseconds.
        timeout_ms: Option<u64>,
    },
    /// Answer a pending question raised by a subagent.
    #[serde(rename = "agent.answer")]
    AgentAnswer {
        /// Subagent thread reference.
        child: ThreadRef,
        /// Pending question identifier.
        request_id: RequestId,
        /// Answer payload.
        answer: QuestionAnswer,
    },
    /// Cancel a running subagent turn.
    #[serde(rename = "agent.cancel")]
    AgentCancel {
        /// Subagent thread reference.
        child: ThreadRef,
    },
    /// Read Git working-tree status for a thread or path.
    #[serde(rename = "git.status")]
    GitStatus {
        /// Target checkout.
        target: GitTarget,
    },
    /// Read the combined unified Git diff for a thread or path.
    #[serde(rename = "git.diff")]
    GitDiff {
        /// Target checkout.
        target: GitTarget,
        /// Optional repository-relative path filter.
        path: Option<String>,
    },
    /// List local and remote-tracking branches for a Git repository.
    #[serde(rename = "git.branches")]
    GitBranches {
        /// Target checkout.
        target: GitTarget,
    },
    /// List worktrees for a Git repository.
    #[serde(rename = "git.worktrees")]
    GitWorktrees {
        /// Target checkout.
        target: GitTarget,
    },
    /// Read a UTF-8 file relative to a root directory.
    #[serde(rename = "file.read")]
    FileRead {
        /// Base directory path.
        root: String,
        /// Relative file path inside `root`.
        path: String,
        /// Optional maximum byte cap before truncation.
        max_bytes: Option<u64>,
    },
    /// List entries in a directory relative to a root directory.
    #[serde(rename = "file.browse")]
    FileBrowse {
        /// Base directory path.
        root: String,
        /// Optional subdirectory relative to `root`.
        path: Option<String>,
    },
    /// Download a stored thread attachment by digest.
    #[serde(rename = "attachment.get")]
    AttachmentGet {
        /// Owning thread identifier.
        thread_id: ThreadId,
        /// Content digest of the attachment.
        digest: String,
    },
    /// Full-text search across transcript entries.
    #[serde(rename = "search")]
    Search {
        /// FTS5 query string.
        query: String,
        /// Optional thread filter.
        thread_id: Option<ThreadId>,
        /// Maximum number of hits to return.
        limit: Option<u32>,
    },
    /// Schedule a one-shot reminder or recurring timer for a bot.
    #[serde(rename = "bot.remind")]
    BotRemind {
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
    },
    /// List scheduled reminders and timers.
    #[serde(rename = "bot.reminders")]
    BotReminders {
        /// Optional bot handle filter (`None` lists all bots).
        bot: Option<String>,
    },
    /// Cancel a scheduled reminder or timer.
    #[serde(rename = "bot.cancel_reminder")]
    BotCancelReminder {
        /// Timer identifier to remove.
        id: TimerId,
    },
}

/// Typed server-to-client RPC response matching [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Void acknowledgement for mutations with no return payload.
    Ok,
    /// Reply to [`Request::Hello`].
    Hello(Hello),
    /// Reply to [`Request::WorkspaceSnapshot`].
    WorkspaceSnapshot(WorkspaceSnapshot),
    /// Reply to [`Request::SubscriptionsRefresh`].
    Subscriptions {
        /// Latest subscription usage limits.
        subscriptions: Vec<SubscriptionUsage>,
    },
    /// Reply to thread creation, fetch, update, move, or fork.
    Thread(Box<ThreadDetail>),
    /// Reply to [`Request::ThreadDelete`].
    ThreadDeleted(ThreadDeleted),
    /// Reply to [`Request::ThreadEntries`].
    Entries {
        /// Transcript entries ordered ascending by sequence number.
        entries: Vec<Entry>,
        /// Summaries for turns referenced by `entries`.
        turns: Vec<TurnSummary>,
        /// Whether additional entries exist beyond `limit` in the paging
        /// direction.
        has_more: bool,
    },
    /// Reply to [`Request::ThreadSubscribe`].
    ///
    /// Carries the thread detail and latest entry page from the same actor
    /// step that registered the subscription. Events for later changes follow
    /// this response on the connection, so applying them to the installed
    /// baseline is ordered and requires no separate detail or entries fetch.
    ThreadSubscribed {
        /// Current full live thread details.
        detail: Box<ThreadDetail>,
        /// Latest transcript entries ordered ascending by sequence number.
        entries: Vec<Entry>,
        /// Summaries for turns referenced by `entries`.
        turns: Vec<TurnSummary>,
        /// Whether older entries exist before `entries`.
        has_more: bool,
    },
    /// Reply to [`Request::ThreadSend`] or [`Request::AgentSend`].
    Turn(TurnSummary),
    /// Reply to [`Request::ThreadWait`] or [`Request::AgentWait`].
    Wait {
        /// Outcome of the wait operation.
        outcome: WaitOutcome,
    },
    /// Reply to [`Request::AgentSpawn`] or [`Request::AgentShow`].
    Child(ChildSummary),
    /// Reply to [`Request::AgentList`].
    Children {
        /// Subagents owned by the requested parent thread.
        children: Vec<ChildSummary>,
    },
    /// Reply to [`Request::GitStatus`].
    GitStatus(GitStatus),
    /// Reply to [`Request::GitDiff`].
    GitDiff(GitDiff),
    /// Reply to [`Request::GitBranches`].
    GitBranches {
        /// Local and remote-tracking branches.
        branches: Vec<GitBranch>,
    },
    /// Reply to [`Request::GitWorktrees`].
    GitWorktrees {
        /// Repository worktrees.
        worktrees: Vec<GitWorktree>,
    },
    /// Reply to [`Request::FileRead`].
    FileContent(FileContent),
    /// Reply to [`Request::FileBrowse`].
    Files {
        /// Matching or listed filesystem entries.
        entries: Vec<FileEntry>,
    },
    /// Reply to [`Request::AttachmentGet`].
    Attachment(AttachmentData),
    /// Reply to [`Request::Search`].
    SearchHits {
        /// Matching transcript snippets.
        hits: Vec<SearchHit>,
    },
    /// Reply to [`Request::BotRemind`].
    Timer(Timer),
    /// Reply to [`Request::BotReminders`].
    Timers {
        /// Scheduled timers.
        timers: Vec<Timer>,
    },
}

/// Asynchronous push event sent by the server over an active connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Workspace thread summaries or pinned repositories changed; clients
    /// refresh the snapshot as needed.
    ThreadsChanged,
    /// A thread was permanently deleted.
    ThreadDeleted {
        /// Deleted thread identifier.
        id: ThreadId,
    },
    /// A durable transcript entry was inserted or updated in place.
    EntryUpserted {
        /// Inserted or updated entry.
        entry: Entry,
    },
    /// A turn summary was created or changed (enqueue, start, or finish).
    TurnUpserted(TurnSummary),
    /// Ephemeral coalesced streaming output chunk (not persisted to SQLite).
    StreamDelta {
        /// Owning thread identifier.
        thread_id: ThreadId,
        /// Entry currently being streamed.
        entry_id: EntryId,
        /// Output stream channel.
        kind: DeltaKind,
        /// Appended text chunk.
        chunk: String,
    },
    /// Live in-memory state update for a subscribed thread.
    ThreadLive {
        /// Target thread identifier.
        thread_id: ThreadId,
        /// Current live state, carrying the pending question when blocked.
        state: ThreadLiveState,
        /// Updated harness options when reported by the session.
        available_options: Option<Vec<HarnessOption>>,
        /// Updated slash commands when reported by the session.
        commands: Option<Vec<SlashCommand>>,
    },
    /// Out-of-band server notice surfaced to the user.
    Notice {
        /// Severity level.
        level: NoticeLevel,
        /// Human-readable message.
        message: String,
    },
    /// Subscription usage limits changed; replaces the previous list.
    SubscriptionsChanged {
        /// Complete current subscription usage list.
        subscriptions: Vec<SubscriptionUsage>,
    },
}
