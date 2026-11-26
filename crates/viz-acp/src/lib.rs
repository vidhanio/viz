//! Supervised ACP v1 clients, sessions, turn folding, and caller-supplied MCP
//! tools.
//!
//! RPCs use the SDK's v1 request, response, notification, and envelope types.
//! The internal process module documents the transport and shutdown contract.
//! [`Session`] binds a single
//! session to a process, filters load history, and folds observed updates into
//! entries, tool patches, and a live tail. [`ClientEvents`] supplies the
//! caller's request channel and optional host terminals.
//! Bound MCP tools share one turn scope across HTTP, stdio relay, and ACP.
//!
//! # Fallback decisions
//!
//! | Operation | Native path | Fallback |
//! | --- | --- | --- |
//! | Fork | `session/fork` when advertised | Create a new session and insert the caller's rendered transcript as context in the next prompt. |
//! | Restore | `session/resume`, then `session/load` with content replay filtered from the bound session | Create a new session with the same context handoff as fork. |
//! | Title | `session/set_title` when advertised | Return a local title for the caller to persist. |
//! | Options | `session/options` when advertised | A prompt-free session reports options. Select the requested model there to discover dependent choices. Delete the disposable session when supported. |
//!
//! A missing method can trigger the same fallback as an absent capability.
//! Other errors propagate because the operation may already have taken effect.
//! The caller controls the replay text, including the fork point and context
//! budget. A handoff is included as historical context alongside the first new
//! user prompt. Interrupted prompts have no idempotency key and aren't retried.
//!
//! # Installed harnesses
//!
//! Probed with local harness credentials in isolated working directories. All
//! initialized, opened a new session, reported config options, completed a
//! read-and-shell turn, and returned `cancelled` on request. A dash means a
//! capability was absent or the interaction was not observed in these prompts.
//!
//! | Harness | Options RPC | Reopen after restart | Native fork | Native steer advertised | MCP advertised | Permission seen | Form seen | Host I/O seen |
//! | --- | --- | --- | --- | --- | --- | --- | --- | --- |
//! | claude-agent-acp 0.108.0 | yes | resume | yes | yes | HTTP, SSE, ACP | — | yes | — |
//! | codex-acp 2.7.0 | — | resume | yes | yes | HTTP | — | yes | — |
//! | agy 1.5.13 | — | resume | — | — | stdio | yes | yes | — |
//! | omp 19.0.1 | — | resume | yes | yes | HTTP, SSE | yes | yes | read, terminal |
//! | pi-acp 0.0.34 | — | load | — | — | stdio schema only | — | — | — |
//!
//! All five advertised images; all except pi advertised embedded resources.
//! None advertised audio or archive in the probe. Claude advertised title,
//! status, providers, auth status/logout, and system prompt override. Codex
//! advertised title, providers, logout, and system prompt append. agy sent
//! duplicate camel/snake capability fields, advertised logout and additional
//! directories, and described system prompt append in vendor metadata.
//! agy, Claude, and Codex advertised additional directories. The standard
//! `auth/status` succeeded on Claude. Codex returned method-not-found despite
//! its legacy `_meta.authStatus` marker. omp returned an internal error from
//! the unadvertised options RPC. Pi replays user, agent, and tool updates
//! during load, reports effort as both config options and legacy modes, and
//! accepts MCP declarations without connecting them. Claude's MCP-over-ACP
//! bridge asks for stateless MCP discovery before listing tools. A real tool
//! call succeeded with Claude over ACP and HTTP and with agy over stdio.
//! Claude also accepted a native steer during a running turn.
//!
//! Standard skill blocks and skill command metadata belong to the
//! [ACP v2 draft](https://github.com/agentclientprotocol/agent-client-protocol/commit/281608f).
//! This v1 client accepts skills presented as slash commands.
//! Rich reports remain on the library boundary until a caller maps them into
//! its own storage or UI.

pub mod bridge;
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
pub mod mcp;
mod options;
mod probe;
mod process;
mod prompt;
mod receipts;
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
pub use failure::{TurnFailure, availability};
pub use housekeeping::{
    Housekeeping, LoadedTurn, SavedSession, housekeep, load_history, saved_sessions,
};
pub use interaction::{ClientEvents, ClientRequest};
pub use lifecycle::{OpenSession, SessionSetup};
pub use local_io::TerminalAccess;
pub use mcp::Mcp;
pub use options::{Catalog, Desired, Selection};
pub use probe::{catalog, refresh};
pub use process::drain_processes;
pub use prompt::{StoredAttachment, build_prompt};
pub use receipts::Receipts;
pub use session::{Outcome, Prompt, Session, SessionSnapshot, stop_reason_name};
pub use settings::{Command, Skill};
pub use tool::ToolPatch;
pub use transcript::{Output, Transcript};
pub use viz_protocol::{
    Body, Compaction, CompactionStatus, LiveTurn, Media, Plan, PlanContent, PlanEntry,
    PlanPriority, PlanStatus, Segment, TextKind, ToolCall, TranscriptEntry as Entry, VizLink,
};

/// One update and the wall-clock observation time supplied to the pure fold.
#[derive(Debug, Clone)]
pub struct ObservedUpdate {
    pub update: schema::SessionUpdate,
    pub observed_at: i64,
}
