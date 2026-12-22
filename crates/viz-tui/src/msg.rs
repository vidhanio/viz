use crossterm::event::Event;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{
        EntryId, FileEntry, GitBranch, GitWorktree, SendOutcome, ThreadDeleted, ThreadSummary,
        Timer,
    },
};

use crate::{
    Geometry,
    attach::AttachmentMeta,
    dialog::SearchHitRow,
    effect::{LaunchOrigin, MetadataChange},
};

/// Outcome of loading older transcript history for one pending focus target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryOutcome {
    /// The target entry was reached.
    Found,
    /// Older history was exhausted before the target entry appeared.
    Exhausted,
    /// The bounded page limit was reached.
    PageLimit,
}

/// Messages reduced by [`crate::App::reduce`].
#[derive(Debug)]
pub enum Msg {
    Input(Event),
    Open(ThreadKey),
    Refresh,
    Rendered(Geometry),
    Restore(String),
    Edited(String),
    /// Out-of-band server or runtime notice. Never mutates question
    /// suppression.
    Notice(String),
    /// A fresh CLI startup prompt with no pre-existing draft may launch.
    StartupLaunch,
    /// Typed, keyed elicitation answer completion.
    Answered {
        key: ThreadKey,
        request_id: String,
        outcome: Result<(), String>,
    },
    /// Typed completion for an in-flight prompt send.
    Sent {
        key: ThreadKey,
        revision: u64,
        outcome: Result<SendOutcome, String>,
    },
    /// Read-only bot timer projection completion for `(env, bot)`.
    BotTimersLoaded {
        env: EnvId,
        bot: String,
        result: Result<Vec<Timer>, String>,
    },
    /// Typed completion for a thread launch.
    Launched {
        env: EnvId,
        origin: LaunchOrigin,
        result: Result<ThreadKey, String>,
    },
    /// Process working directory used for new-thread `@` browse roots.
    WorkspaceCwd(String),
    /// Synced lightweight metadata for the current draft's attachments.
    DraftAttachments(Vec<AttachmentMeta>),
    /// Typed completion for one `@` file browse request.
    MentionFilesLoaded {
        request_id: u64,
        env: EnvId,
        root: String,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    },
    /// Typed completion for one `thread.update` settings RPC.
    ThreadUpdated {
        key: ThreadKey,
        result: Result<ThreadSummary, String>,
    },
    /// Typed completion for one harness catalog refresh.
    HarnessesRefreshed {
        env: EnvId,
        result: Result<(), String>,
    },
    /// Typed completion for one thinking-level discovery. The levels
    /// themselves arrive with the pushed catalog.
    ThinkingDiscovered {
        env: EnvId,
        harness: String,
        model: String,
        result: Result<(), String>,
    },
    /// Typed completion for one full-text search request.
    SearchResults {
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
        warning: Option<String>,
    },
    /// Typed completion for one subscription usage refresh.
    UsageRefreshed {
        request_id: u64,
        result: Result<(), String>,
    },
    /// Typed completion for one `thread.update` metadata mutation.
    MetadataUpdated {
        key: ThreadKey,
        change: MetadataChange,
        result: Result<ThreadSummary, String>,
    },
    /// Typed completion for one thread deletion.
    ThreadDeleted {
        key: ThreadKey,
        result: Result<ThreadDeleted, String>,
    },
    /// Typed completion for one thread fork.
    Forked {
        result: Result<ThreadKey, String>,
    },
    /// Typed completion for one worktree listing request.
    WorktreesLoaded {
        request_id: u64,
        result: Result<Vec<GitWorktree>, String>,
    },
    /// Typed completion for one branch listing request.
    BranchesLoaded {
        request_id: u64,
        result: Result<Vec<GitBranch>, String>,
    },
    /// Typed completion for loading older history toward a search target.
    HistoryLoaded {
        key: ThreadKey,
        target: EntryId,
        outcome: Result<HistoryOutcome, String>,
    },
    /// Runtime-only notification that opening a tab failed.
    OpenFailed {
        key: ThreadKey,
        not_found: bool,
    },
    /// A subscribed thread definitively disappeared from its environment.
    ThreadMissing {
        key: ThreadKey,
        message: String,
    },
}
