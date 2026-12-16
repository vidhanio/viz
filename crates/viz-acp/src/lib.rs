//! Supervised ACP harness sessions normalized into [`HarnessEvent`]s.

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
    harness::{HarnessConfig, INHERITED_ENV},
    mcp::{McpStdio, McpTools},
    question::{InvalidAnswer, PendingQuestion},
    session::{Attachment, PromptInput, Session, SessionSetup},
};
