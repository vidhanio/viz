//! Submission identity independent of the composer and its transport
//! connection.

use std::io;

use sha2::{Digest, Sha256};
use viz_protocol::{IdempotencyKey, LaunchThread, RunId, SendInput, ThreadId};

/// Which composer target initiated an asynchronous attachment read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachmentTarget {
    /// Unsent local draft thread.
    Draft(viz_protocol::DraftId),
    /// Existing server thread.
    Thread(ThreadId),
    Queued {
        thread: ThreadId,
        run: RunId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubmissionKey {
    pub environment: String,
    pub target: AttachmentTarget,
    pub id: IdempotencyKey,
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
///
/// # Panics
///
/// Panics if the provided parameters cannot be serialized to JSON.
#[must_use]
pub fn fingerprint(environment: &str, params: &impl serde::Serialize) -> [u8; 32] {
    let mut hash = SubmissionHash(Sha256::new());
    serde_json::to_writer(&mut hash, &(environment, params))
        .expect("submission parameters serialize to JSON");
    hash.0.finalize().into()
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
