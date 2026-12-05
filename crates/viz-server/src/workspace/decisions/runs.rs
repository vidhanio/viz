//! A thread's runs: pending dispatch, the single running slot, and how runs
//! end.
//!
//! Decisions are applied while the shell holds the workspace's write lease. A
//! request ID replays the run it first created. An input sent while a run is
//! active steers it: the active run stops, and the input waits. User inputs
//! run in the order sent, ahead of the server's own runs (task results,
//! resumes), which wait in order behind them. Waiting user inputs are visible
//! and can be removed until they start. The worker claims the head and
//! persists its prompt in the same commit, before the harness sees it;
//! agent output outside a turn claims the same slot as a continuation instead.
//! Stopping pending runs cancels them without transcript entries, and stopping
//! the running one signals the worker after the commit. A run ends once, with
//! an end entry. A run found running at startup was interrupted, and is never
//! replayed.

use viz_protocol::{
    RunEnd, RunFailure, RunFailureCertainty, RunFailureReason, RunId, RunStatus, StopScope,
};

/// The dispatch information needed to accept a new input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubmissionState {
    pub(crate) previous: Option<RunId>,
    pub(crate) active: Option<RunId>,
}

/// A retry returns the recorded ID. A new input may steer the active run after
/// commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    Replay(RunId),
    Enqueue { steer: Option<RunId> },
}

/// Decide placement and the worker effect for a send: an active run is
/// always steered.
#[must_use]
pub(crate) const fn submit(state: SubmissionState) -> Submission {
    if let Some(run) = state.previous {
        return Submission::Replay(run);
    }
    Submission::Enqueue {
        steer: state.active,
    }
}

/// What an idle worker does with its thread's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    Nothing,
    /// Take the queue's head.
    Start(RunId),
    /// End a run no worker is on: settling it failed. It holds the slot until
    /// then.
    Orphan(RunId),
}

/// Decide for a worker that is on no run itself.
#[must_use]
pub(crate) const fn claim(active: Option<RunId>, next: Option<RunId>) -> Claim {
    match (active, next) {
        (Some(run), _) => Claim::Orphan(run),
        (None, Some(run)) => Claim::Start(run),
        (None, None) => Claim::Nothing,
    }
}

/// What stopping a thread, or one of its runs, does.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cancellation {
    /// Queued inputs to cancel where they are.
    pub(crate) queued: Vec<RunId>,
    /// The running run, for its worker to stop.
    pub(crate) active: Option<RunId>,
}

/// What a stop of `scope` cancels: the running run, and queued runs only
/// when named or when stopping everything.
#[must_use]
pub(crate) fn cancel(
    mut queued: Vec<RunId>,
    active: Option<RunId>,
    scope: StopScope,
) -> Cancellation {
    match scope {
        StopScope::Turn => queued.clear(),
        StopScope::Run { run } => queued.retain(|&queued| queued == run),
        StopScope::All => {}
    }
    Cancellation {
        queued,
        active: active.filter(|&active| match scope {
            StopScope::Run { run } => run == active,
            StopScope::Turn | StopScope::All => true,
        }),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the thread is working; stop it first")]
pub(crate) struct Busy;

/// The input already started, ended, or is not a user's queued input.
#[derive(Debug, thiserror::Error)]
#[error("input is no longer queued")]
pub(crate) struct NotQueued;

/// A terminal status is required wherever the shell persists a run end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl From<EndStatus> for RunStatus {
    fn from(status: EndStatus) -> Self {
        match status {
            EndStatus::Completed => Self::Completed,
            EndStatus::Failed => Self::Failed,
            EndStatus::Cancelled => Self::Cancelled,
            EndStatus::Interrupted => Self::Interrupted,
        }
    }
}

/// How the harness ended a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnEnd {
    pub(crate) answer: String,
    pub(crate) stop: Stop,
    /// The harness's name for the reason; a continuation has none.
    pub(crate) reason: Option<viz_protocol::StopReason>,
    pub(crate) usage: Option<viz_protocol::TurnUsage>,
}

/// What the harness's stop reason means for the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Finished,
    Cancelled,
    Refused,
}

/// Why the shell may have ended the turn itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Signals {
    /// The server is shutting down.
    pub(crate) closing: bool,
    /// A steering input was waiting.
    pub(crate) steered: bool,
}

/// A failed turn: the human-readable detail and the harness's structured
/// reason and certainty.
pub(crate) struct RunError {
    pub(crate) message: String,
    pub(crate) failure: RunFailure,
}

/// Settle a run at the end of its turn. The shell's own reasons win over
/// whatever the harness made of them, except that a turn which finished before
/// steering reached it counts as finished. A user stop is not a signal: it is
/// durable state read inside the settlement transaction, so a stop and a turn
/// end cannot both be missed.
#[must_use]
pub(crate) fn settle(signals: Signals, turn: Result<TurnEnd, RunError>) -> Settlement {
    if signals.closing {
        return Settlement::interrupted();
    }
    let TurnEnd {
        answer,
        stop,
        reason,
        usage,
    } = match turn {
        Ok(end) => end,
        Err(failure) => return Settlement::failed(failure.message, failure.failure),
    };
    let (status, error) = match stop {
        Stop::Cancelled if signals.steered => {
            let mut settlement = Settlement::stopped(
                EndStatus::Cancelled,
                viz_protocol::StopReason::Steered,
                None,
            );
            settlement.end.usage = usage;
            settlement.end.answer = Some(answer).filter(|answer| !answer.is_empty());
            return settlement;
        }
        Stop::Finished => (EndStatus::Completed, None),
        Stop::Cancelled => (EndStatus::Cancelled, None),
        Stop::Refused => {
            let mut settlement = Settlement::failed(
                "ACP runner refused the prompt".into(),
                RunFailure {
                    reason: RunFailureReason::Refused,
                    certainty: RunFailureCertainty::Completed,
                    retry_at: None,
                },
            );
            settlement.end.stop_reason = reason;
            settlement.end.answer = Some(answer);
            settlement.end.usage = usage;
            return settlement;
        }
    };
    Settlement {
        status,
        end: RunEnd {
            stop_reason: reason,
            answer: Some(answer),
            error,
            failure: None,
            usage,
        },
        late_outcome: None,
    }
}

/// A terminal state and the corresponding transcript entry.
#[derive(Debug, Clone)]
pub(crate) struct Settlement {
    pub(crate) status: EndStatus,
    pub(crate) end: RunEnd,
    /// The harness outcome that lost to a stop, kept as evidence. It is not
    /// the run's outcome: the run was stopped, not answered.
    pub(crate) late_outcome: Option<RunEnd>,
}

impl Settlement {
    /// Recover an in-flight run without resending the prompt.
    #[must_use]
    pub(crate) fn interrupted() -> Self {
        Self {
            status: EndStatus::Interrupted,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::Interrupted),
                error: Some(
                    "server was interrupted during the ACP turn; the prompt was not resent".into(),
                ),
                failure: Some(RunFailure {
                    reason: RunFailureReason::HarnessLost,
                    certainty: RunFailureCertainty::PossiblyExecuted,
                    retry_at: None,
                }),
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// A turn that completed outside viz, with its answer.
    #[must_use]
    pub(crate) const fn imported(answer: String) -> Self {
        Self {
            status: EndStatus::Completed,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::EndTurn),
                error: None,
                failure: None,
                answer: Some(answer),
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// End a run whose settlement could not be stored in time.
    #[must_use]
    pub(crate) fn orphaned() -> Self {
        Self::failed(
            "the run's outcome could not be stored".into(),
            RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            },
        )
    }

    const fn failed(error: String, failure: RunFailure) -> Self {
        Self {
            status: EndStatus::Failed,
            end: RunEnd {
                stop_reason: Some(viz_protocol::StopReason::Error),
                error: Some(error),
                failure: Some(failure),
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }

    /// End a running run whose settlement failed after its end entry could
    /// not be written.
    #[must_use]
    pub(crate) const fn unrecorded(error: String) -> Self {
        Self::failed(
            error,
            RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            },
        )
    }

    /// End a run because a stop committed before its settlement, retaining
    /// the harness outcome that arrived too late as evidence.
    #[must_use]
    pub(crate) fn stopped_by_user(late_outcome: Option<RunEnd>) -> Self {
        Self {
            late_outcome,
            ..Self::stopped(
                EndStatus::Cancelled,
                viz_protocol::StopReason::Cancelled,
                None,
            )
        }
    }

    fn stopped(status: EndStatus, reason: viz_protocol::StopReason, error: Option<&str>) -> Self {
        Self {
            status,
            end: RunEnd {
                stop_reason: Some(reason),
                error: error.map(str::to_owned),
                failure: None,
                answer: None,
                usage: None,
            },
            late_outcome: None,
        }
    }
}

/// Queued and running runs are the two unsettled states.
#[must_use]
pub(crate) const fn is_open(status: RunStatus) -> bool {
    match status {
        RunStatus::Queued | RunStatus::Running => true,
        RunStatus::Completed
        | RunStatus::Failed
        | RunStatus::Cancelled
        | RunStatus::Interrupted => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_preserves_the_harness_answer_usage_and_stop_reason() {
        let usage = viz_protocol::TurnUsage {
            context: None,
            cost: None,
            tokens: None,
        };
        let settlement = settle(
            Signals {
                closing: false,
                steered: false,
            },
            Ok(TurnEnd {
                answer: "I can't help with that.".into(),
                stop: Stop::Refused,
                reason: Some(viz_protocol::StopReason::Refusal),
                usage: Some(usage.clone()),
            }),
        );

        assert_eq!(settlement.status, EndStatus::Failed);
        assert_eq!(
            settlement.end.stop_reason,
            Some(viz_protocol::StopReason::Refusal)
        );
        assert_eq!(
            settlement.end.answer.as_deref(),
            Some("I can't help with that.")
        );
        assert_eq!(settlement.end.usage, Some(usage));
        let failure = settlement
            .end
            .failure
            .as_ref()
            .expect("a refusal has a structured failure");
        assert_eq!(failure.reason, RunFailureReason::Refused);
        assert_eq!(failure.certainty, RunFailureCertainty::Completed);
    }
}
