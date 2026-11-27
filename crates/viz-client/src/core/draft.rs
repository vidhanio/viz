//! Dirty draft versions and their acknowledged workspace sequence.

use viz_protocol::{Draft, DraftId, ThreadId};

/// Latest local intent and its server snapshot fence.
#[derive(Debug, Clone)]
pub struct DraftWrite {
    pub ticket: super::Ticket,
    pub draft: Option<Draft>,
    pub ack: Option<u64>,
}

impl DraftWrite {
    #[must_use]
    pub fn protects(&self, rev: u64) -> bool {
        self.ack.is_none_or(|ack| rev <= ack)
    }
}

/// The id of `thread`'s composer draft.
#[must_use]
pub const fn thread_draft(thread: ThreadId) -> DraftId {
    DraftId::from_uuid(thread.as_uuid())
}
