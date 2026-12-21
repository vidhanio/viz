//! Turn completion outcomes and the single-running-turn gate.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use agent_client_protocol::v1::schema::{PromptResponse, StopReason};
use viz_protocol::TurnOutcome;

use crate::Error;

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Cancelled,
    Failed { message: String },
}

impl TurnEnd {
    #[must_use]
    pub const fn outcome(&self) -> TurnOutcome {
        match self {
            Self::Completed => TurnOutcome::Completed,
            Self::Cancelled => TurnOutcome::Cancelled,
            Self::Failed { .. } => TurnOutcome::Failed,
        }
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { message } => Some(message),
            Self::Completed | Self::Cancelled => None,
        }
    }

    pub(crate) fn from_response(
        result: Result<PromptResponse, agent_client_protocol::Error>,
    ) -> Self {
        let stop = match result {
            Ok(response) => response.stop_reason,
            Err(error) => {
                return Self::Failed {
                    message: error.to_string(),
                };
            }
        };
        let message = match stop {
            StopReason::Cancelled => return Self::Cancelled,
            StopReason::MaxTokens => "the model reached its output token limit",
            StopReason::MaxTurnRequests => "the harness reached its request limit for one turn",
            StopReason::Refusal => "the model refused to continue",
            StopReason::EndTurn | _ => return Self::Completed,
        };
        Self::Failed {
            message: message.to_owned(),
        }
    }
}

/// Gate admitting one running turn at a time and remembering closure.
#[derive(Debug, Clone)]
pub struct Gate(Arc<AtomicU8>);

impl Gate {
    const EXITED: u8 = 2;
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;

    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(Self::IDLE)))
    }

    pub(crate) fn start(&self) -> Result<(), Error> {
        match (self.0).compare_exchange(
            Self::IDLE,
            Self::RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(Self::RUNNING) => Err(Error::Busy),
            Err(_) => Err(Error::Exited),
        }
    }

    pub(crate) fn finish(&self) {
        self.0.store(Self::IDLE, Ordering::Release);
    }

    pub(crate) fn close(&self) -> bool {
        self.0.swap(Self::EXITED, Ordering::AcqRel) == Self::RUNNING
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}
