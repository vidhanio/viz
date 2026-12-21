use crossterm::event::Event;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{SendOutcome, Timer},
};

use crate::{Geometry, effect::LaunchOrigin};

/// Typed result of one asynchronous image-attachment fetch and decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentOutcome {
    /// Decoded and cached successfully.
    Ready {
        /// Decoded pixel width.
        width: u32,
        /// Decoded pixel height.
        height: u32,
    },
    /// Fetch or decode failed; the caller may retry after reopening.
    Failed(String),
}

/// Messages reduced by [`crate::App::reduce`].
#[expect(
    clippy::large_enum_variant,
    reason = "SendOutcome mirrors the wire payload"
)]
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
    /// Async attachment fetch and decode completion for one image.
    AttachmentLoaded {
        key: ThreadKey,
        digest: String,
        outcome: AttachmentOutcome,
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
}
