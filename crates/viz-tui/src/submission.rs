//! The composer's one prompt submission and its idempotency key.
//!
//! A submission's turn id is allocated when the prompt is first sent and
//! reused when the same un-edited draft is retried on the same thread, so a
//! retry after a lost acknowledgement returns the turn the daemon already
//! created instead of running the prompt twice. Editing the draft or
//! switching threads starts a new submission with a fresh id.

use viz_client::{PromptSubmission, protocol::ThreadId};

/// Result of one `thread.send` attempt reported back to the runtime.
#[derive(Debug)]
pub enum SendOutcome {
    Accepted { clear_error: Option<String> },
    Failed(String),
}

/// Lifecycle of the composer's prompt submission.
#[derive(Debug, Default)]
pub enum Submission {
    /// Nothing in flight and nothing to retry.
    #[default]
    Idle,
    /// A send is awaiting its acknowledgement.
    InFlight(PromptSubmission),
    /// The last send failed; retrying the same draft reuses its turn id.
    Failed(PromptSubmission),
}

impl Submission {
    pub const fn is_in_flight(&self) -> bool {
        matches!(self, Self::InFlight(_))
    }

    /// Starts sending `text` to `thread_id`: the failed submission itself
    /// when this retries it unchanged, otherwise a fresh one.
    pub fn begin(&mut self, thread_id: ThreadId, text: String) -> PromptSubmission {
        let submission = match std::mem::take(self) {
            Self::Failed(failed) if failed.thread_id == thread_id && failed.text == text => failed,
            Self::Idle | Self::InFlight(_) | Self::Failed(_) => {
                PromptSubmission::new(thread_id, text)
            }
        };
        *self = Self::InFlight(submission.clone());
        submission
    }

    /// Records the in-flight send's outcome: accepted submissions are done,
    /// failed ones stay retryable under the same turn id.
    pub fn finish(&mut self, outcome: &SendOutcome) {
        *self = match (std::mem::take(self), outcome) {
            (Self::InFlight(pending), SendOutcome::Failed(_)) => Self::Failed(pending),
            (Self::InFlight(_), SendOutcome::Accepted { .. })
            | (Self::Idle | Self::Failed(_), _) => Self::Idle,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> SendOutcome {
        SendOutcome::Failed("connection closed".into())
    }

    #[test]
    fn retrying_an_unedited_draft_reuses_its_turn_id() {
        let thread = ThreadId::new();
        let mut submission = Submission::default();
        let first = submission.begin(thread.clone(), "hello".into());
        assert!(submission.is_in_flight());
        submission.finish(&failed());
        assert_eq!(submission.begin(thread, "hello".into()), first);
    }

    #[test]
    fn edits_other_threads_and_acceptance_start_fresh_submissions() {
        let thread = ThreadId::new();
        let mut submission = Submission::default();
        let first = submission.begin(thread.clone(), "hello".into()).turn_id;
        submission.finish(&failed());
        let edited = submission.begin(thread.clone(), "hello!".into()).turn_id;
        assert_ne!(edited, first);
        submission.finish(&failed());
        let elsewhere = submission.begin(ThreadId::new(), "hello!".into()).turn_id;
        assert_ne!(elsewhere, edited);
        submission.finish(&SendOutcome::Accepted { clear_error: None });
        assert!(matches!(submission, Submission::Idle));
        assert_ne!(submission.begin(thread, "hello!".into()).turn_id, edited);
    }
}
