use crossterm::event::Event;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{SendOutcome, Timer},
};

use crate::{Geometry, effect::LaunchOrigin};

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
