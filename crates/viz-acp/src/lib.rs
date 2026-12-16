//! Supervised ACP harness sessions, normalized into [`HarnessEvent`]s.
//!
//! One [`Session`] is one harness subprocess (its own process group, killed
//! when the session drops) speaking stable ACP v1 through
//! `agent-client-protocol`'s client connection. Everything the harness
//! reports arrives on the session's [`Events`] stream as plain
//! `viz-protocol` data with adapter-minted [`EntryId`](viz_protocol::EntryId)s:
//! text and thought blocks get one id per contiguous block, tool calls keep
//! theirs across updates.
//!
//! A session restores a native session id when the harness can (`resume`,
//! else `load` with its replay muted). Otherwise it starts fresh and prefixes
//! the caller's plain-text transcript seed to the first prompt.
//!
//! Questions (permission requests and form elicitations) arrive as
//! [`PendingQuestion`]s that live only in memory and validate answers before
//! the harness sees them. viz's
//! MCP tools reach the harness over ACP (`mcp/message`) when it supports that,
//! otherwise as a stdio subprocess descriptor; see [`McpTools`].

mod adapter;
mod convert;
mod error;
mod harness;
mod mcp;
mod question;
mod session;

pub use crate::{
    adapter::{Events, HarnessEvent, TurnEnd},
    error::Error,
    harness::HarnessConfig,
    mcp::{McpStdio, McpTools},
    question::{InvalidAnswer, PendingQuestion},
    session::{Attachment, PromptInput, Session, SessionSetup},
};
