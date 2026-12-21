use crossterm::event::Event;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{FileEntry, SendOutcome, ThreadSummary, Timer},
};

use crate::{Geometry, attach::AttachmentMeta, effect::LaunchOrigin};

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
}
