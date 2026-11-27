//! Composer submissions survive the connection that transports them.

use std::io;

use sha2::{Digest, Sha256};
use viz_client::protocol::{IdempotencyKey, LaunchThread, SendInput, ThreadId};

use super::{AttachmentTarget, DraftData, NewThread};

#[derive(Debug, Clone)]
pub enum SubmissionTarget {
    Launch(Box<NewThread>),
    Thread(ThreadId),
}

impl SubmissionTarget {
    pub fn destination(&self) -> AttachmentTarget {
        match self {
            Self::Launch(thread) => AttachmentTarget::Draft(thread.id),
            Self::Thread(thread) => AttachmentTarget::Thread(*thread),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubmissionKey {
    pub environment: String,
    pub target: AttachmentTarget,
    pub id: IdempotencyKey,
}

#[derive(Debug)]
pub struct PendingSubmission {
    pub target: SubmissionTarget,
    pub draft: DraftData,
}

#[derive(Debug)]
pub enum Submission {
    Launch(Box<LaunchThread>),
    Send(SendInput),
}

#[derive(Debug)]
pub enum SubmissionOutcome {
    Created(ThreadId),
    Sent,
    Rejected(String),
    Unknown,
}

/// Hash the local wire parameters before staging attachments, while their
/// reference IDs are still those of the editor snapshot.
pub fn identify(
    environment: &str,
    params: &impl serde::Serialize,
    draft: &DraftData,
) -> (IdempotencyKey, [u8; 32]) {
    let mut hash = SubmissionHash(Sha256::new());
    serde_json::to_writer(&mut hash, &(environment, params))
        .expect("submission parameters serialize to JSON");
    let fingerprint = hash.0.finalize().into();
    let id = draft
        .retry_submission
        .as_ref()
        .filter(|(_, previous)| *previous == fingerprint)
        .map_or_else(|| uuid::Uuid::new_v4().into(), |(id, _)| id.clone());
    (id, fingerprint)
}

struct SubmissionHash(Sha256);

impl io::Write for SubmissionHash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
