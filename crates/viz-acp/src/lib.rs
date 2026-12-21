//! Supervised ACP harness sessions normalized into [`HarnessEvent`]s.

mod adapter;
mod convert;
mod error;
mod harness;
mod question;
mod session;
mod settings;
mod turn;

pub use crate::{
    adapter::{Events, HarnessEvent},
    error::Error,
    harness::{HarnessConfig, INHERITED_ENV, ProcessTracker},
    question::{InvalidAnswer, PendingQuestion},
    session::{Attachment, PromptInput, Session, SessionSetup},
    turn::{CancelMode, TurnEnd},
};
