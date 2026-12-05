//! Pure turn control. The async driver supplies clock readings and tool state.
//!
//! A prompt turn ends when the harness answers its `session/prompt`. An idle
//! turn, which follows output the harness sends on its own, has no answer to
//! wait for: ACP sends no stop signal for it, so it ends once the harness has
//! been quiet for a while with no tools open, or when someone queues input.

use std::time::{Duration, Instant};

/// Updates can share one publish until this delay expires.
const BATCH: Duration = Duration::from_millis(75);
/// A cancelled prompt must settle before the session can be reused.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// How often the cancellation is re-delivered while that grace runs. ACP
/// cancel is a notification with no acknowledgement, so one write can be lost
/// or ignored before the harness ends.
const CANCEL_RETRY: Duration = Duration::from_millis(250);
/// An idle turn with no open tools ends after this long without updates.
const QUIET: Duration = Duration::from_secs(4);
/// An idle turn must return control even if its tools never finish.
const TOOLS: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy)]
pub enum Phase {
    Running,
    /// Input is waiting: end the turn once no tools are open.
    Steering,
    Cancelling {
        deadline: Instant,
        retry: Instant,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum Signal {
    Update,
    BatchReady,
    Steer,
    Cancel,
    /// Re-deliver the cancellation; the harness has not ended yet.
    CancelRetry,
    CancelExpired,
    /// The idle turn's deadline passed.
    IdleExpired,
    /// The harness's transport closed during an idle turn.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Wait,
    Publish,
    /// Send `session/cancel` to the harness.
    Cancel,
    Timeout,
    /// End an idle turn.
    End(IdleEnd),
}

/// How an idle turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEnd {
    /// The harness went quiet, or input is waiting and no tools are open.
    Quiet,
    Cancelled,
    /// Tools stayed open past [`TOOLS`].
    ToolDeadline,
    TransportLost,
}

#[derive(Debug, Clone, Copy)]
struct Idle {
    tools_open: bool,
    deadline: Instant,
}

#[derive(Debug)]
pub struct Turn {
    phase: Phase,
    batch: Option<Instant>,
    /// Present for an idle turn.
    idle: Option<Idle>,
}

impl Turn {
    /// A prompt turn, which ends when the harness answers.
    pub fn prompt(now: Instant, has_updates: bool) -> Self {
        Self {
            phase: Phase::Running,
            batch: has_updates.then(|| now + BATCH),
            idle: None,
        }
    }

    /// An idle turn over output the harness sent on its own.
    pub fn idle(now: Instant, has_updates: bool) -> Self {
        Self {
            idle: Some(Idle {
                tools_open: false,
                deadline: now + QUIET,
            }),
            ..Self::prompt(now, has_updates)
        }
    }

    pub const fn batch_deadline(&self) -> Option<Instant> {
        self.batch
    }

    pub const fn cancel_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { deadline, .. } => Some(deadline),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub const fn cancel_retry_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { retry, .. } => Some(retry),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub fn idle_deadline(&self) -> Option<Instant> {
        self.idle.map(|idle| idle.deadline)
    }

    pub const fn accepts_steer(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }

    pub const fn cancelling(&self) -> bool {
        matches!(self.phase, Phase::Cancelling { .. })
    }

    pub fn advance(&mut self, signal: Signal, now: Instant) -> Action {
        match signal {
            Signal::Update if !matches!(self.phase, Phase::Steering) => {
                self.batch.get_or_insert(now + BATCH);
                Action::Wait
            }
            Signal::Update | Signal::BatchReady => {
                self.batch = None;
                Action::Publish
            }
            Signal::Steer => {
                self.phase = Phase::Steering;
                self.batch = None;
                Action::Publish
            }
            // No prompt is running for the harness to cancel.
            Signal::Cancel if self.idle.is_some() => Action::End(IdleEnd::Cancelled),
            Signal::Cancel => {
                self.cancel(now);
                Action::Cancel
            }
            Signal::CancelRetry if self.cancelling() => {
                self.retry(now);
                Action::Cancel
            }
            Signal::CancelRetry => Action::Wait,
            Signal::CancelExpired => Action::Timeout,
            Signal::IdleExpired => match self.idle {
                Some(Idle {
                    tools_open: true, ..
                }) => Action::End(IdleEnd::ToolDeadline),
                Some(_) => Action::End(IdleEnd::Quiet),
                None => Action::Wait,
            },
            Signal::Closed => Action::End(IdleEnd::TransportLost),
        }
    }

    /// Called after every publish with whether any tool call is still open,
    /// including ones from earlier turns that this turn reported on.
    pub fn after_publish(&mut self, has_open_tools: bool, now: Instant) -> Action {
        if let Some(idle) = &mut self.idle {
            idle.deadline = match (has_open_tools, idle.tools_open) {
                (true, true) => idle.deadline,
                (true, false) => now + TOOLS,
                (false, _) => now + QUIET,
            };
            idle.tools_open = has_open_tools;
        }
        match self.phase {
            Phase::Steering if !has_open_tools && self.idle.is_some() => {
                Action::End(IdleEnd::Quiet)
            }
            Phase::Steering if !has_open_tools => {
                self.cancel(now);
                Action::Cancel
            }
            _ => Action::Wait,
        }
    }

    fn cancel(&mut self, now: Instant) {
        self.phase = Phase::Cancelling {
            deadline: now + CANCEL_GRACE,
            retry: now + CANCEL_RETRY,
        };
    }

    fn retry(&mut self, now: Instant) {
        if let Phase::Cancelling { retry, .. } = &mut self.phase {
            *retry = now + CANCEL_RETRY;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An idle turn waits out its tools, longer than its quiet period, and
    /// times out only if they stay open.
    #[test]
    fn an_idle_turn_waits_for_open_tools_then_gives_up() {
        let start = Instant::now();
        let mut turn = Turn::idle(start, true);
        assert_eq!(turn.idle_deadline(), Some(start + QUIET));

        let later = start + Duration::from_secs(1);
        turn.after_publish(true, later);
        assert_eq!(turn.idle_deadline(), Some(later + TOOLS));
        // Reports from tools still open do not push the deadline back.
        turn.after_publish(true, later + Duration::from_secs(60));
        assert_eq!(turn.idle_deadline(), Some(later + TOOLS));
        assert_eq!(
            turn.advance(Signal::IdleExpired, later + TOOLS),
            Action::End(IdleEnd::ToolDeadline)
        );

        let done = later + Duration::from_secs(90);
        turn.after_publish(false, done);
        assert_eq!(turn.idle_deadline(), Some(done + QUIET));
        assert_eq!(
            turn.advance(Signal::IdleExpired, done + QUIET),
            Action::End(IdleEnd::Quiet)
        );
    }

    /// Queued input ends an idle turn only once its tools close, where a
    /// prompt turn would cancel the harness instead.
    #[test]
    fn queued_input_yields_after_tools_close() {
        let now = Instant::now();
        let mut idle = Turn::idle(now, false);
        assert_eq!(idle.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(idle.after_publish(true, now), Action::Wait);
        assert_eq!(idle.after_publish(false, now), Action::End(IdleEnd::Quiet));

        let mut prompt = Turn::prompt(now, false);
        assert_eq!(prompt.advance(Signal::Steer, now), Action::Publish);
        assert_eq!(prompt.after_publish(false, now), Action::Cancel);
        assert_eq!(
            Turn::idle(now, false).advance(Signal::Cancel, now),
            Action::End(IdleEnd::Cancelled)
        );
    }

    /// A cancellation is re-delivered until the grace expires, because ACP's
    /// cancel is a notification with no acknowledgement.
    #[test]
    fn cancellation_is_redelivered_before_the_grace_expires() {
        let now = Instant::now();
        let mut turn = Turn::prompt(now, false);
        assert_eq!(turn.advance(Signal::Cancel, now), Action::Cancel);
        assert_eq!(turn.cancel_retry_deadline(), Some(now + CANCEL_RETRY));

        let retry = now + CANCEL_RETRY;
        assert_eq!(turn.advance(Signal::CancelRetry, retry), Action::Cancel);
        assert_eq!(turn.cancel_retry_deadline(), Some(retry + CANCEL_RETRY));
        assert_eq!(
            turn.advance(Signal::CancelExpired, now + CANCEL_GRACE),
            Action::Timeout
        );
    }
}
