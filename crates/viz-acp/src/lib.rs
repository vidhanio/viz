//! Supervised ACP clients, sessions, and turn folding.
//!
//! Each connection negotiates ACP v2 or v1 at `initialize`. The core speaks
//! v2's schema; the `v1` module adapts a v1 connection to it and holds every
//! v1-only behavior. The internal process module documents the transport and
//! shutdown contract.
//! [`Session`] binds a single
//! session to a process, filters load history, and folds observed updates into
//! entries, tool patches, and a live tail. [`ClientEvents`] supplies the
//! caller's request channel and optional host terminals.
//!
//! # Fallback decisions
//!
//! | Operation | Native path | Fallback |
//! | --- | --- | --- |
//! | Restore | v2: `session/resume` without replay. v1: `session/resume`, then `session/load` with content replay filtered from the bound session | Create a new session and insert the caller's rendered transcript as context in the next prompt. |
//! | Title | `session/set_title` when advertised | Return a local title for the caller to persist. |
//! | Options | `session/options` when advertised | A prompt-free session reports options. Select the requested model there to discover dependent choices. Delete the disposable session when supported. |
//!
//! A missing method can trigger the same fallback as an absent capability.
//! Other errors propagate because the operation may already have taken effect.
//! The caller controls the replay text and its context budget. A seed of
//! earlier history is sent as context alongside a new session's prompt.
//! A v2 prompt carries the caller's idempotency key, so a retried prompt is
//! inserted at most once.
//! Rich reports remain on the library boundary until a caller maps them into
//! its own storage or UI.

mod client;
mod connection;
mod diff;
mod error;
mod failure;
mod housekeeping;
mod interaction;
mod local_io;
mod mcp;
mod options;
mod process;
mod prompt;
mod session;
mod tool;
mod transcript;
mod v1;
mod work;

use agent_client_protocol::v2::schema;
use client::Client;
pub use client::{ForkedSession, OpenSession, SessionSetup, fork_session};
pub use connection::Protocol;
use connection::UpdateSink;
pub use error::Error;
pub use failure::{TurnFailure, run_failure};
pub use housekeeping::{Housekeeping, housekeep};
pub use interaction::{ClientEvents, ClientRequest};
pub use local_io::TerminalAccess;
pub use mcp::{ToolFailure, ToolHost, ToolMessage, ToolServer};
pub use options::{Capabilities, Catalog, Desired, HarnessConfig, Selection, catalog, refresh};
pub use process::Harnesses;
pub use prompt::{FrozenPrompt, StoredAttachment};
pub use session::{
    DeliveredPrompt, FallbackInstructions, FinalOutput, Finished, Follow, InstructionsDelivery,
    Outcome, OutputBatch, Prompt, Publish, Retry, Session, SessionControl, SessionLaunch,
    SessionSnapshot,
};
pub use tool::ToolPatch;
pub use transcript::{Output, Transcript};
pub use viz_protocol::{
    AgentInfo, Body, Compaction, CompactionStatus, LiveTurn, Media, NoticeSeverity, Plan,
    PlanContent, PlanEntry, PlanPriority, PlanStatus, Segment, SessionMessageRecord, SessionNotice,
    SubagentInfo, SubagentState, TextKind, ToolCall, TranscriptEntry as Entry,
};
pub use work::Work;

/// One update and the wall-clock observation time supplied to the pure fold.
#[derive(Debug, Clone)]
pub struct ObservedUpdate {
    pub update: schema::SessionUpdate,
    pub observed_at: i64,
    /// Whether a tool call report is the first the session saw for its call.
    pub sighting: Sighting,
}

/// Whether a report names a tool call the session has not seen before. v2
/// has no separate creation report: the first update for an id creates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sighting {
    New,
    Known,
}
