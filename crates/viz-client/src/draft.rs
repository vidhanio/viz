//! Lossless editor draft codec and synchronization rules.
//!
//! The editor stores atomic pills as byte ranges over Markdown; the wire
//! stores canonical reference links. [`encode`] and [`decode`] translate
//! between them, while [`DraftSync`] decides when the server's saved prompt
//! may replace local text.
//!
//! The rules live here once for every client:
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

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use viz_protocol::{
    DeleteDraft, Draft, DraftBody, DraftId, DraftTarget, IdempotencyKey, Prompt, PromptRef,
    SaveDraft, ThreadId,
};

use crate::{Ticket, workspace::WorkspaceReplica};

/// Stable identity for a reference throughout editor changes and draft merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RefId(uuid::Uuid);

impl RefId {
    /// Generates a new random reference identity.
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl Default for RefId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for RefId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Typed pill metadata serialized into editor marks so undo preserves targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PillRef {
    /// Stable identity shared by every mark of the same reference.
    pub id: RefId,
    /// The referenced prompt target.
    pub target: PromptRef,
}

impl PillRef {
    /// Creates a reference with a fresh stable identity.
    #[must_use]
    pub fn new(target: PromptRef) -> Self {
        Self::with_id(RefId::new(), target)
    }

    /// Creates a reference with an existing identity.
    #[must_use]
    pub const fn with_id(id: RefId, target: PromptRef) -> Self {
        Self { id, target }
    }

    /// Encodes the reference into an opaque editor mark string.
    ///
    /// # Panics
    ///
    /// Panics if serialization fails, which cannot happen for [`PromptRef`].
    #[must_use]
    pub fn mark(&self) -> String {
        serde_json::to_string(self).expect("prompt references serialize to JSON")
    }

    /// Decodes a previously encoded editor mark string.
    #[must_use]
    pub fn from_mark(mark: &str) -> Option<Self> {
        serde_json::from_str(mark).ok()
    }
}

/// A typed mark and the byte range occupied by its visible label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftPill {
    pub range: Range<usize>,
    pub reference: PillRef,
}

/// Local unsent or fetched raw-byte attachment held in memory without base64
/// encoding.
#[derive(Clone, PartialEq, Eq)]
pub struct DraftAttachment {
    pub id: RefId,
    /// Display filename.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    /// Raw unencoded file bytes.
    pub bytes: Bytes,
}

impl DraftAttachment {
    /// References a local attachment until its bytes have been staged, with
    /// its label.
    #[must_use]
    pub fn pill(&self) -> (PillRef, String) {
        let target = PromptRef::Attachment {
            id: self.id.to_string(),
            name: self.name.clone(),
            mime: self.mime.clone(),
        };
        (PillRef::with_id(self.id, target), self.name.clone())
    }
}

impl std::fmt::Debug for DraftAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftAttachment")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("mime", &self.mime)
            .field("bytes_len", &self.bytes.len())
            .finish()
    }
}

/// Unsent composer text, atomic pills, and prepared attachments for one thread
/// or draft.
#[derive(Debug, Clone, Default)]
pub struct DraftData {
    /// Submission key and payload fingerprint retained after an uncertain
    /// reply.
    pub retry_submission: Option<(IdempotencyKey, [u8; 32])>,
    /// Markdown prompt text (including pill label spans).
    pub text: String,
    /// Atomic inline chips and their stable reference identities.
    pub pills: Vec<DraftPill>,
    /// Prepared attachments queued for the next send.
    pub attachments: Vec<DraftAttachment>,
}

impl DraftData {
    /// Whether neither text nor attachments are present.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty()
    }
}

/// Encodes the currently present marks in source order and assigns wire
/// indices independently of the editor's stable identities.
#[must_use]
pub fn encode(draft: &DraftData) -> Prompt {
    let mut prompt = Prompt::default();
    let mut indices = HashMap::new();
    let mut links = Vec::with_capacity(draft.pills.len());
    let mut end = 0;
    let mut pills: Vec<&DraftPill> = draft.pills.iter().collect();
    pills.sort_by_key(|pill| pill.range.start);
    for pill in pills {
        if pill.range.start < end
            || pill.range.start > pill.range.end
            || pill.range.end > draft.text.len()
        {
            continue;
        }
        let Some(before) = draft.text.get(end..pill.range.start) else {
            continue;
        };
        let Some(text) = draft.text.get(pill.range.clone()) else {
            continue;
        };
        let label = crate::pill::label(&pill.reference.target, text);
        prompt.text.push_str(before);
        let index = *indices.entry(pill.reference.id).or_insert_with(|| {
            let index = prompt.refs.len();
            prompt.refs.push(pill.reference.target.clone());
            index
        });
        let start = prompt.text.len();
        prompt.text.push_str(&Prompt::reference_link(label, index));
        links.push((start..prompt.text.len(), label));
        end = pill.range.end;
    }
    if let Some(tail) = draft.text.get(end..) {
        prompt.text.push_str(tail);
    }
    restore_literal_labels(&mut prompt, links);
    prompt
}

/// Markdown can suppress a link inside code or another link. Keep its label
/// in that context and move the typed link outside the surrounding Markdown.
fn restore_literal_labels(prompt: &mut Prompt, links: Vec<(Range<usize>, &str)>) {
    if links.is_empty() {
        return;
    }
    let active: HashSet<_> = prompt.anchors().map(|anchor| anchor.range.start).collect();
    let hidden = links
        .into_iter()
        .filter(|(range, _)| !active.contains(&range.start));
    let mut prefix = String::new();
    let mut body = String::new();
    let mut end = 0;
    for (range, label) in hidden {
        let Some(link_slice) = prompt.text.get(range.clone()) else {
            continue;
        };
        let Some(before) = prompt.text.get(end..range.start) else {
            continue;
        };
        prefix.push_str(link_slice);
        prefix.push_str("\n\n");
        body.push_str(before);
        body.push_str(label);
        end = range.end;
    }
    if !prefix.is_empty() {
        prefix.push_str(&body);
        if let Some(tail) = prompt.text.get(end..) {
            prefix.push_str(tail);
        }
        prompt.text = prefix;
    }
}

/// Reconstructs editor text and marks from any canonical prompt.
#[must_use]
pub fn decode(prompt: &Prompt) -> DraftData {
    let mut draft = DraftData::default();
    let mut references = HashMap::new();
    let mut end = 0;
    for anchor in prompt.anchors() {
        let Some(before) = prompt.text.get(end..anchor.range.start) else {
            continue;
        };
        draft.text.push_str(before);
        let start = draft.text.len();
        if !anchor.label.is_empty() {
            draft
                .text
                .push_str(&crate::pill::editor_text(anchor.target, &anchor.label));
            let reference = references
                .entry(anchor.index)
                .or_insert_with(|| PillRef::new(anchor.target.clone()));
            draft.pills.push(DraftPill {
                range: start..draft.text.len(),
                reference: reference.clone(),
            });
        }
        end = anchor.range.end;
    }
    if let Some(tail) = prompt.text.get(end..) {
        draft.text.push_str(tail);
    }
    draft
}

/// Removes matching marks and shifts the remaining byte ranges.
pub fn remove(draft: &mut DraftData, mut matches: impl FnMut(&PromptRef) -> bool) {
    draft.pills.sort_by_key(|pill| pill.range.start);
    let mut text = String::with_capacity(draft.text.len());
    let mut end = 0;
    draft.pills.retain_mut(|pill| {
        let range = pill.range.clone();
        if range.start < end || range.start > range.end || range.end > draft.text.len() {
            return false;
        }
        let (Some(before), Some(label)) = (
            draft.text.get(end..range.start),
            draft.text.get(range.clone()),
        ) else {
            return false;
        };
        text.push_str(before);
        end = range.end;
        if matches(&pill.reference.target) {
            false
        } else {
            let start = text.len();
            text.push_str(label);
            pill.range = start..text.len();
            true
        }
    });
    if let Some(tail) = draft.text.get(end..) {
        text.push_str(tail);
    }
    draft.text = text;
}

/// Appends pills, each a reference and its label, to a draft that is not
/// currently open in the editor.
pub fn append(draft: &mut DraftData, refs: impl IntoIterator<Item = (PillRef, String)>) {
    for (reference, label) in refs {
        if !draft.text.is_empty() && !draft.text.ends_with(char::is_whitespace) {
            draft.text.push(' ');
        }
        let start = draft.text.len();
        draft
            .text
            .push_str(&crate::pill::editor_text(&reference.target, &label));
        draft.pills.push(DraftPill {
            range: start..draft.text.len(),
            reference,
        });
    }
}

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
/// Uploads local attachments via `blob.put` and rewrites their prompt links to
/// the returned content digests.
///
/// # Errors
///
/// Returns a transport error or the server's rejection of a blob upload.
pub async fn upload_prompt_attachments(
    client: &crate::Client,
    attachments: &[DraftAttachment],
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
                crate::content::put_blob(client, &file.name, &file.mime, &file.bytes).await?;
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
