//! Keeping an editor in step with the server draft it shows.
//!
//! The workspace directory lists drafts without their prompts. An editor
//! that opens a draft loads its prompt, shows it, and saves its edits back.
//! [`DraftSync`] decides each of those steps for every client, so the rules
//! live once:
//!
//! - Local edits win. While the editor's prompt differs from the one it last
//!   loaded or wrote, or a write is unacknowledged, nothing from the server
//!   replaces it; the next save overwrites the server's copy.
//! - A prompt is applied only if it is newer than what the editor shows. Each
//!   save increments the draft's revision, and the editor remembers the
//!   revision its text came from, so a delayed read, a read for a draft that is
//!   no longer open, or the echo of the editor's own save cannot apply.
//! - Unacknowledged writes survive a reconnect and are sent again; a rejected
//!   write is retried by the next save.

use std::collections::BTreeMap;

use viz_protocol::{
    DeleteDraft, Draft, DraftBody, DraftId, DraftTarget, Prompt, PromptRef, SaveDraft, ThreadId,
};

use super::Ticket;
use crate::workspace::WorkspaceReplica;

/// A step the editor's client performs for [`DraftSync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftAction {
    /// Load the open draft's prompt and pass it to [`DraftSync::loaded`].
    Read(DraftId),
    /// Replace the editor's contents with this saved prompt.
    Show(Prompt),
    /// Send this write and report it to [`DraftSync::saved`] or
    /// [`DraftSync::failed`].
    Write(DraftWrite),
}

/// A save, or a deletion when `draft` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftWrite {
    pub id: DraftId,
    pub ticket: Ticket,
    pub draft: Option<Draft>,
}

#[derive(Debug, Clone)]
struct Pending {
    write: DraftWrite,
    failed: bool,
}

#[derive(Debug, Clone)]
struct Open {
    id: DraftId,
    /// The revision the editor's text was loaded from or saved as; 0 when
    /// the server has no copy the editor knows of.
    base: u64,
    /// The newest revision the directory has listed.
    latest: u64,
    /// The prompt and target at `base`, or as last written.
    prompt: Prompt,
    target: Option<DraftTarget>,
    reading: bool,
}

/// One editor's draft and every unacknowledged draft write.
#[derive(Debug, Clone, Default)]
pub struct DraftSync {
    open: Option<Open>,
    writes: BTreeMap<DraftId, Pending>,
    tickets: Ticket,
}

impl DraftSync {
    /// The draft the editor shows.
    #[must_use]
    pub fn open_id(&self) -> Option<DraftId> {
        self.open.as_ref().map(|open| open.id)
    }

    /// Opens `id` in an editor that holds `current`. An unacknowledged local
    /// write is shown at once; otherwise a saved draft is read.
    pub fn open(
        &mut self,
        id: DraftId,
        directory: &WorkspaceReplica,
        current: &Prompt,
    ) -> Option<DraftAction> {
        let summary = directory.draft_summary(id);
        let local = self
            .writes
            .get(&id)
            .map(|pending| pending.write.draft.clone());
        let mut open = Open {
            id,
            base: 0,
            latest: summary.map_or(0, |summary| summary.revision),
            prompt: Prompt::default(),
            target: summary.map(|summary| summary.target.clone()),
            reading: false,
        };
        if let Some(local) = local {
            if let Some(draft) = local {
                open.prompt = draft.prompt;
                open.target = Some(draft.target);
            }
            open.base = open.latest;
            let show = (*current != open.prompt).then(|| DraftAction::Show(open.prompt.clone()));
            self.open = Some(open);
            return show.filter(|_| current.is_blank());
        }
        self.open = Some(open);
        self.refresh(current)
    }

    /// Closes the editor's draft. Save it first.
    pub fn close(&mut self) {
        self.open = None;
    }

    /// Follows the directory after it changes: a newer revision of the open
    /// draft is read, and a draft removed elsewhere empties a clean editor.
    pub fn directory(
        &mut self,
        directory: &WorkspaceReplica,
        current: &Prompt,
    ) -> Option<DraftAction> {
        let id = self.open.as_ref()?.id;
        let dirty = self.dirty(current);
        let open = self.open.as_mut()?;
        match directory.draft_summary(id) {
            Some(summary) => open.latest = open.latest.max(summary.revision),
            None if open.latest > 0 && !dirty => {
                open.base = 0;
                open.latest = 0;
                open.prompt = Prompt::default();
                return (!current.is_blank()).then(|| DraftAction::Show(Prompt::default()));
            }
            None => {}
        }
        self.refresh(current)
    }

    /// Applies a prompt read for `id`, if it is newer than the editor's text
    /// and the editor is clean.
    pub fn loaded(
        &mut self,
        id: DraftId,
        body: Option<DraftBody>,
        current: &Prompt,
    ) -> Option<DraftAction> {
        let dirty = self.dirty(current);
        let open = self.open.as_mut().filter(|open| open.id == id)?;
        open.reading = false;
        let body = body.filter(|body| body.revision > open.base)?;
        open.latest = open.latest.max(body.revision);
        if dirty {
            return None;
        }
        open.base = body.revision;
        open.prompt = body.prompt;
        if *current != open.prompt {
            return Some(DraftAction::Show(open.prompt.clone()));
        }
        self.refresh(current)
    }

    /// Writes the editor's prompt and target when either changed since the
    /// server last had them, or retries a rejected write. A blank prompt
    /// deletes the draft.
    pub fn save(&mut self, current: &Prompt, target: DraftTarget, now: i64) -> Option<DraftAction> {
        let open = self.open.as_mut()?;
        let failed = self
            .writes
            .get(&open.id)
            .is_some_and(|pending| pending.failed);
        if !failed && open.prompt == *current && open.target.as_ref() == Some(&target) {
            return None;
        }
        let blank = current.is_blank();
        if blank && open.latest == 0 && !self.writes.contains_key(&open.id) {
            open.prompt = Prompt::default();
            return None;
        }
        open.prompt = current.clone();
        open.target = Some(target.clone());
        let id = open.id;
        let draft = (!blank).then(|| Draft {
            id,
            target,
            prompt: current.clone(),
            updated_at: now,
        });
        Some(DraftAction::Write(self.record(id, draft)))
    }

    /// Writes `id` whether or not it is open: a recovered prompt, or a
    /// deletion once the draft is sent or discarded.
    pub fn write(&mut self, id: DraftId, draft: Option<Draft>) -> DraftWrite {
        if let Some(open) = self.open.as_mut().filter(|open| open.id == id) {
            open.prompt = draft
                .as_ref()
                .map(|draft| draft.prompt.clone())
                .unwrap_or_default();
            open.target = draft.as_ref().map(|draft| draft.target.clone());
        }
        self.record(id, draft)
    }

    /// Settles the write `ticket` at `revision` (0 for a deletion).
    pub fn saved(
        &mut self,
        id: DraftId,
        ticket: Ticket,
        revision: u64,
        current: &Prompt,
    ) -> Option<DraftAction> {
        if self.writes.get(&id)?.write.ticket != ticket {
            return None;
        }
        self.writes.remove(&id);
        let open = self.open.as_mut().filter(|open| open.id == id)?;
        if revision == 0 {
            open.base = 0;
            open.latest = 0;
        } else {
            open.base = open.base.max(revision);
            open.latest = open.latest.max(revision);
        }
        self.refresh(current)
    }

    /// Records that the server rejected the write `ticket`. Returns whether
    /// it was the latest write, the one worth reporting.
    pub fn failed(&mut self, id: DraftId, ticket: Ticket) -> bool {
        self.writes
            .get_mut(&id)
            .filter(|pending| pending.write.ticket == ticket)
            .is_some_and(|pending| {
                pending.failed = true;
                true
            })
    }

    /// Whether the last write of `id` was rejected.
    #[must_use]
    pub fn rejected(&self, id: DraftId) -> bool {
        self.writes.get(&id).is_some_and(|pending| pending.failed)
    }

    /// The unacknowledged local version of `id`: `Some(None)` while its
    /// deletion is unacknowledged. Lists show it over the directory's entry.
    #[must_use]
    pub fn local_draft(&self, id: DraftId) -> Option<Option<&Draft>> {
        self.writes
            .get(&id)
            .map(|pending| pending.write.draft.as_ref())
    }

    /// Unacknowledged saves, for lists to show over the directory.
    pub fn local_drafts(&self) -> impl Iterator<Item = &Draft> {
        self.writes
            .values()
            .filter_map(|pending| pending.write.draft.as_ref())
    }

    /// The writes to send again on a new connection. A read in flight was
    /// lost with the old one; the new directory starts it again.
    pub fn reconnect(&mut self) -> impl Iterator<Item = DraftAction> + '_ {
        if let Some(open) = &mut self.open {
            open.reading = false;
        }
        self.writes
            .values()
            .filter(|pending| !pending.failed)
            .map(|pending| DraftAction::Write(pending.write.clone()))
    }

    fn record(&mut self, id: DraftId, draft: Option<Draft>) -> DraftWrite {
        let write = DraftWrite {
            id,
            ticket: self.tickets.next(),
            draft,
        };
        self.writes.insert(
            id,
            Pending {
                write: write.clone(),
                failed: false,
            },
        );
        write
    }

    fn dirty(&self, current: &Prompt) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.prompt != *current || self.writes.contains_key(&open.id))
    }

    fn refresh(&mut self, current: &Prompt) -> Option<DraftAction> {
        let dirty = self.dirty(current);
        let open = self.open.as_mut()?;
        if open.reading || dirty || open.latest <= open.base {
            return None;
        }
        open.reading = true;
        Some(DraftAction::Read(open.id))
    }
}

/// The id of `thread`'s composer draft.
#[must_use]
pub const fn thread_draft(thread: ThreadId) -> DraftId {
    DraftId::from_uuid(thread.as_uuid())
}

/// Sends `write` and returns the revision it committed (0 for a deletion).
///
/// # Errors
///
/// Returns transport errors or a server rejection.
pub async fn write_draft(client: &crate::Client, write: DraftWrite) -> crate::Result<u64> {
    let Some(draft) = write.draft else {
        client
            .request_revisioned(&DeleteDraft { draft: write.id })
            .await?;
        return Ok(0);
    };
    Ok(client
        .request_revisioned(&SaveDraft { draft })
        .await?
        .value
        .revision)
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
        let mut matching = prompt.refs.iter_mut().filter_map(|target| {
            let PromptRef::Attachment { id, .. } = target else {
                return None;
            };
            (*id == local_id).then_some(id)
        });
        if let Some(first) = matching.next() {
            let info =
                crate::content::stage_blob(client, &file.name, &file.mime, &file.bytes).await?;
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
    use viz_protocol::{DraftSummary, WorkspaceChange};

    use super::*;

    fn listed(directory: &mut WorkspaceReplica, id: DraftId, revision: u64) {
        let thread = ThreadId::from_uuid(id.as_uuid());
        directory.apply_change(WorkspaceChange::DraftSummaryUpsert {
            draft: Box::new(DraftSummary {
                id,
                target: DraftTarget::Thread { thread },
                preview: String::new(),
                updated_at: 0,
                revision,
            }),
        });
    }

    fn body(revision: u64, text: &str) -> DraftBody {
        DraftBody {
            revision,
            prompt: Prompt::new(text),
        }
    }

    /// Only a prompt newer than the editor's text, for the draft it shows,
    /// reaches a clean editor; local edits outlive every read.
    #[test]
    fn only_newer_prompts_reach_a_clean_editor() {
        let thread = ThreadId::from_u128(1);
        let id = thread_draft(thread);
        let other = thread_draft(ThreadId::from_u128(2));
        let mut directory = WorkspaceReplica::default();
        listed(&mut directory, id, 1);
        let mut sync = DraftSync::default();
        let empty = Prompt::default();

        assert_eq!(
            sync.open(id, &directory, &empty),
            Some(DraftAction::Read(id))
        );
        assert_eq!(sync.loaded(other, Some(body(9, "other")), &empty), None);
        assert_eq!(
            sync.loaded(id, Some(body(1, "one")), &empty),
            Some(DraftAction::Show(Prompt::new("one")))
        );

        let typed = Prompt::new("one, edited");
        let Some(DraftAction::Write(write)) = sync.save(&typed, DraftTarget::Thread { thread }, 0)
        else {
            panic!("an edit is saved");
        };
        listed(&mut directory, id, 2);
        assert_eq!(
            sync.directory(&directory, &typed),
            None,
            "a write is in flight"
        );
        assert_eq!(
            sync.saved(id, write.ticket, 2, &typed),
            None,
            "its own echo"
        );
        assert_eq!(
            sync.loaded(id, Some(body(1, "one")), &typed),
            None,
            "a delayed read"
        );

        listed(&mut directory, id, 3);
        assert_eq!(
            sync.directory(&directory, &typed),
            Some(DraftAction::Read(id))
        );
        let retyped = Prompt::new("typed while reading");
        assert_eq!(sync.loaded(id, Some(body(3, "remote")), &retyped), None);
        assert!(matches!(
            sync.save(&retyped, DraftTarget::Thread { thread }, 0),
            Some(DraftAction::Write(_))
        ));
    }
}
