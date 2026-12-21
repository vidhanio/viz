use viz_app::{
    EnvId, ThreadKey,
    protocol::{QuestionAnswer, RequestId},
};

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
    /// Fetch an image attachment payload asynchronously and decode it.
    FetchAttachment {
        key: ThreadKey,
        digest: String,
        name: String,
    },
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
    Quit,
}
