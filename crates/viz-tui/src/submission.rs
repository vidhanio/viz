//! The composer's prompt submission and its per-thread idempotency keys.
//!
//! A submission's turn id is allocated when the prompt is first sent and
//! reused when the same un-edited draft is retried on the same thread, so a
//! retry after a lost acknowledgement returns the turn the daemon already
//! created instead of running the prompt twice. Failed retry identities are
//! kept per thread in memory so submitting on another thread never clobbers
//! them. Editing or clearing a thread's draft, submitting different text, or
//! a successful send drops that thread's failed identity.

use std::collections::HashMap;

use viz_client::{
    PromptSubmission,
    protocol::{SendOutcome as WireSendOutcome, ThreadId},
};

use crate::drafts::DraftsError;

/// Result of one `thread.send` attempt reported back to the runtime.
#[derive(Debug)]
pub enum SendOutcome {
    Accepted {
        clear_error: Option<String>,
        outcome: Box<WireSendOutcome>,
    },
    Failed(String),
}

impl SendOutcome {
    /// Converts an accepted wire send outcome into the runtime's outcome.
    #[must_use]
    pub fn accepted(clear_error: Option<DraftsError>, outcome: WireSendOutcome) -> Self {
        Self::Accepted {
            clear_error: clear_error.map(|error| format!("draft clear: {error}")),
            outcome: Box::new(outcome),
        }
    }
}

/// In-flight prompt submission and per-thread failed retry identities.
#[derive(Debug, Default)]
pub struct Submission {
    in_flight: Option<PromptSubmission>,
    failed: HashMap<ThreadId, PromptSubmission>,
}

impl Submission {
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Starts sending `text` to `thread_id`: the failed submission itself
    /// when this retries it unchanged, otherwise a fresh one.
    pub fn begin(&mut self, thread_id: ThreadId, text: String) -> PromptSubmission {
        let submission = match self.failed.remove(&thread_id) {
            Some(failed) if failed.text == text => failed,
            Some(_) | None => PromptSubmission::new(thread_id, text),
        };
        self.in_flight = Some(submission.clone());
        submission
    }

    /// Records the in-flight send's outcome: accepted submissions clear the
    /// thread's retry identity, failed ones stay retryable under the same id.
    pub fn finish(&mut self, outcome: &SendOutcome) {
        let Some(pending) = self.in_flight.take() else {
            return;
        };
        let thread_id = pending.thread_id.clone();
        match outcome {
            SendOutcome::Accepted { .. } => {
                self.failed.remove(&thread_id);
            }
            SendOutcome::Failed(_) => {
                self.failed.insert(thread_id, pending);
            }
        }
    }

    /// Drops a thread's failed retry identity when its draft no longer
    /// matches, so the next submission gets a fresh turn id.
    pub fn retain_draft(&mut self, thread_id: Option<&ThreadId>, text: &str) {
        if let Some(thread_id) = thread_id
            && self
                .failed
                .get(thread_id)
                .is_some_and(|failed| failed.text != text)
        {
            self.failed.remove(thread_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::TurnId;

    use super::*;

    fn failed() -> SendOutcome {
        SendOutcome::Failed("connection closed".into())
    }

    fn accepted() -> SendOutcome {
        SendOutcome::Accepted {
            clear_error: None,
            outcome: Box::new(WireSendOutcome::Steering {
                turn_id: TurnId::new(),
            }),
        }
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
    fn thread_retry_identity_survives_other_thread_submission() {
        let alpha = ThreadId::new();
        let beta = ThreadId::new();
        let mut submission = Submission::default();
        let alpha_first = submission.begin(alpha.clone(), "alpha".into());
        submission.finish(&failed());
        let beta_first = submission.begin(beta.clone(), "beta".into());
        submission.finish(&accepted());
        let alpha_retry = submission.begin(alpha, "alpha".into());
        assert_eq!(alpha_retry.turn_id, alpha_first.turn_id);
        assert_eq!(alpha_retry, alpha_first);
        submission.finish(&accepted());
        assert_ne!(
            submission.begin(beta, "beta".into()).turn_id,
            beta_first.turn_id,
            "the accepted thread starts a fresh turn"
        );
    }

    #[test]
    fn edits_acceptance_and_clearing_replace_failed_identities() {
        let thread = ThreadId::new();
        let mut submission = Submission::default();
        let first = submission.begin(thread.clone(), "hello".into()).turn_id;
        submission.finish(&failed());
        let edited = submission.begin(thread.clone(), "hello!".into()).turn_id;
        assert_ne!(edited, first);
        submission.finish(&accepted());
        assert!(!submission.is_in_flight());
        let after_accept = submission.begin(thread.clone(), "hello!".into()).turn_id;
        assert_ne!(after_accept, edited);
        submission.finish(&failed());
        submission.retain_draft(Some(&thread), "edited");
        assert_ne!(
            submission.begin(thread, "hello!".into()).turn_id,
            after_accept
        );
    }
}
