//! Harness question requests: which answers are valid, and how a request stops
//! waiting.

use thiserror::Error;
use viz_protocol::{
    AnsweredBy, RequestAnswer, RequestBody, RequestState, RunStatus, ThreadId, Withdrawal,
    question_fields,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum Rejection {
    #[error("the request was already answered or withdrawn")]
    Settled,
    #[error("the answer does not fit the request: {0}")]
    InvalidAnswer(&'static str),
    #[error("only the user or the delegating thread's agent may answer")]
    NotAllowed,
}

/// How a pending request stops waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Answer {
        by: AnsweredBy,
        answer: RequestAnswer,
    },
    Withdraw(Withdrawal),
}

/// Who asked: the request's thread and the thread that delegated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asker {
    pub(crate) parent: Option<ThreadId>,
}

/// The request's next state.
///
/// # Errors
/// When the request no longer waits, the answerer may not answer it, or the
/// answer does not fit the request.
pub(crate) fn decide(
    state: &RequestState,
    body: &RequestBody,
    asker: Asker,
    command: Command,
    now: i64,
) -> Result<RequestState, Rejection> {
    if *state != RequestState::Pending {
        return Err(Rejection::Settled);
    }
    let (by, answer) = match command {
        Command::Withdraw(reason) => return Ok(RequestState::Withdrawn { at: now, reason }),
        Command::Answer { by, answer } => (by, answer),
    };
    if let AnsweredBy::Agent(thread) = by
        && asker.parent != Some(thread)
    {
        return Err(Rejection::NotAllowed);
    }
    match (body, &answer) {
        (RequestBody::Question { .. }, RequestAnswer::Decline) => {}
        (RequestBody::Question { schema, .. }, RequestAnswer::Accept { fields }) => {
            let form = question_fields(schema);
            for (name, value) in fields {
                let field = form
                    .iter()
                    .find(|field| field.name == name)
                    .ok_or(Rejection::InvalidAnswer("a field is not in the form"))?;
                if !field.accepts(value) {
                    return Err(Rejection::InvalidAnswer(
                        "a field contains an invalid value",
                    ));
                }
            }
            if form
                .iter()
                .any(|field| field.required && !fields.contains_key(field.name))
            {
                return Err(Rejection::InvalidAnswer("a required field is missing"));
            }
        }
    }
    Ok(RequestState::Answered {
        at: now,
        by,
        answer,
    })
}

/// Why a run's remaining requests stop waiting when it settles. A run is
/// interrupted only when the server stops.
#[must_use]
pub(crate) const fn on_settle(status: RunStatus) -> Withdrawal {
    match status {
        RunStatus::Cancelled => Withdrawal::Cancelled,
        RunStatus::Interrupted => Withdrawal::Restarted,
        RunStatus::Queued | RunStatus::Running | RunStatus::Completed | RunStatus::Failed => {
            Withdrawal::TurnEnded
        }
    }
}
