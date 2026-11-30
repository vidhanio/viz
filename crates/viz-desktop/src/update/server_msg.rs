//! Typed messages pushed from the background server runtime or blocking
//! platform tasks into [`super::server::update`].

use viz_client::protocol::{
    ConfigOption, Entry, EntryAnchor, EntryData, EntryId, EntryPage, Environment, FileContent,
    FileSearchMatch, Forked, Harness, HarnessRequestId, LiveDelta, Project, SearchHit, Task,
    ThreadId, ThreadState, ThreadSummary, WorkspaceChange,
};

use crate::{
    effects::LoadedAttachments,
    model::{AttachmentTarget, Checkouts, SessionId, Status},
};

/// Events pushed from the background server runtime or blocking platform tasks.
#[derive(Debug)]
pub enum ServerMsg {
    /// The server accepted an interactive triage action.
    Triaged {
        thread: ThreadId,
        settled: bool,
        undo_title: Option<&'static str>,
        prior: viz_client::protocol::Lifecycle,
    },
    /// Git status or RPC reply routed to [`super::git`].
    Git(super::GitMsg),
    /// Configured display endpoint string.
    Endpoint(String),
    /// Connection status changed (connecting or error).
    StatusChanged(Status),
    /// Initial handshake and workspace bootstrap succeeded.
    Connected {
        /// Active session identifier for subsequent session-scoped events.
        session: SessionId,
        /// Server version string.
        version: String,
        /// Active environment id reported by `hello`.
        environment: String,
        /// Whether workspace paths belong to the desktop host.
        local_host: bool,
        /// Monotonic workspace revision of the initial snapshot.
        rev: u64,
        /// Available environments.
        environments: Vec<Environment>,
        /// Available harnesses in this environment.
        harnesses: Vec<Harness>,
        /// Initial project list sorted for display.
        projects: Vec<Project>,
        /// Unsent drafts.
        drafts: Vec<viz_client::protocol::Draft>,
        /// Initial thread list sorted for display.
        threads: Vec<ThreadSummary>,
        /// Initial delegated task list.
        tasks: Vec<Task>,
        /// Thread already watched during reconnect, if any.
        watched: Option<ThreadId>,
    },
    /// Reply to an agent approval or question request finished.
    RequestAnswered {
        /// Request id that was answered.
        request: HarnessRequestId,
        /// Completion result or error string.
        result: Result<(), String>,
    },
    /// Authoritative project, thread, and task snapshot arrived.
    WorkspaceSynced {
        /// Environment id that produced the snapshot.
        environment: String,
        /// Monotonic workspace revision of this snapshot.
        rev: u64,
        /// Projects sorted for display.
        projects: Vec<Project>,
        /// Unsent drafts.
        drafts: Vec<viz_client::protocol::Draft>,
        /// Threads sorted for display.
        threads: Vec<ThreadSummary>,
        /// Delegated tasks tracked in this environment.
        tasks: Vec<Task>,
    },
    /// Coalesced revisioned workspace entity delta arrived.
    WorkspaceDelta {
        /// Environment id that produced the delta.
        environment: String,
        /// Monotonic workspace revision after applying `changes`.
        rev: u64,
        /// Incremental entity mutations.
        changes: Vec<WorkspaceChange>,
    },
    /// Authoritative delegated task list snapshot arrived.
    TasksSynced {
        /// Environment id that produced the snapshot.
        environment: String,
        /// Tasks tracked in this environment.
        tasks: Vec<Task>,
    },
    /// Harness catalog refreshed after a server `harnesses.changed` push.
    HarnessesChanged,
    HarnessesSynced {
        ticket: crate::model::Ticket,
        result: Result<Vec<Harness>, String>,
    },
    /// Latest authoritative state of a watched thread.
    ThreadState {
        generation: crate::model::Ticket,
        thread: ThreadId,
        state: Box<ThreadState>,
    },
    /// Incremental ACP live turn delta for a watched thread.
    ThreadLive {
        generation: crate::model::Ticket,
        /// Watched thread id.
        thread: ThreadId,
        /// Delta to apply to the thread's live turn state.
        delta: Box<LiveDelta>,
    },
    /// Transcript reset or incremental entries for a watched thread.
    ThreadView {
        generation: crate::model::Ticket,
        /// Watched thread id.
        thread: ThreadId,
        /// Entries in ascending id order.
        entries: Vec<Entry>,
        /// Whether this replaces the viewport or appends.
        reset: bool,
        /// Exclusive cursor for loading older entries.
        before: Option<EntryId>,
    },
    /// Anchored transcript page finished loading.
    HistoryLoaded {
        generation: crate::model::Ticket,
        ticket: crate::model::Ticket,
        /// Thread id.
        thread: ThreadId,
        /// Anchor that was requested.
        anchor: EntryAnchor,
        /// Entries and cursors, or `None` on failure.
        page: Option<EntryPage>,
    },
    /// Watching a newly selected thread failed; restore the prior watched
    /// thread.
    SelectFailed {
        generation: crate::model::Ticket,
        /// Thread that failed to watch.
        failed: ThreadId,
        /// Previously watched thread, if any.
        previous: Option<ThreadId>,
        /// Error detail for toast.
        error: String,
    },
    /// Model-specific options finished loading for `harness`.
    Configured(crate::model::Ticket),
    HarnessOptionsLoaded {
        ticket: crate::model::Ticket,
        /// Environment id.
        environment: String,
        /// Harness id.
        harness: String,
        /// Model whose options were requested.
        model: String,
        /// Fresh config options or error string.
        result: Result<Vec<ConfigOption>, String>,
    },
    DraftWriteFailed {
        id: viz_client::protocol::DraftId,
        ticket: crate::model::Ticket,
        detail: String,
    },
    DraftWritten {
        id: viz_client::protocol::DraftId,
        ticket: crate::model::Ticket,
        rev: u64,
    },
    SubmissionFinished {
        key: crate::model::submission::SubmissionKey,
        outcome: crate::model::submission::SubmissionOutcome,
    },
    QueuedEditFailed {
        run: viz_client::protocol::RunId,
        recovery: Box<crate::effects::DraftRecovery>,
        detail: String,
    },
    /// Server registered a new project.
    ProjectPalette {
        environment: String,
        request: crate::model::Ticket,
        result: Box<Result<crate::model::projects::ProjectReply, String>>,
    },
    /// Git branches and worktrees finished loading for `project`.
    CheckoutsLoaded {
        ticket: crate::model::Ticket,
        /// Environment id.
        environment: String,
        /// Project path.
        project: String,
        /// Loaded checkouts or error string.
        result: Result<Checkouts, String>,
    },
    /// `@file` completion search finished.
    FileSearchResult {
        /// Monotonic completion request id.
        request: crate::model::Ticket,
        /// Matching ranked file results or error string.
        result: Result<Vec<FileSearchMatch>, String>,
    },
    /// Palette full-text transcript search finished.
    ThreadSearchResult {
        /// Monotonic palette request id.
        request: crate::model::Ticket,
        /// Matching hits or error string.
        result: Result<Vec<SearchHit>, String>,
    },
    /// Blocking attachment loader finished reading files or clipboard image.
    AttachmentsLoaded {
        /// Environment epoch when the load started.
        scope: u64,
        /// Composer target receiving the attachments.
        target: AttachmentTarget,
        /// Encoded attachments and any per-file errors.
        loaded: LoadedAttachments,
    },
    /// Optimistic mutation succeeded on the server.
    MutationOk {
        rev: u64,
        /// Optimistic mutation id.
        op_id: crate::model::Ticket,
    },
    /// Thread triage mutation succeeded with authoritative server lifecycle.
    MutationFailed {
        /// Optimistic mutation id.
        op_id: crate::model::Ticket,
        /// Toast title.
        title: String,
        /// Error detail.
        detail: String,
    },
    /// Unclassified server request failure to surface via toast.
    RequestFailed {
        /// Toast title.
        title: String,
        /// Error detail.
        detail: String,
    },
    /// `thread.fork` created a branched thread.
    ThreadForked {
        ticket: crate::model::Ticket,
        result: Result<Box<Forked>, String>,
        /// Load the excluded prompt into the composer for editing.
        load_prompt: bool,
    },
    /// Content-plane full entry download finished for a trimmed item.
    EntryLoaded {
        ticket: crate::model::Ticket,
        /// Thread id.
        thread: ThreadId,
        /// Stable item key.
        key: String,
        /// Stored entry id.
        entry: EntryId,
        /// Decoded full payload or error string.
        result: Result<Box<EntryData>, String>,
    },
    /// `files.read` (and image content fetch when applicable) finished for the
    /// file preview modal.
    FilePreviewLoaded {
        /// Monotonic preview request serial.
        request: crate::model::Ticket,
        /// Loaded file metadata/body plus optional preview image bytes, or an
        /// error string.
        result: Result<(FileContent, Option<Vec<u8>>), String>,
    },
    /// Content-channel attachment download finished for a stored thread
    /// attachment (`(mime, raw_bytes)`).
    ThreadAttachmentLoaded {
        /// Owning thread id.
        thread: ThreadId,
        /// Attachment SHA-256 id.
        id: String,
        /// Optional preview modal request serial (when `Some`, bytes are
        /// [`viz_client::protocol::ContentVariant::Original`]; when `None`,
        /// bytes are a 1024 px inline preview).
        preview_request: crate::model::timeline::AttachmentRead,
        /// Loaded `(mime, bytes)` or error string.
        result: Result<(String, Vec<u8>), String>,
    },
}
