//! Turn completion outcomes and the single-running-turn gate.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use agent_client_protocol::v1::schema::{PromptResponse, StopReason};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use viz_protocol::TurnOutcome;

use crate::{Error, adapter::Inbound};

/// How a cancellation request should treat open tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelMode {
    /// Send `session/cancel` immediately, even while tool calls are open.
    Immediate,
    /// Wait until every open tool call has settled before sending
    /// `session/cancel`, or send it now when none are open.
    WhenToolsIdle,
}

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

    #[must_use]
    pub fn from_response(result: Result<PromptResponse, agent_client_protocol::Error>) -> Self {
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

    pub fn start(&self) -> Result<(), Error> {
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

    pub fn finish(&self) {
        let _previous = self.0.compare_exchange(
            Self::RUNNING,
            Self::IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn close(&self) -> bool {
        self.0.swap(Self::EXITED, Ordering::AcqRel) == Self::RUNNING
    }

    pub fn is_closed(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::EXITED
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct Inbox {
    pub tx: mpsc::Sender<Inbound>,
    pub overload: CancellationToken,
}
impl Inbox {
    pub fn send(&self, message: Inbound) {
        Self::deliver(&self.tx, &self.overload, message);
    }

    pub fn deliver(tx: &mpsc::Sender<Inbound>, overload: &CancellationToken, message: Inbound) {
        if overload.is_cancelled() {
            return;
        }
        match tx.try_send(message) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => overload.cancel(),
        }
    }
}
#[derive(Debug, Clone)]
pub struct WeakInbox {
    pub tx: mpsc::WeakSender<Inbound>,
    pub overload: CancellationToken,
}
impl WeakInbox {
    pub fn send(&self, message: Inbound) {
        if let Some(tx) = self.tx.upgrade() {
            Inbox::deliver(&tx, &self.overload, message);
        }
    }
}

/// Marks an unfinished tool call as failed when its turn ends.
pub fn settle_unfinished_tool(call: &mut viz_protocol::ToolCall) {
    call.status = viz_protocol::ToolStatus::Failed;
    call.output = Some(match call.output.take() {
        Some(output) if !output.is_empty() => format!("{output}\n\n{UNFINISHED}"),
        Some(_) | None => UNFINISHED.to_owned(),
    });
}

const UNFINISHED: &str = "The turn ended before this finished.";
