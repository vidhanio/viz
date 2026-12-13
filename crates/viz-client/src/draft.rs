//! Lossless editor draft codec and synchronization rules.
//!
//! The editor stores atomic pills as byte ranges over Markdown; the wire
//! stores canonical reference links. [`encode`] and [`decode`] translate
//! between them, while [`DraftSync`] decides when the server's saved prompt
//! may replace local text.
//!
//! The rules live here once for every client:
//!
//! - Local edits are never lost. While the editor's prompt differs from the one
//!   it last loaded or wrote, or a write is unacknowledged, nothing from the
//!   server replaces it.
//! - Every write names the revision it replaces, and the server applies it only
//!   to that revision. Writes of one draft go one at a time: newer text waits
//!   for the write in flight, then replaces its revision. A write the server
//!   refuses as stale reads the server's prompt and reconciles: text the server
//!   appended meanwhile (a stopped prompt returned to the draft) is appended to
//!   the editor's text, and otherwise the editor's text wins.
//! - A prompt is applied only if it is newer than what the editor shows. The
//!   editor remembers the revision its text came from, so a delayed read, a
//!   read for a draft that is no longer open, or the echo of the editor's own
//!   save cannot apply.
//! - Unacknowledged writes survive a reconnect and are sent again; a rejected
//!   write is retried by the next save.
//! - A saved prompt names only stored blobs: [`write_draft`] uploads the local
//!   attachments a prompt references before saving it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use viz_protocol::{
    BlobDigest, DeleteDraft, Draft, DraftBody, DraftId, DraftTarget, DraftWritten, IdempotencyKey,
    Prompt, PromptAttachment, PromptRef, SaveDraft,
};

use crate::{Ticket, workspace::WorkspaceReplica};

/// Stable identity for a reference throughout editor changes and draft merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefId {
    Reference(uuid::Uuid),
    LocalAttachment(uuid::Uuid),
}

impl RefId {
    /// Generates a new random reference identity.
    #[must_use]
    pub fn new() -> Self {
        Self::Reference(uuid::Uuid::new_v4())
    }
}

impl Default for RefId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for RefId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reference(id) | Self::LocalAttachment(id) => id.fmt(f),
        }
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAttachment {
    pub id: RefId,
    /// Display filename.
    pub name: String,
    /// MIME media type.
    pub mime: String,
    pub content: Content,
}

/// An attachment's bytes and the digest that names them, computed together
/// so the digest is always theirs.
#[derive(Clone, PartialEq, Eq)]
pub struct Content {
    bytes: Bytes,
    digest: BlobDigest,
}

impl Content {
    #[must_use]
    pub fn new(bytes: Bytes) -> Self {
        Self {
            digest: BlobDigest::of_bytes(&bytes),
            bytes,
        }
    }

    #[must_use]
    pub const fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// The blob these bytes are stored as.
    #[must_use]
    pub const fn digest(&self) -> &BlobDigest {
        &self.digest
    }
}

/// Leaves out the bytes themselves.
impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Content")
            .field("digest", &self.digest)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl DraftAttachment {
    /// A new local attachment of `bytes`.
    #[must_use]
    pub fn new(name: String, mime: String, bytes: Bytes) -> Self {
        Self {
            id: RefId::LocalAttachment(uuid::Uuid::new_v4()),
            name,
            mime,
            content: Content::new(bytes),
        }
    }

    #[must_use]
    pub const fn bytes(&self) -> &Bytes {
        self.content.bytes()
    }

    /// Metadata for a prompt referring to these bytes.
    #[must_use]
    pub fn reference(&self) -> PromptAttachment {
        PromptAttachment {
            id: self.content.digest().clone(),
            name: self.name.clone(),
            mime: self.mime.clone(),
        }
    }

    /// References a local attachment in the editor.
    #[must_use]
    pub fn pill(&self) -> (PillRef, String) {
        let target = PromptRef::Attachment {
            id: self.content.digest().clone(),
            name: self.name.clone(),
            mime: self.mime.clone(),
        };
        (PillRef::with_id(self.id, target), self.name.clone())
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
    /// Prepared attachments pending for the next send.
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
pub fn remove(draft: &mut DraftData, id: RefId) {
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
        if pill.reference.id == id {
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
    /// Load the draft's prompt and pass it to [`DraftSync::loaded`].
    Read(DraftId),
    /// Replace the editor's contents with this saved prompt.
    Show(Prompt),
    /// Send this write and report it to [`DraftSync::saved`] or
    /// [`DraftSync::failed`].
    Write(DraftWrite),
    /// Replace the editor's contents with `show`, its text reconciled with
    /// the server's, then send `write`, which saves it.
    Merge { show: Prompt, write: DraftWrite },
}

/// A save, or a deletion when `draft` is `None`, of the revision `expected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftWrite {
    pub id: DraftId,
    pub ticket: Ticket,
    pub draft: Option<Draft>,
    /// The revision this write replaces; `None` when the server holds no
    /// copy this client knows of.
    pub expected: Option<u64>,
    /// Attachments `draft` names that this client has not stored yet.
    pub upload: Vec<BlobDigest>,
}

/// A server copy of a draft as this client last knew it.
#[derive(Debug, Clone, Default)]
struct Base {
    /// `None` when the server holds no copy.
    revision: Option<u64>,
    /// The prompt at `revision`, when this client knows it.
    prompt: Option<Prompt>,
}

impl Base {
    const fn revision(&self) -> u64 {
        match self.revision {
            Some(revision) => revision,
            None => 0,
        }
    }

    /// The prompt to save over `server` so that neither what the server
    /// gained since this base nor the editor's `local` text is lost; `None`
    /// when `server` already holds what to keep.
    fn reconcile(&self, server: &Prompt, local: &Prompt) -> Option<Prompt> {
        if server == local {
            return None;
        }
        let Some(base) = &self.prompt else {
            // Without the base, keep both unless the server holds nothing.
            if server.is_blank() {
                return Some(local.clone());
            }
            let mut merged = server.clone();
            merged.append(local);
            return Some(merged);
        };
        if local == base {
            return None;
        }
        let mut merged = local.clone();
        if let Some(added) = server.appended_to(base) {
            merged.append(&added);
        }
        Some(merged)
    }
}

/// The newest content to write for one draft and the write in flight.
#[derive(Debug, Clone)]
struct Pending {
    /// The newest content: a draft, or `None` to delete it.
    draft: Option<Draft>,
    /// Names `draft`.
    ticket: Ticket,
    /// The server copy the next write replaces.
    base: Base,
    state: WriteState,
}

#[derive(Debug, Clone)]
enum WriteState {
    /// This write is in flight; newer content waits for its reply.
    Sending {
        ticket: Ticket,
        draft: Option<Draft>,
    },
    /// The server refused the newest write; the next save retries it.
    Failed,
    /// The server held another revision; its prompt is being read to
    /// reconcile with.
    Reconciling,
}

impl Pending {
    /// Sends the newest content, replacing `base`. Attachments already
    /// `staged` are not uploaded again.
    fn dispatch(&mut self, id: DraftId, staged: &HashSet<BlobDigest>) -> DraftWrite {
        let draft = self.draft.clone();
        self.state = WriteState::Sending {
            ticket: self.ticket,
            draft: draft.clone(),
        };
        let upload = unstaged(draft.as_ref(), staged);
        DraftWrite {
            id,
            ticket: self.ticket,
            draft,
            expected: self.base.revision,
            upload,
        }
    }

    /// Replaces the newest content with its reconciliation against the
    /// `server`'s copy and returns the reconciled prompt; `None`, leaving
    /// the content as it is, when the server's copy should stand.
    fn reconciled(
        &mut self,
        id: DraftId,
        server: &Base,
        open_target: Option<DraftTarget>,
    ) -> Option<Prompt> {
        let server_prompt = server.prompt.clone().unwrap_or_default();
        let local = self
            .draft
            .as_ref()
            .map(|draft| draft.prompt.clone())
            .unwrap_or_default();
        let merged = self.base.reconcile(&server_prompt, &local)?;
        if merged.is_blank() {
            // Deleting a copy that is already gone is no change.
            server.revision?;
            self.draft = None;
            return Some(merged);
        }
        let target = self
            .draft
            .as_ref()
            .map(|draft| draft.target.clone())
            .or(open_target)?;
        let updated_at = self.draft.as_ref().map_or(0, |draft| draft.updated_at);
        self.draft = Some(Draft {
            id,
            target,
            prompt: merged.clone(),
            updated_at,
        });
        Some(merged)
    }

    /// The write in flight, to send again on a new connection.
    fn in_flight(&self, id: DraftId, staged: &HashSet<BlobDigest>) -> Option<DraftWrite> {
        let WriteState::Sending { ticket, draft } = &self.state else {
            return None;
        };
        Some(DraftWrite {
            id,
            ticket: *ticket,
            draft: draft.clone(),
            expected: self.base.revision,
            upload: unstaged(draft.as_ref(), staged),
        })
    }
}

#[derive(Debug, Clone)]
struct Open {
    id: DraftId,
    /// The server copy the editor's text was loaded from or saved as.
    saved: Base,
    /// The newest revision the directory has listed.
    latest: u64,
    /// The prompt and target the editor last loaded or wrote.
    prompt: Prompt,
    target: Option<DraftTarget>,
    reading: bool,
}

/// One editor's draft and every unacknowledged draft write.
#[derive(Debug, Clone, Default)]
pub struct DraftSync {
    open: Option<Open>,
    writes: BTreeMap<DraftId, Pending>,
    /// The attachments this client stored. A digest names fixed bytes, so
    /// an entry stays true until its blob is collected, which a failed save
    /// reveals.
    staged: HashSet<BlobDigest>,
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
        let mut open = Open {
            id,
            saved: Base::default(),
            latest: summary.map_or(0, |summary| summary.revision),
            prompt: Prompt::default(),
            target: summary.map(|summary| summary.target.clone()),
            reading: false,
        };
        if let Some(pending) = self.writes.get(&id) {
            if let Some(draft) = &pending.draft {
                open.prompt = draft.prompt.clone();
                open.target = Some(draft.target.clone());
            }
            open.saved = pending.base.clone();
            open.latest = open.latest.max(open.saved.revision());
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
                open.saved = Base::default();
                open.latest = 0;
                open.prompt = Prompt::default();
                return (!current.is_blank()).then(|| DraftAction::Show(Prompt::default()));
            }
            None => {}
        }
        self.refresh(current)
    }

    /// Applies a prompt read for `id`: one a stale write reconciles with, or
    /// one newer than a clean editor's text.
    pub fn loaded(
        &mut self,
        id: DraftId,
        body: Option<DraftBody>,
        current: &Prompt,
    ) -> Option<DraftAction> {
        if self
            .writes
            .get(&id)
            .is_some_and(|pending| matches!(pending.state, WriteState::Reconciling))
        {
            return self.reconcile(id, body, current);
        }
        let dirty = self.dirty(current);
        let open = self.open.as_mut().filter(|open| open.id == id)?;
        open.reading = false;
        let body = body.filter(|body| body.revision > open.saved.revision())?;
        open.latest = open.latest.max(body.revision);
        if dirty {
            return None;
        }
        open.saved = Base {
            revision: Some(body.revision),
            prompt: Some(body.prompt.clone()),
        };
        open.prompt = body.prompt;
        if *current != open.prompt {
            return Some(DraftAction::Show(open.prompt.clone()));
        }
        self.refresh(current)
    }

    /// Writes the editor's prompt and target when either changed since the
    /// server last had them, or retries a rejected write. A blank prompt
    /// deletes the draft. Returns no write while another write of the draft
    /// is in flight; that one's reply sends this.
    pub fn save(&mut self, current: &Prompt, target: DraftTarget, now: i64) -> Option<DraftAction> {
        let id = self.open.as_ref()?.id;
        let failed = self.rejected(id);
        let pending = self.writes.contains_key(&id);
        let open = self.open.as_mut()?;
        if !failed && open.prompt == *current && open.target.as_ref() == Some(&target) {
            return None;
        }
        let blank = current.is_blank();
        if blank && open.latest == 0 && open.saved.revision.is_none() && !pending {
            open.prompt = Prompt::default();
            return None;
        }
        open.prompt = current.clone();
        open.target = Some(target.clone());
        let base = open.saved.clone();
        let draft = (!blank).then(|| Draft {
            id,
            target,
            prompt: current.clone(),
            updated_at: now,
        });
        self.record(id, draft, base).map(DraftAction::Write)
    }

    /// Writes `id` whether or not it is open: a recovered prompt, or a
    /// deletion once the draft is sent or discarded. A draft that is not open
    /// replaces the revision `directory` lists. Returns no write while
    /// another write of the draft is in flight; that one's reply sends this.
    pub fn write(
        &mut self,
        id: DraftId,
        draft: Option<Draft>,
        directory: &WorkspaceReplica,
    ) -> Option<DraftWrite> {
        let base = match self.open.as_mut().filter(|open| open.id == id) {
            Some(open) => {
                open.prompt = draft
                    .as_ref()
                    .map(|draft| draft.prompt.clone())
                    .unwrap_or_default();
                open.target = draft.as_ref().map(|draft| draft.target.clone());
                open.saved.clone()
            }
            None => Base {
                revision: directory.draft_summary(id).map(|summary| summary.revision),
                prompt: None,
            },
        };
        self.record(id, draft, base)
    }

    /// Settles the write `ticket` with what the server did. Sends the newest
    /// content if it changed meanwhile, or reads the server's prompt to
    /// reconcile with if the write was stale.
    pub fn saved(
        &mut self,
        id: DraftId,
        ticket: Ticket,
        reply: DraftReply,
        current: &Prompt,
    ) -> Option<DraftAction> {
        let DraftReply { written, staged } = reply;
        self.staged.extend(staged);
        let pending = self.writes.get_mut(&id)?;
        let WriteState::Sending {
            ticket: sent,
            draft: sent_draft,
        } = &pending.state
        else {
            return None;
        };
        if *sent != ticket {
            return None;
        }
        let base = match written {
            DraftWritten::Saved { revision } => Base {
                revision: Some(revision),
                prompt: sent_draft.as_ref().map(|draft| draft.prompt.clone()),
            },
            DraftWritten::Deleted => Base {
                revision: None,
                prompt: Some(Prompt::default()),
            },
            DraftWritten::Conflict { revision } => {
                pending.state = WriteState::Reconciling;
                if let Some(open) = self.open.as_mut().filter(|open| open.id == id) {
                    open.latest = open.latest.max(revision.unwrap_or(0));
                    open.reading = true;
                }
                return Some(DraftAction::Read(id));
            }
        };
        let next = if pending.ticket == ticket {
            self.writes.remove(&id);
            None
        } else {
            pending.base = base.clone();
            Some(pending.dispatch(id, &self.staged))
        };
        let open = self.open.as_mut().filter(|open| open.id == id)?;
        open.latest = open.latest.max(base.revision());
        open.saved = base;
        next.map_or_else(
            || self.refresh(current),
            |write| Some(DraftAction::Write(write)),
        )
    }

    /// Records that the server rejected the write `ticket`. Returns whether
    /// it blocked the draft, including edits queued behind this write.
    pub fn failed(&mut self, id: DraftId, ticket: Ticket) -> bool {
        let Some(pending) = self.writes.get_mut(&id) else {
            return false;
        };
        match &pending.state {
            WriteState::Sending { ticket: sent, .. } if *sent == ticket => {
                pending.state = WriteState::Failed;
                // A staged blob may have been collected since; upload again.
                self.staged.clear();
                true
            }
            WriteState::Sending { .. } | WriteState::Failed | WriteState::Reconciling => false,
        }
    }

    /// Whether the last write of `id` was rejected.
    #[must_use]
    pub fn rejected(&self, id: DraftId) -> bool {
        self.writes
            .get(&id)
            .is_some_and(|pending| matches!(pending.state, WriteState::Failed))
    }

    /// The unacknowledged local version of `id`: `Some(None)` while its
    /// deletion is unacknowledged. Lists show it over the directory's entry.
    #[must_use]
    pub fn local_draft(&self, id: DraftId) -> Option<Option<&Draft>> {
        self.writes.get(&id).map(|pending| pending.draft.as_ref())
    }

    /// Unacknowledged saves, for lists to show over the directory.
    pub fn local_drafts(&self) -> impl Iterator<Item = &Draft> {
        self.writes
            .values()
            .filter_map(|pending| pending.draft.as_ref())
    }

    /// The steps to take again on a new connection: writes in flight are
    /// sent again, and reads lost with the old one start again.
    pub fn reconnect(&mut self) -> impl Iterator<Item = DraftAction> + '_ {
        if let Some(open) = &mut self.open {
            open.reading = false;
        }
        let staged = &self.staged;
        self.writes
            .iter()
            .filter_map(move |(id, pending)| match pending.state {
                WriteState::Sending { .. } => {
                    pending.in_flight(*id, staged).map(DraftAction::Write)
                }
                WriteState::Reconciling => Some(DraftAction::Read(*id)),
                WriteState::Failed => None,
            })
    }

    fn record(&mut self, id: DraftId, draft: Option<Draft>, base: Base) -> Option<DraftWrite> {
        let ticket = self.tickets.next();
        let Some(pending) = self.writes.get_mut(&id) else {
            let mut pending = Pending {
                draft,
                ticket,
                base,
                state: WriteState::Failed,
            };
            let write = pending.dispatch(id, &self.staged);
            self.writes.insert(id, pending);
            return Some(write);
        };
        pending.draft = draft;
        pending.ticket = ticket;
        match pending.state {
            WriteState::Sending { .. } | WriteState::Reconciling => None,
            WriteState::Failed => Some(pending.dispatch(id, &self.staged)),
        }
    }

    /// Reconciles a stale write of `id` with the server's copy, `body`.
    fn reconcile(
        &mut self,
        id: DraftId,
        body: Option<DraftBody>,
        current: &Prompt,
    ) -> Option<DraftAction> {
        let mut pending = self.writes.remove(&id)?;
        let open = self.open.as_mut().filter(|open| open.id == id);
        let server_prompt = body
            .as_ref()
            .map(|body| body.prompt.clone())
            .unwrap_or_default();
        let server = Base {
            revision: body.map(|body| body.revision),
            prompt: Some(server_prompt.clone()),
        };
        let open_target = open.as_ref().and_then(|open| open.target.clone());
        let Some(merged) = pending.reconciled(id, &server, open_target) else {
            // The server's copy stands.
            let open = open?;
            open.reading = false;
            open.latest = open.latest.max(server.revision());
            open.prompt.clone_from(&server_prompt);
            open.saved = server;
            return (*current != server_prompt).then_some(DraftAction::Show(server_prompt));
        };
        pending.ticket = self.tickets.next();
        pending.base = server.clone();
        let write = pending.dispatch(id, &self.staged);
        self.writes.insert(id, pending);
        let Some(open) = open else {
            return Some(DraftAction::Write(write));
        };
        open.reading = false;
        open.latest = open.latest.max(server.revision());
        open.saved = server;
        open.prompt.clone_from(&merged);
        if *current == merged {
            Some(DraftAction::Write(write))
        } else {
            Some(DraftAction::Merge {
                show: merged,
                write,
            })
        }
    }

    fn dirty(&self, current: &Prompt) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.prompt != *current || self.writes.contains_key(&open.id))
    }

    fn refresh(&mut self, current: &Prompt) -> Option<DraftAction> {
        let dirty = self.dirty(current);
        let open = self.open.as_mut()?;
        if open.reading || dirty || open.latest <= open.saved.revision() {
            return None;
        }
        open.reading = true;
        Some(DraftAction::Read(open.id))
    }
}

/// The attachments `draft` names that are not `staged`.
fn unstaged(draft: Option<&Draft>, staged: &HashSet<BlobDigest>) -> Vec<BlobDigest> {
    draft
        .into_iter()
        .flat_map(|draft| draft.prompt.attachments())
        .map(|attachment| attachment.id)
        .filter(|digest| !staged.contains(digest))
        .collect()
}

/// What the server did with a [`DraftWrite`], for [`DraftSync::saved`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftReply {
    pub written: DraftWritten,
    /// The attachments uploaded for the write.
    pub staged: Vec<BlobDigest>,
}

/// Sends `write` and returns what the server did. The attachments in
/// `write.upload` are stored first, from `attachments`, so the saved draft
/// never depends on this client's memory.
///
/// # Errors
///
/// Returns transport errors, a rejected upload, or a server rejection.
pub async fn write_draft(
    client: &crate::Client,
    write: DraftWrite,
    attachments: &[DraftAttachment],
) -> crate::Result<DraftReply> {
    let Some(draft) = write.draft else {
        let Some(expected_revision) = write.expected else {
            // The server never held it.
            return Ok(DraftReply {
                written: DraftWritten::Deleted,
                staged: Vec::new(),
            });
        };
        let written = client
            .request_revisioned(&DeleteDraft {
                draft: write.id,
                expected_revision,
            })
            .await?
            .value;
        return Ok(DraftReply {
            written,
            staged: Vec::new(),
        });
    };
    let staged = upload(client, attachments, write.upload).await?;
    let written = client
        .request_revisioned(&SaveDraft {
            draft,
            expected_revision: write.expected,
        })
        .await?
        .value;
    Ok(DraftReply { written, staged })
}

/// Read the draft requested by the synchronizer.
///
/// # Errors
///
/// Returns the transport or server rejection.
pub async fn read_draft(client: crate::Client, draft: DraftId) -> crate::Result<Option<DraftBody>> {
    client.request(&viz_protocol::ReadDraft { draft }).await
}

/// Stores the bytes of each attachment `prompt` names.
///
/// # Errors
///
/// Returns transport errors or a rejected upload.
pub async fn upload_prompt_attachments(
    client: &crate::Client,
    attachments: &[DraftAttachment],
    prompt: &Prompt,
) -> crate::Result<()> {
    let named = prompt.attachments().map(|attachment| attachment.id);
    upload(client, attachments, named).await?;
    Ok(())
}

/// Stores each of `digests` held in `attachments`, once, and returns those
/// it stored.
async fn upload(
    client: &crate::Client,
    attachments: &[DraftAttachment],
    digests: impl IntoIterator<Item = BlobDigest>,
) -> crate::Result<Vec<BlobDigest>> {
    let digests: HashSet<BlobDigest> = digests.into_iter().collect();
    let mut staged = Vec::new();
    for digest in digests {
        if let Some(file) = attachments
            .iter()
            .find(|file| *file.content.digest() == digest)
        {
            crate::content::put_blob(client, &file.name, &file.mime, file.bytes()).await?;
            staged.push(digest);
        }
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use viz_protocol::{DraftSummary, ThreadId, WorkspaceChange};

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

    fn saved(revision: u64) -> DraftReply {
        DraftReply {
            written: DraftWritten::Saved { revision },
            staged: Vec::new(),
        }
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
        let id = DraftId::for_thread(thread);
        let other = DraftId::for_thread(ThreadId::from_u128(2));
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
            sync.saved(id, write.ticket, saved(2), &typed),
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
    #[test]
    fn rejected_save_reports_queued_edits_and_retries_on_edit() -> Result<(), &'static str> {
        let thread = ThreadId::from_u128(1);
        let id = DraftId::for_thread(thread);
        let target = DraftTarget::Thread { thread };
        let mut sync = DraftSync::default();
        sync.open(id, &WorkspaceReplica::default(), &Prompt::default());
        let Some(DraftAction::Write(first)) = sync.save(&Prompt::new("a"), target.clone(), 0)
        else {
            return Err("missing initial save");
        };
        assert_eq!(sync.save(&Prompt::new("ab"), target.clone(), 1), None);
        assert!(sync.failed(id, first.ticket));
        assert!(sync.rejected(id));
        let edited = Prompt::new("abc");
        let Some(DraftAction::Write(retry)) = sync.save(&edited, target, 2) else {
            return Err("missing retry");
        };
        assert_eq!(retry.draft.map(|draft| draft.prompt), Some(edited.clone()));
        assert!(!sync.failed(id, first.ticket));
        assert_eq!(sync.saved(id, retry.ticket, saved(1), &edited), None);
        assert_eq!(sync.local_draft(id), None);
        Ok(())
    }

    /// Writes of one draft go one at a time, each replacing the revision the
    /// last one committed, and the newest text is the last one sent.
    #[test]
    fn writes_of_one_draft_are_serialized() {
        let thread = ThreadId::from_u128(1);
        let id = DraftId::for_thread(thread);
        let directory = WorkspaceReplica::default();
        let mut sync = DraftSync::default();
        let target = DraftTarget::Thread { thread };
        assert_eq!(sync.open(id, &directory, &Prompt::default()), None);

        let first = Prompt::new("a");
        let Some(DraftAction::Write(write)) = sync.save(&first, target.clone(), 0) else {
            panic!("the first edit is sent");
        };
        assert_eq!(write.expected, None, "the server holds no copy yet");
        let second = Prompt::new("ab");
        assert_eq!(sync.save(&second, target.clone(), 0), None, "it waits");
        let third = Prompt::new("abc");
        assert_eq!(sync.save(&third, target, 0), None, "it waits");

        let Some(DraftAction::Write(next)) = sync.saved(id, write.ticket, saved(5), &third) else {
            panic!("the newest text follows");
        };
        assert_eq!(next.expected, Some(5));
        assert_eq!(next.draft.map(|draft| draft.prompt), Some(third.clone()));
        assert_eq!(sync.saved(id, next.ticket, saved(6), &third), None);
        assert_eq!(sync.local_draft(id), None, "nothing is left to send");
    }

    /// A stale write reads the server's copy: text a stop appended there is
    /// kept after the editor's own text, and the merge replaces the server's
    /// revision.
    #[test]
    fn a_stale_write_keeps_what_the_server_appended() {
        let thread = ThreadId::from_u128(1);
        let id = DraftId::for_thread(thread);
        let mut directory = WorkspaceReplica::default();
        listed(&mut directory, id, 1);
        let mut sync = DraftSync::default();
        let target = DraftTarget::Thread { thread };
        let empty = Prompt::default();
        assert_eq!(
            sync.open(id, &directory, &empty),
            Some(DraftAction::Read(id))
        );
        assert_eq!(
            sync.loaded(id, Some(body(1, "draft")), &empty),
            Some(DraftAction::Show(Prompt::new("draft")))
        );

        let typed = Prompt::new("draft, edited");
        let Some(DraftAction::Write(write)) = sync.save(&typed, target, 0) else {
            panic!("the edit is sent");
        };
        assert_eq!(write.expected, Some(1));
        let conflict = DraftReply {
            written: DraftWritten::Conflict { revision: Some(2) },
            staged: Vec::new(),
        };
        assert_eq!(
            sync.saved(id, write.ticket, conflict, &typed),
            Some(DraftAction::Read(id))
        );
        let mut stopped = Prompt::new("draft");
        stopped.append(&Prompt::new("stopped prompt"));
        let server = DraftBody {
            revision: 2,
            prompt: stopped,
        };
        let Some(DraftAction::Merge { show, write }) = sync.loaded(id, Some(server), &typed) else {
            panic!("the editor's text and the stopped prompt merge");
        };
        let mut merged = typed;
        merged.append(&Prompt::new("stopped prompt"));
        assert_eq!(show, merged);
        assert_eq!(write.expected, Some(2));
        assert_eq!(write.draft.map(|draft| draft.prompt), Some(merged));
    }
}
