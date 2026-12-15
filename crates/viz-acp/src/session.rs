//! The session subsystem: a bound ACP session, its turn driver, and its live
//! update normalizer.
//!
//! Four owners split the work:
//! - [`bound_session`] owns the bound handle: harness lifecycle, native
//!   identity, capabilities, options, and observed snapshots.
//! - [`turn_driver`] drives prepared prompts and idle turns: cancel and steer,
//!   retry and replay, and turn settlement output.
//! - [`normalizer`] folds harness updates into observed session state, tool and
//!   terminal tracking, and coalesced output queues.
//! - [`Connection`](crate::connection::Connection) and
//!   [`process`](crate::process) own the transport framing and process-group
//!   RAII.

mod bound_session;
mod normalizer;
mod turn_driver;

pub use bound_session::{
    FallbackInstructions, Session, SessionControl, SessionLaunch, SessionSnapshot,
};
pub use normalizer::{SessionCommand, SessionSink};
pub use turn_driver::{
    DeliveredPrompt, FinalOutput, Finished, Follow, InstructionsDelivery, Outcome, OutputBatch,
    Prompt, Publish, Retry,
};
