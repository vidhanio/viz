//! Composer submissions survive the connection that transports them.

pub use viz_client::core::{
    Submission, SubmissionKey, SubmissionOutcome, fingerprint, submission_id,
};
use viz_client::protocol::ThreadId;

use super::{AttachmentTarget, DraftData, NewThread};

#[derive(Debug, Clone)]
pub enum SubmissionTarget {
    Launch(Box<NewThread>),
    Thread(ThreadId),
}

impl SubmissionTarget {
    #[must_use]
    pub fn destination(&self) -> AttachmentTarget {
        match self {
            Self::Launch(thread) => AttachmentTarget::Draft(thread.id),
            Self::Thread(thread) => AttachmentTarget::Thread(*thread),
        }
    }
}

#[derive(Debug)]
pub struct PendingSubmission {
    pub target: SubmissionTarget,
    pub draft: DraftData,
}
