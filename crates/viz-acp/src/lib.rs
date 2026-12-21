//! Supervised ACP harness sessions normalized into [`HarnessEvent`]s.

mod adapter;
mod convert;
mod error;
mod harness;
mod link;
mod probe;
mod question;
mod session;
mod settings;
mod turn;

pub use crate::{
    adapter::{Events, HarnessEvent},
    error::{Error, ReconcileError},
    harness::{HarnessConfig, INHERITED_ENV, ProcessTracker},
    probe::{
        ProbeError, ProbeSnapshot, ThinkingProbe, probe_harness, probe_model_thinking,
        probe_model_thinking_details,
    },
    question::{InvalidAnswer, PendingQuestion},
    session::{Attachment, PromptInput, Session, SessionSetup},
    turn::{CancelMode, TurnEnd},
};
