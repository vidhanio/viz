//! Dirty draft versions and their acknowledged workspace sequence.

use std::collections::BTreeMap;

use viz_protocol::{DeleteDraft, Draft, DraftId, Prompt, PromptRef, SaveDraft, ThreadId};

use super::Ticket;

/// Latest local intent for a draft.
#[derive(Debug, Clone)]
pub struct DraftWrite {
    pub ticket: Ticket,
    pub draft: Option<Draft>,
    state: WriteState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteState {
    Pending,
    Failed,
    Acknowledged(u64),
}

/// Reconciles draft write acknowledgments with workspace revisions.
///
/// Pending and failed writes protect local intent from snapshots. Reconnect
/// replays pending writes and leaves explicit rejections for the editor to
/// retry.
#[derive(Debug, Clone, Default)]
pub struct DraftWrites(BTreeMap<DraftId, DraftWrite>);

impl DraftWrites {
    pub fn record(&mut self, id: DraftId, ticket: Ticket, draft: Option<Draft>) -> &DraftWrite {
        self.0.insert(
            id,
            DraftWrite {
                ticket,
                draft,
                state: WriteState::Pending,
            },
        );
        &self.0[&id]
    }

    pub fn acknowledge(&mut self, id: DraftId, ticket: Ticket, rev: u64) -> bool {
        let Some(write) = self.pending_write(id, ticket) else {
            return false;
        };
        write.state = WriteState::Acknowledged(rev);
        write.draft = None;
        true
    }

    pub fn fail(&mut self, id: DraftId, ticket: Ticket) -> bool {
        let Some(write) = self.pending_write(id, ticket) else {
            return false;
        };
        write.state = WriteState::Failed;
        true
    }

    fn pending_write(&mut self, id: DraftId, ticket: Ticket) -> Option<&mut DraftWrite> {
        self.0
            .get_mut(&id)
            .filter(|write| write.ticket == ticket && write.state == WriteState::Pending)
    }

    #[must_use]
    pub fn failed(&self, id: DraftId) -> bool {
        self.0
            .get(&id)
            .is_some_and(|write| write.state == WriteState::Failed)
    }

    #[must_use]
    pub fn protects(&self, id: DraftId, rev: u64) -> bool {
        self.0.get(&id).is_some_and(|write| match write.state {
            WriteState::Acknowledged(ack) => rev <= ack,
            WriteState::Pending | WriteState::Failed => true,
        })
    }

    /// Some(None) is a local deletion that still supersedes the replica.
    #[must_use]
    pub fn intent(&self, id: DraftId) -> Option<Option<&Draft>> {
        self.0
            .get(&id)
            .filter(|write| !matches!(write.state, WriteState::Acknowledged(_)))
            .map(|write| write.draft.as_ref())
    }

    pub fn local_drafts(&self) -> impl Iterator<Item = &Draft> {
        self.0.values().filter_map(|write| write.draft.as_ref())
    }

    pub fn advance(&mut self, rev: u64) {
        self.0
            .retain(|_, write| !matches!(write.state, WriteState::Acknowledged(ack) if rev > ack));
    }

    /// A fresh baseline supersedes the last connection's revision fences.
    pub fn reconnect(&mut self) {
        self.0
            .retain(|_, write| !matches!(write.state, WriteState::Acknowledged(_)));
    }

    pub fn pending(&self) -> impl Iterator<Item = (DraftId, &DraftWrite)> {
        self.0
            .iter()
            .filter(|(_, write)| write.state == WriteState::Pending)
            .map(|(&id, write)| (id, write))
    }
}

/// The id of `thread`'s composer draft.
#[must_use]
pub const fn thread_draft(thread: ThreadId) -> DraftId {
    DraftId::from_uuid(thread.as_uuid())
}

/// Writes the latest local draft intent and returns its server revision.
///
/// # Errors
///
/// Returns transport errors or a server rejection.
pub async fn write_draft(
    client: &crate::Client,
    id: DraftId,
    draft: Option<Draft>,
) -> crate::Result<u64> {
    let reply = if let Some(draft) = draft {
        client.request_revisioned(&SaveDraft { draft }).await?
    } else {
        client
            .request_revisioned(&DeleteDraft { draft: id })
            .await?
    };
    Ok(reply.rev)
}

/// Stages the attachments `prompt` references and replaces their local ids
/// with the staged blobs' digests.
///
/// # Errors
///
/// Returns a transport error or the server's rejection of a stage.
pub async fn stage_prompt_attachments(
    client: &crate::Client,
    attachments: &[super::DraftAttachment],
    prompt: &mut Prompt,
) -> crate::Result<()> {
    for file in attachments {
        let local_id = file.id.to_string();
        let mut matching = prompt.refs.iter_mut().filter_map(|target| match target {
            PromptRef::Attachment { id, .. } if *id == local_id => Some(id),
            _ => None,
        });
        if let Some(first) = matching.next() {
            let info = client
                .stage_blob(&file.name, &file.mime, &file.bytes)
                .await?;
            let blob = info.reference.blob.to_string();
            first.clone_from(&blob);
            for id in matching {
                id.clone_from(&blob);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_replays_only_pending_writes_and_keeps_failed_intent() {
        let failed = DraftId::new();
        let pending = DraftId::new();
        let settled = DraftId::new();
        let mut tickets = Ticket::default();
        let aborted_write = tickets.next();
        let rejected_write = tickets.next();

        let mut writes = DraftWrites::default();
        writes.record(failed, aborted_write, None);
        writes.record(failed, rejected_write, None);
        assert!(!writes.acknowledge(failed, aborted_write, 30));
        assert!(writes.fail(failed, rejected_write));
        writes.record(pending, tickets.next(), None);
        let acknowledged = tickets.next();
        writes.record(settled, acknowledged, None);
        assert!(writes.acknowledge(settled, acknowledged, 30));
        assert!(writes.protects(settled, 30));
        writes.advance(31);
        assert!(!writes.protects(settled, 31));

        writes.reconnect();
        assert_eq!(
            writes.pending().map(|(id, _)| id).collect::<Vec<_>>(),
            [pending]
        );
        assert!(writes.failed(failed) && writes.protects(failed, 100));
        assert_eq!(writes.intent(failed), Some(None));

        let retried = tickets.next();
        writes.record(failed, retried, None);
        assert!(writes.acknowledge(failed, retried, 101));
        assert!(!writes.protects(failed, 102));
        assert_eq!(writes.intent(failed), None);
    }
}
