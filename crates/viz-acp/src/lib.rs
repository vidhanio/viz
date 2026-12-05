//! Supervised ACP v1 clients, sessions, and turn folding.
//!
//! RPCs use the SDK's v1 request, response, notification, and envelope types.
//! The internal process module documents the transport and shutdown contract.
//! [`Session`] binds a single
//! session to a process, filters load history, and folds observed updates into
//! entries, tool patches, and a live tail. [`ClientEvents`] supplies the
//! caller's request channel and optional host terminals.
//!
//! # Fallback decisions
//!
//! | Operation | Native path | Fallback |
//! | --- | --- | --- |
//! | Restore | `session/resume`, then `session/load` with content replay filtered from the bound session | Create a new session and insert the caller's rendered transcript as context in the next prompt. |
//! | Title | `session/set_title` when advertised | Return a local title for the caller to persist. |
//! | Options | `session/options` when advertised | A prompt-free session reports options. Select the requested model there to discover dependent choices. Delete the disposable session when supported. |
//!
//! A missing method can trigger the same fallback as an absent capability.
//! Other errors propagate because the operation may already have taken effect.
//! The caller controls the replay text and its context budget. A handoff is
//! included as historical context alongside the first new user prompt.
//! Interrupted prompts have no idempotency key and aren't retried.
//!
//! Standard skill blocks and skill command metadata belong to the
//! [ACP v2 draft](https://github.com/agentclientprotocol/agent-client-protocol/commit/281608f).
//! This v1 client accepts skills presented as slash commands.
//! Rich reports remain on the library boundary until a caller maps them into
//! its own storage or UI.

mod capabilities;
mod client;
mod config;
mod connection;
mod error;
mod failure;
mod housekeeping;
mod interaction;
mod lifecycle;
mod local_io;
mod options;
mod probe;
mod process;
mod prompt;
mod session;
mod settings;
mod tool;
mod transcript;
mod turn;

pub use agent_client_protocol::v1::schema::{self, StopReason};
pub use capabilities::Capabilities;
use client::Client;
pub use config::HarnessConfig;
use connection::UpdateSink;
pub use error::Error;
pub use failure::{TurnFailure, run_failure};
pub use housekeeping::{
    Housekeeping, LoadedTurn, SavedSession, housekeep, load_history, saved_sessions,
};
pub use interaction::{ClientEvents, ClientRequest};
pub use lifecycle::{OpenSession, SessionSetup};
pub use local_io::TerminalAccess;
pub use options::{Catalog, Desired, Selection};
pub use probe::{catalog, refresh};
pub use process::Harnesses;
pub use prompt::{StoredAttachment, build_prompt};
pub use session::{
    FinalOutput, Finished, Follow, Outcome, Prompt, Session, SessionSnapshot, stop_reason_name,
};
pub use settings::{Command, Skill};
pub use tool::ToolPatch;
pub use transcript::{Output, Transcript};
pub use viz_protocol::{
    Body, Compaction, CompactionStatus, LiveTurn, Media, Plan, PlanContent, PlanEntry,
    PlanPriority, PlanStatus, Segment, TextKind, ToolCall, TranscriptEntry as Entry,
};

/// One update and the wall-clock observation time supplied to the pure fold.
#[derive(Debug, Clone)]
pub struct ObservedUpdate {
    pub update: schema::SessionUpdate,
    pub observed_at: i64,
}
