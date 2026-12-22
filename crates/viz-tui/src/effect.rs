use viz_app::{
    DraftTarget, EnvId, ThreadKey,
    protocol::{Patch, QuestionAnswer, RequestId, ThreadSettings},
};

/// One discrete `thread.update` metadata mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataChange {
    Rename { title: String },
    Archive,
    Unarchive,
    SetUnread(bool),
    AutoRead,
}

/// What initiated a thread launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOrigin {
    /// An explicit CLI prompt launched with no pre-existing new-thread draft.
    Startup,
    /// Interactive composer submission or a launch into a chosen worktree.
    NewThread,
}

/// Synchronous side effects emitted by [`crate::App::reduce`].
#[derive(Debug)]
pub enum Effect {
    Open(ThreadKey),
    Close(ThreadKey),
    Send(ThreadKey),
    Stop(ThreadKey),
    Older(ThreadKey),
    Answer(ThreadKey, RequestId, QuestionAnswer),
    /// Load read-only scheduled timers for one bot on one environment.
    LoadBotTimers {
        env: EnvId,
        bot: String,
    },
    /// Launch a new thread from the active new-thread draft. Only explicit
    /// submission (or a fresh startup prompt) may consume the draft.
    LaunchDraft {
        env: EnvId,
        origin: LaunchOrigin,
    },
    Save(String),
    Restore,
    Editor(String),
    /// Fetch `@` mention file candidates asynchronously.
    BrowseFiles {
        env: EnvId,
        root: String,
        query: String,
        request_id: u64,
    },
    /// Read and validate one local attachment file.
    AttachFile {
        target: DraftTarget,
        path: String,
    },
    /// Remove one pending draft attachment.
    DetachAttachment {
        target: DraftTarget,
        index: usize,
    },
    /// Validate and persist thread settings or harness selection.
    UpdateThread {
        key: ThreadKey,
        harness: Patch<String>,
        settings: ThreadSettings,
    },
    /// Re-probe the harness catalog on one environment.
    RefreshHarnesses {
        env: EnvId,
    },
    /// Learn which thinking levels one model offers.
    DiscoverThinking {
        env: EnvId,
        harness: String,
        model: String,
    },
    /// Search transcripts across the connected environments.
    Search {
        request_id: u64,
        query: String,
        envs: Vec<EnvId>,
    },
    /// Force a fresh subscription usage probe on each environment.
    RefreshUsage {
        request_id: u64,
        envs: Vec<EnvId>,
    },
    /// Apply a title, archive, or unread metadata update.
    UpdateMetadata {
        key: ThreadKey,
        change: MetadataChange,
    },
    /// Permanently delete a thread.
    DeleteThread {
        key: ThreadKey,
    },
    /// Fork a thread with an optional title and worktree branch.
    ForkThread {
        source: ThreadKey,
        title: Option<String>,
        worktree_branch: Option<String>,
    },
    /// Launch a new thread in an explicit directory/worktree using the active
    /// new-thread settings.
    LaunchThreadIn {
        env: EnvId,
        cwd: String,
        worktree_branch: Option<String>,
        title: Option<String>,
    },
    /// Discard one thread's persisted local draft.
    ClearDraft {
        key: ThreadKey,
    },
    /// Persist a failed `/new <prompt>` into an environment's new-thread draft.
    RecoverNewThreadDraft {
        env: EnvId,
        text: String,
    },
    /// List repository worktrees for one workflow request.
    LoadWorktrees {
        request_id: u64,
        env: EnvId,
        path: String,
    },
    /// List repository branches for one workflow request.
    LoadBranches {
        request_id: u64,
        env: EnvId,
        path: String,
    },
    /// Load older transcript pages until the target entry is inside the
    /// loaded window.
    LoadHistory {
        key: ThreadKey,
        target: viz_app::protocol::EntryId,
        entry_seq: i64,
    },
    /// Launch a fresh thread with an explicit prompt without consuming any
    /// saved thread or new-thread draft.
    LaunchNew {
        env: EnvId,
        prompt: String,
    },
    Quit,
}
