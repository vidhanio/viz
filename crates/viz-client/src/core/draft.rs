//! Dirty draft versions and their acknowledged workspace sequence.

use viz_protocol::{DeleteDraft, Draft, DraftId, Prompt, PromptRef, SaveDraft, ThreadId};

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
