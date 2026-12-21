use viz_app::{
    EnvId, ThreadKey,
    protocol::{Patch, QuestionAnswer, RequestId, ThreadSettings},
};

use crate::pickers::DraftTarget;

/// What initiated a thread launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOrigin {
    /// An explicit CLI prompt launched with no pre-existing new-thread draft.
    Startup,
    /// Interactive composer submission or explicit empty-thread creation.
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
    /// Create a new empty thread without touching any draft.
    CreateEmptyThread(EnvId),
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
    /// Launch a fresh thread with an explicit prompt without consuming any
    /// saved thread or new-thread draft.
    LaunchNew {
        env: EnvId,
        prompt: String,
    },
    Quit,
}
