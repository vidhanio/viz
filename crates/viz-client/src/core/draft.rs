//! Dirty draft versions and their acknowledged workspace sequence.

use viz_protocol::{DeleteDraft, Draft, DraftId, SaveDraft, ThreadId};

/// Latest local intent and its server snapshot fence.
#[derive(Debug, Clone)]
pub struct DraftWrite {
    pub ticket: super::Ticket,
    pub draft: Option<Draft>,
    pub ack: Option<u64>,
}

impl DraftWrite {
    #[must_use]
    pub const fn pending(ticket: super::Ticket, draft: Option<Draft>) -> Self {
        Self {
            ticket,
            draft,
            ack: None,
        }
    }

    /// Ignores the acknowledgment of a write superseded while it was in flight.
    pub fn acknowledge(&mut self, ticket: super::Ticket, rev: u64) -> bool {
        if self.ticket != ticket {
            return false;
        }
        self.ack = Some(rev);
        self.draft = None;
        true
    }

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

impl crate::Client {
    /// Writes the latest local draft intent and returns its server revision.
    /// # Errors
    /// Returns transport errors or a server rejection.
    pub async fn write_draft(&self, id: DraftId, draft: Option<Draft>) -> crate::Result<u64> {
        let reply = if let Some(draft) = draft {
            self.request_revisioned(&SaveDraft { draft }).await?
        } else {
            self.request_revisioned(&DeleteDraft { draft: id }).await?
        };
        Ok(reply.rev)
    }
}
