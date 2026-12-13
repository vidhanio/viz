//! Lossless editor draft codec and synchronization rules.
//!
//! The editor stores atomic pills as byte ranges over Markdown; the wire
//! stores canonical reference links. [`encode`] and [`decode`] translate
//! between them, while [`DraftSync`] decides when the server's saved prompt
//! may replace local text.
//!
//! Launches and their pending submissions live in the client database.
//! Thread drafts follow the server revision stream:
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
//! - Local attachment bytes remain on this device until submission.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    time::Duration,
};

mod lifecycle;
mod store;
pub use store::{LocalJob, LocalReply, Store};
mod submit;
use bytes::Bytes;
pub use lifecycle::{DraftEffect, DraftMsg, DraftTasks, Edit, Job};
use serde::{Deserialize, Serialize};
pub(crate) use submit::PendingSubmission;
pub use submit::{PROMPT_CHAR_LIMIT, SubmissionEffect, SubmissionMsg};
use viz_protocol::{
    BlobDigest, DeleteDraft, Draft, DraftBody, DraftId, DraftWritten, Prompt, PromptAttachment,
    PromptRef, SaveDraft, ThreadId,
};

use crate::{
    SessionId, Ticket, commands,
    core::{Effect, Target},
    placement::{LaunchOverrides, LaunchSettings},
    workspace::WorkspaceReplica,
};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftPill {
    pub range: Range<usize>,
    pub reference: PillRef,
}

/// Local unsent or fetched raw-byte attachment held in memory without base64
/// encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Content {
    bytes: Bytes,
    #[serde(skip)]
    digest: BlobDigest,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Bytes::deserialize(deserializer).map(Self::new)
    }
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftData {
    /// Markdown prompt text (including pill label spans).
    pub text: String,
    /// Atomic inline chips and their stable reference identities.
    pub pills: Vec<DraftPill>,
    /// Prepared attachments pending for the next send.
    pub attachments: Vec<DraftAttachment>,
}

impl DraftData {
    /// Encode shared references while keeping local files on this device.
    #[must_use]
    pub fn wire_prompt(&self) -> Prompt {
        let mut shared = self.clone();
        shared
            .pills
            .retain(|pill| !matches!(pill.reference.id, RefId::LocalAttachment(_)));
        encode(&shared)
    }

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

/// A save, or a deletion when `draft` is `None`, of the revision `expected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftWrite {
    pub id: DraftId,
    pub ticket: Ticket,
    pub draft: Option<Draft>,
    /// The revision this write replaces; `None` when the server holds no
    /// copy this client knows of.
    pub expected: Option<u64>,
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

/// A superseding edit waits for both its deadline and the preceding response.
#[derive(Debug)]
struct Pending {
    draft: Option<Draft>,
    base: Base,
    state: WriteState,
}

#[derive(Debug)]
enum WriteState {
    Waiting,
    Sending(Box<DraftWrite>),
    Reconciling,
}

#[derive(Debug)]
struct Open {
    id: DraftId,
    target: Target,
    prompt: Prompt,
    saved: Base,
}

/// One visible editor and every unacknowledged change in its environment.
#[derive(Debug, Default)]
pub struct DraftSync {
    submissions: BTreeMap<DraftId, PendingSubmission>,
    open: Option<Open>,
    writes: BTreeMap<DraftId, Pending>,
    timers: BTreeMap<DraftId, Ticket>,
    reads: BTreeMap<DraftId, Ticket>,
    local: BTreeMap<DraftId, DraftData>,
    launches: store::Launches,
    tickets: Ticket,
}

impl DraftSync {
    /// The draft shown in the visible editor.
    #[must_use]
    pub fn open_id(&self) -> Option<DraftId> {
        self.open.as_ref().map(|open| open.id)
    }

    /// Destination for files arriving offscreen.
    pub(crate) fn parked_mut(&mut self, id: DraftId) -> &mut DraftData {
        if let Some(pending) = self.submissions.get_mut(&id) {
            pending.edited();
        }
        if let Some(row) = self.launches.rows.get_mut(&id) {
            return &mut row.data;
        }
        self.local.entry(id).or_default()
    }

    pub(crate) fn load_launches(&mut self, environment: &str, out: &mut Vec<Effect>) {
        self.launches.load(environment, out);
    }

    /// Saved launches and unsaved edits for this environment.
    pub fn launches(&self) -> impl Iterator<Item = LaunchDraft<'_>> {
        self.launches.rows.iter().map(|(&id, row)| LaunchDraft {
            id,
            settings: &row.settings,
            updated_at: row.updated_at,
            preview: row.data.wire_prompt().preview(),
            attachments: row.data.attachments.len(),
        })
    }

    pub(crate) fn present(
        &mut self,
        target: Target,
        workspace: &WorkspaceReplica,
        overrides: &LaunchOverrides,
        out: &mut Vec<Effect>,
    ) {
        let id = match target {
            Target::Home => {
                self.close();
                return;
            }
            Target::Launch(id) => id,
            Target::Thread(thread) => DraftId::for_thread(thread),
        };
        if self.open_id() == Some(id) {
            return;
        }
        self.close();
        let pending = self.writes.get(&id);
        let launch = self.launches.rows.get(&id);
        let mut data = self.local.get(&id).cloned().unwrap_or_default();
        if let Some(row) = launch {
            data = row.data.clone();
        } else if data.is_empty()
            && let Some(prompt) = pending
                .and_then(|pending| pending.draft.as_ref())
                .map(|draft| &draft.prompt)
                .or_else(|| self.submission(id)?.original())
        {
            data = decode(prompt);
        }
        self.open = Some(Open {
            id,
            target,
            prompt: data.wire_prompt(),
            saved: pending
                .map(|pending| pending.base.clone())
                .unwrap_or_default(),
        });
        if let Some(row) = launch {
            let mut settings = LaunchSettings {
                project: row.settings.project.clone(),
                ..LaunchSettings::default()
            };
            overrides.apply(&mut settings, row.settings.clone());
            out.push(Effect::Draft(DraftEffect::Launch(Box::new(settings))));
        }
        if !data.is_empty() {
            out.push(Effect::Draft(DraftEffect::Show(data)));
        }
        self.refresh(workspace, out);
    }

    pub(crate) fn close(&mut self) {
        if let Some(open) = self.open.take()
            && !self.reconciling(open.id)
        {
            self.reads.remove(&open.id);
        }
    }

    fn reconciling(&self, id: DraftId) -> bool {
        self.writes
            .get(&id)
            .is_some_and(|pending| matches!(pending.state, WriteState::Reconciling))
    }

    /// Only thread edits require a connection to flush.
    pub(crate) fn needs_server(&self) -> bool {
        !self.writes.is_empty()
    }

    pub(crate) fn dirty(&self) -> bool {
        !self.writes.is_empty() || !self.launches.dirty.is_empty()
    }

    pub(crate) fn flush(&mut self) -> Vec<Effect> {
        let mut out = Vec::new();
        let ids: Vec<_> = self
            .writes
            .keys()
            .chain(self.launches.dirty.keys())
            .copied()
            .collect();
        for id in ids {
            self.cancel(id, &mut out);
            self.dispatch(id, &mut out);
        }
        out
    }

    pub(crate) fn follow(
        &mut self,
        workspace: &WorkspaceReplica,
        removed: &[ThreadId],
        out: &mut Vec<Effect>,
    ) {
        for thread in removed {
            let id = DraftId::for_thread(*thread);
            if self.open_id() == Some(id) {
                self.close();
            }
            self.cancel(id, out);
            self.local.remove(&id);
            self.submissions.remove(&id);
            self.writes.remove(&id);
            self.reads.remove(&id);
        }

        self.refresh(workspace, out);
    }

    pub(crate) fn submission(&self, id: DraftId) -> Option<&PendingSubmission> {
        self.submissions.get(&id)
    }

    pub(crate) fn connected(
        &mut self,
        session: SessionId,
        workspace: &WorkspaceReplica,
        previous: &WorkspaceReplica,
        out: &mut Vec<Effect>,
    ) {
        self.reads.clear();
        let removed: Vec<_> = previous
            .threads()
            .map(|thread| thread.id)
            .filter(|id| workspace.summary(*id).is_none())
            .collect();
        self.follow(workspace, &removed, out);
        for pending in self
            .submissions
            .values_mut()
            .filter(|pending| pending.reconnect())
        {
            out.push(pending.issue(session, self.tickets.next()));
        }
        let ids: Vec<_> = self.writes.keys().copied().collect();
        for id in ids {
            match &self.writes[&id].state {
                WriteState::Reconciling => self.read(id, out),
                WriteState::Sending(write) => Self::run(Job::Write(*write.clone()), out),
                WriteState::Waiting => self.dispatch(id, out),
            }
        }
    }

    fn run(job: Job, out: &mut Vec<Effect>) {
        out.push(Effect::Draft(DraftEffect::Run(Box::new(job))));
    }

    fn read(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        let ticket = self.tickets.next();
        self.reads.insert(id, ticket);
        Self::run(Job::Read(id, ticket), out);
    }

    fn refresh(&mut self, workspace: &WorkspaceReplica, out: &mut Vec<Effect>) {
        let Some(open) = &self.open else { return };
        if matches!(open.target, Target::Launch(_)) || self.writes.contains_key(&open.id) {
            return;
        }
        match workspace.draft_summary(open.id) {
            Some(summary)
                if summary.revision > open.saved.revision()
                    && !self.reads.contains_key(&open.id) =>
            {
                self.read(open.id, out);
            }
            None if open.saved.revision.is_some() || self.reads.contains_key(&open.id) => {
                self.reads.remove(&open.id);
                self.show(open.id, Base::default(), Prompt::default(), out);
            }
            _ => {}
        }
    }

    fn cancel(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        if let Some(ticket) = self.timers.remove(&id) {
            out.push(Effect::Draft(DraftEffect::Cancel(id, ticket)));
        }
    }

    fn track_launch(&mut self, id: DraftId, row: store::Row, out: &mut Vec<Effect>) {
        if self
            .launches
            .rows
            .get(&id)
            .is_some_and(|old| old.settings == row.settings && old.data == row.data)
        {
            return;
        }
        if let Some(open) = &mut self.open {
            open.prompt = row.data.wire_prompt();
        }
        if let Some(pending) = self.submissions.get_mut(&id) {
            pending.edited();
        }
        if row.data.is_empty() && !self.submissions.contains_key(&id) {
            if self.launches.rows.remove(&id).is_none() {
                return;
            }
        } else {
            self.launches.rows.insert(id, row);
        }
        self.launches.dirty.insert(id, self.tickets.next());
        self.schedule(id, out);
    }

    fn clear_launch(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        if let Some(open) = self.open.as_mut().filter(|open| open.id == id) {
            open.prompt = Prompt::default();
        }
        if let Some(pending) = self.submissions.get_mut(&id) {
            pending.edited();
            if let Some(row) = self.launches.rows.get_mut(&id) {
                row.data = DraftData::default();
            }
        } else {
            self.launches.rows.remove(&id);
        }
        self.persist(id, out);
    }

    fn persist(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        self.cancel(id, out);
        self.launches.dirty.insert(id, self.tickets.next());
        self.dispatch(id, out);
    }

    fn track(&mut self, edit: Edit, out: &mut Vec<Effect>) {
        let Edit {
            data,
            launch,
            now,
            surface,
        } = edit;
        let Some(open) = &mut self.open else { return };
        let id = open.id;
        let command = surface == commands::Surface::TuiSlash
            && commands::parse(data.text.trim(), surface).is_some();
        if matches!(open.target, Target::Launch(_)) {
            let Some(settings) = launch else { return };
            let data = if command { DraftData::default() } else { data };
            self.track_launch(
                id,
                store::Row {
                    data,
                    settings: *settings,
                    updated_at: now,
                },
                out,
            );
            return;
        }
        if launch.is_some() {
            return;
        }
        let prompt = if command {
            Prompt::default()
        } else {
            data.wire_prompt()
        };
        let draft = Draft {
            id,
            prompt,
            updated_at: now,
        };
        let blank = draft.prompt.is_blank();
        if let Some(pending) = self.submissions.get_mut(&id)
            && (open.prompt != draft.prompt || pending.files_changed(&data))
        {
            pending.edited();
        }
        if data.attachments.is_empty() {
            self.local.remove(&id);
        } else {
            self.local.insert(id, data);
        }
        if open.prompt == draft.prompt {
            return;
        }
        open.prompt.clone_from(&draft.prompt);
        let base = open.saved.clone();
        self.record(id, (!blank).then_some(draft), base);
        self.schedule(id, out);
    }

    fn schedule(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        self.cancel(id, out);
        let ticket = self.tickets.next();
        self.timers.insert(id, ticket);
        out.push(Effect::Draft(DraftEffect::Schedule {
            draft: id,
            ticket,
            delay: Duration::from_millis(350),
        }));
    }

    fn record(&mut self, id: DraftId, draft: Option<Draft>, base: Base) {
        if !self.reconciling(id) {
            self.reads.remove(&id);
        }
        let pending = self.writes.entry(id).or_insert(Pending {
            draft: None,
            base,
            state: WriteState::Waiting,
        });
        pending.draft = draft;
    }

    fn discard_thread(&mut self, id: DraftId, revision: Option<u64>, out: &mut Vec<Effect>) {
        self.cancel(id, out);
        self.local.remove(&id);
        let mut base =
            self.open
                .as_mut()
                .filter(|open| open.id == id)
                .map_or_else(Base::default, |open| {
                    open.prompt = Prompt::default();
                    open.saved.clone()
                });
        base.revision = base.revision.or(revision);
        self.record(id, None, base);
        self.dispatch(id, out);
    }

    fn dispatch(&mut self, id: DraftId, out: &mut Vec<Effect>) {
        if self.timers.contains_key(&id) {
            return;
        }
        if self.launches.dirty.contains_key(&id) {
            self.launches.dispatch(id, self.submissions.get(&id), out);
            return;
        }
        let Some(pending) = self.writes.get_mut(&id) else {
            return;
        };
        if matches!(
            pending.state,
            WriteState::Sending(_) | WriteState::Reconciling
        ) {
            return;
        }
        let write = DraftWrite {
            id,
            ticket: self.tickets.next(),
            draft: pending.draft.clone(),
            expected: pending.base.revision,
        };
        pending.state = WriteState::Sending(Box::new(write.clone()));
        Self::run(Job::Write(write), out);
    }

    fn saved(
        &mut self,
        id: DraftId,
        ticket: Ticket,
        result: crate::Result<DraftWritten>,
        out: &mut Vec<Effect>,
    ) {
        let Some(pending) = self.writes.get_mut(&id) else {
            return;
        };
        let WriteState::Sending(sent) = &pending.state else {
            return;
        };
        if sent.ticket != ticket {
            return;
        }
        let revision = match result {
            Ok(DraftWritten::Saved { revision }) => Some(revision),
            Ok(DraftWritten::Deleted) => None,
            Ok(DraftWritten::Conflict { .. }) => {
                pending.state = WriteState::Reconciling;
                self.read(id, out);
                return;
            }
            Err(error) => {
                let newer = sent.draft != pending.draft;
                pending.state = WriteState::Waiting;
                if newer {
                    self.dispatch(id, out);
                } else {
                    out.push(Effect::Draft(DraftEffect::Failed(crate::report(&error))));
                }
                return;
            }
        };
        let base = Base {
            revision,
            prompt: Some(
                sent.draft
                    .as_ref()
                    .map(|draft| draft.prompt.clone())
                    .unwrap_or_default(),
            ),
        };
        if let Some(open) = self.open.as_mut().filter(|open| open.id == id) {
            open.saved = base.clone();
        }
        if pending.draft == sent.draft {
            self.writes.remove(&id);
            self.cancel(id, out);
        } else {
            pending.base = base;
            pending.state = WriteState::Waiting;
            self.dispatch(id, out);
        }
    }

    fn loaded(
        &mut self,
        id: DraftId,
        result: crate::Result<Option<DraftBody>>,
        out: &mut Vec<Effect>,
    ) {
        self.reads.remove(&id);
        let body = match result {
            Ok(body) => body,
            Err(error) => {
                if let Some(pending) = self.writes.get_mut(&id)
                    && matches!(pending.state, WriteState::Reconciling)
                {
                    pending.state = WriteState::Waiting;
                }
                out.push(Effect::Draft(DraftEffect::Failed(crate::report(&error))));
                return;
            }
        };
        let server = Base {
            revision: body.as_ref().map(|body| body.revision),
            prompt: Some(body.map(|body| body.prompt).unwrap_or_default()),
        };
        let mut prompt = server.prompt.clone().unwrap_or_default();
        if self.reconciling(id) {
            if let Some(merged) = self.reconcile(id, &server, &prompt) {
                prompt = merged;
                self.dispatch(id, out);
            } else {
                self.cancel(id, out);
            }
        } else if self.writes.contains_key(&id)
            || self
                .open
                .as_ref()
                .is_none_or(|open| open.id != id || open.saved.revision() >= server.revision())
        {
            return;
        }
        self.show(id, server, prompt, out);
    }

    fn reconcile(&mut self, id: DraftId, server: &Base, prompt: &Prompt) -> Option<Prompt> {
        let mut pending = self.writes.remove(&id)?;
        let local = pending
            .draft
            .as_ref()
            .map(|draft| draft.prompt.clone())
            .unwrap_or_default();
        let merged = pending.base.reconcile(prompt, &local)?;
        if let Some(draft) = &mut pending.draft {
            draft.prompt = merged.clone();
        } else if !merged.is_blank() {
            return None;
        }
        pending.state = WriteState::Waiting;
        pending.base = server.clone();
        self.writes.insert(id, pending);
        Some(merged)
    }

    fn show(&mut self, id: DraftId, base: Base, prompt: Prompt, out: &mut Vec<Effect>) {
        let Some(open) = self.open.as_mut().filter(|open| open.id == id) else {
            return;
        };
        open.saved = base;
        if open.prompt == prompt {
            return;
        }
        if let Some(pending) = self.submissions.get_mut(&id) {
            pending.edited();
        }
        open.prompt = prompt;
        let mut data = decode(&open.prompt);
        if let Some(local) = self.local.get_mut(&id) {
            data.attachments.clone_from(&local.attachments);
            local.clone_from(&data);
        }
        out.push(Effect::Draft(DraftEffect::Show(data)));
    }

    pub(crate) fn update(
        &mut self,
        msg: DraftMsg,
        target: Target,
        workspace: &WorkspaceReplica,
        online: Option<SessionId>,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        match msg {
            DraftMsg::Local(reply) => reply.apply(self, online, &mut out),
            DraftMsg::Present => {
                self.present(target, workspace, &LaunchOverrides::default(), &mut out);
            }
            DraftMsg::Edit(edit) => self.track(edit, &mut out),
            DraftMsg::Due(id, ticket) => {
                if self.timers.get(&id) == Some(&ticket) {
                    self.cancel(id, &mut out);
                    self.dispatch(id, &mut out);
                }
            }
            DraftMsg::Discard(id) => self.clear_launch(id, &mut out),
            DraftMsg::Saved {
                draft,
                ticket,
                session,
                result,
            } if Some(session) == online => self.saved(draft, ticket, result, &mut out),
            DraftMsg::Loaded {
                draft,
                ticket,
                session,
                result,
            } if Some(session) == online && self.reads.get(&draft) == Some(&ticket) => {
                if let Ok(Some(body)) = &result
                    && let Some(summary) = workspace.draft_summary(draft)
                    && body.revision < summary.revision
                {
                    self.read(draft, &mut out);
                } else {
                    self.loaded(draft, result, &mut out);
                }
            }
            DraftMsg::Quit
            | DraftMsg::Resume { .. }
            | DraftMsg::Loaded { .. }
            | DraftMsg::Saved { .. } => {}
        }
        out
    }
}

/// A local launch for the sidebar or project picker.
#[derive(Debug)]
pub struct LaunchDraft<'a> {
    /// Stable launch identity.
    pub id: DraftId,
    /// Saved placement and harness options.
    pub settings: &'a LaunchSettings,
    /// Time of the last edit.
    pub updated_at: i64,
    /// Sidebar text.
    pub preview: String,
    /// Number of local files.
    pub attachments: usize,
}

/// Persist the shared prompt. Only submission uploads local bytes.
async fn write_draft(client: &crate::Client, write: DraftWrite) -> crate::Result<DraftWritten> {
    match (write.draft, write.expected) {
        (Some(draft), expected_revision) => {
            client
                .request(&SaveDraft {
                    draft,
                    expected_revision,
                })
                .await
        }
        (None, Some(expected_revision)) => {
            client
                .request(&DeleteDraft {
                    draft: write.id,
                    expected_revision,
                })
                .await
        }
        (None, None) => Ok(DraftWritten::Deleted),
    }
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
    let digests: HashSet<_> = prompt
        .attachments()
        .map(|attachment| attachment.id)
        .collect();
    for digest in digests {
        if let Some(file) = attachments
            .iter()
            .find(|file| *file.content.digest() == digest)
        {
            crate::content::put_blob(client, &file.name, &file.mime, file.bytes()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use viz_protocol::{DraftSummary, ThreadId, WorkspaceChange};

    use super::*;
    use crate::{
        SessionEvent,
        core::{Core, Msg, tests::checkouts},
        session::Change,
    };

    fn body(revision: u64, text: &str) -> DraftBody {
        DraftBody {
            revision,
            prompt: Prompt::new(text),
        }
    }

    #[derive(Default)]
    struct Editor {
        core: Core,
        session: SessionId,
        timers: BTreeMap<DraftId, Ticket>,
        latest: BTreeMap<DraftId, String>,
        confirmed: BTreeMap<DraftId, String>,
        reads: Vec<DraftMsg>,
        writes: BTreeMap<DraftId, DraftWrite>,
        saving: Option<Box<LocalJob>>,
        shown: Option<DraftData>,
        exits: usize,
    }

    impl Editor {
        fn apply(&mut self, msg: Msg) {
            for effect in self.core.update(msg) {
                let Effect::Draft(effect) = effect else {
                    continue;
                };
                self.perform(effect);
            }
        }

        fn perform(&mut self, effect: DraftEffect) {
            match effect {
                DraftEffect::Local(job) => {
                    if let Some((id, text)) = job.draft() {
                        assert_eq!(text, self.latest[&id]);
                        assert!(self.saving.replace(job).is_none());
                    } else {
                        self.send(job.succeed());
                    }
                }
                DraftEffect::Run(job) => match *job {
                    Job::Read(draft, ticket) => {
                        let text = self
                            .confirmed
                            .get(&draft)
                            .cloned()
                            .unwrap_or_else(|| format!("{draft} saved"));
                        self.reads.push(DraftMsg::Loaded {
                            draft,
                            ticket,
                            session: self.session,
                            result: Ok(Some(body(1, &text))),
                        });
                    }
                    Job::Write(write) => {
                        let draft = write.draft.as_ref().expect("nonblank edit");
                        assert_eq!(draft.id, write.id);
                        assert_ne!(draft.id, DraftId::from_u128(4));
                        assert!(draft.prompt.text.starts_with(&draft.id.to_string()));
                        if self.timers.contains_key(&draft.id) {
                            // A reconnect may replay the predecessor of a
                            // pending edit.
                            assert_ne!(draft.prompt.text, self.latest[&draft.id]);
                        }
                        assert!(self.writes.insert(draft.id, write).is_none());
                    }
                },
                DraftEffect::Schedule { draft, ticket, .. } => {
                    assert!(self.timers.insert(draft, ticket).is_none());
                }
                DraftEffect::Cancel(id, ticket) => {
                    assert_eq!(self.timers.remove(&id), Some(ticket));
                }
                DraftEffect::Show(data) => {
                    let id = self.core.drafts().open_id().expect("visible editor");
                    assert!(data.text.starts_with(&id.to_string()));
                    if let Some(latest) = self.latest.get(&id) {
                        assert_eq!(&data.text, latest);
                    }
                    self.shown = Some(data);
                }
                DraftEffect::Exit => {
                    assert!(self.timers.is_empty() && self.writes.is_empty());
                    assert_eq!(self.latest, self.confirmed);
                    self.exits += 1;
                }
                DraftEffect::Launch(settings) => {
                    assert_eq!(settings.model.as_deref(), Some("explicit"));
                }
                DraftEffect::Failed(_) => {}
            }
        }

        fn send(&mut self, msg: DraftMsg) {
            self.apply(Msg::Draft(Box::new(msg)));
        }

        fn connect(&mut self) {
            self.session.0 += 1;
            self.writes.clear();
            let mut event = checkouts(self.session);
            let SessionEvent::Connected { workspace, .. } = &mut event else {
                return;
            };
            for key in 1..=3 {
                let thread = ThreadId::from_u128(key);
                workspace.state.draft_summaries.push(DraftSummary {
                    id: DraftId::for_thread(thread),
                    preview: String::new(),
                    updated_at: 0,
                    revision: 1,
                });
            }
            self.apply(Msg::Session(Box::new(event)));
        }

        fn visit(&mut self, id: DraftId) {
            self.shown = None;
            self.apply(Msg::Home);
            if id == DraftId::from_u128(4) {
                let mut overrides = LaunchOverrides::default();
                overrides.0.model = Some("explicit".into());
                self.send(DraftMsg::Resume {
                    project: None,
                    fresh: DraftId::from_u128(4),
                    overrides: Box::new(overrides),
                });
            } else {
                self.apply(Msg::Open(ThreadId::from_uuid(id.as_uuid())));
                self.send(DraftMsg::Present);
            }
            assert_eq!(self.core.drafts().open_id(), Some(id));
            if let Some(text) = self.latest.get(&id) {
                let data = self.shown.as_ref().expect("parked editor");
                assert_eq!(data.attachments[0].bytes().as_ref(), text.as_bytes());
            }
        }

        fn edit(&mut self, step: usize) {
            let Some(id) = self.core.drafts().open_id() else {
                return;
            };
            let stale = self.timers.get(&id).copied().unwrap_or_default();
            let text = format!("{id} edit {step}");
            self.latest.insert(id, text.clone());
            let file = DraftAttachment::new(
                "file".into(),
                "text/plain".into(),
                Bytes::from(text.clone()),
            );
            self.send(DraftMsg::Edit(Edit {
                data: DraftData {
                    text,
                    attachments: vec![file],
                    ..DraftData::default()
                },
                launch: self.core.thread().is_none().then(Box::default),
                surface: commands::Surface::TuiSlash,
                now: step.try_into().expect("small step"),
            }));
            assert!(self.timers.contains_key(&id));
            let count = self.writes.len();
            self.send(DraftMsg::Due(id, stale));
            assert_eq!(self.writes.len(), count, "stale timer wrote");
            assert!(self.timers.contains_key(&id));
        }

        fn settle(&mut self, id: DraftId, result: crate::Result<DraftWritten>) {
            if id == DraftId::from_u128(4)
                && let Some(job) = self.saving.take()
            {
                let (_, text) = job.draft().expect("save");
                self.confirmed.insert(id, text);
                self.send(job.succeed());
                return;
            }
            let Some(write) = self.writes.remove(&id) else {
                return;
            };
            let text = write.draft.expect("save").prompt.text;
            let superseded = self.latest[&id] != text;
            if matches!(result, Ok(DraftWritten::Saved { .. })) {
                self.confirmed.insert(id, text);
            }
            self.send(DraftMsg::Saved {
                draft: id,
                ticket: write.ticket,
                session: self.session,
                result,
            });
            if superseded && !self.timers.contains_key(&id) {
                let next = self.writes[&id].draft.as_ref().expect("queued edit");
                assert_eq!(next.prompt.text, self.latest[&id]);
            }
        }

        fn remove(&mut self, thread: ThreadId) {
            let id = DraftId::for_thread(thread);
            self.latest.remove(&id);
            self.confirmed.remove(&id);
            self.writes.remove(&id);
            self.apply(Msg::Session(Box::new(SessionEvent::Change {
                session: self.session,
                change: Change::Workspace {
                    seq: self.core.workspace().rev() + 1,
                    changes: vec![WorkspaceChange::ThreadRemoved { thread }],
                },
            })));
            assert_ne!(self.core.drafts().open_id(), Some(id));
            assert!(!self.timers.contains_key(&id));
        }
    }

    proptest! {
        #[test]
        fn draft_edits_survive_navigation_and_quit(
            steps in prop::collection::vec((0..10u8, 1..=4usize), 1..90),
        ) {
            let mut editor = Editor::default();
            editor.connect();
            for (step, (action, key)) in steps.into_iter().enumerate() {
                let id = DraftId::from_u128(key as u128);
                match action {
                    0 | 1 => editor.visit(id),
                    2 | 3 => editor.edit(step),
                    4 => if let Some(ticket) = editor.timers.get(&id).copied() {
                        let busy = editor.writes.contains_key(&id);
                        editor.send(DraftMsg::Due(id, ticket));
                        if key == 4 {
                            assert!(editor.saving.is_some());
                            continue;
                        }
                        let write = &editor.writes[&id];
                        if !busy {
                            assert_eq!(write.draft.as_ref().expect("edit").prompt.text, editor.latest[&id]);
                        }
                    },
                    5 => editor.settle(id, Ok(DraftWritten::Saved { revision: step as u64 + 2 })),
                    6 => editor.settle(id, Err(crate::Error::Closed("failed".into()))),
                    7 if !editor.reads.is_empty() => {
                        let reply = editor.reads.swap_remove(key % editor.reads.len());
                        editor.send(reply);
                    }
                    8 => editor.connect(),
                    _ if key < 4 => editor.remove(ThreadId::from_uuid(id.as_uuid())),
                    _ => editor.visit(id),
                }
            }
            editor.send(DraftMsg::Quit);
            // Each draft has at most one outstanding write and its successor.
            for revision in 100..108 {
                let local = editor.saving.as_ref().map(|_| DraftId::from_u128(4));
                let Some(id) = editor.writes.keys().next().copied().or(local) else { break };
                editor.settle(id, Ok(DraftWritten::Saved { revision }));
            }
            assert_eq!(editor.exits, 1);
        }
    }

    /// A stop can append a prompt while a user's edit is in flight.
    #[test]
    fn a_stale_write_keeps_what_the_server_appended() {
        let mut editor = Editor::default();
        let id = DraftId::from_u128(1);
        editor.connect();
        editor.visit(id);
        let reply = editor.reads.pop().expect("read");
        editor.send(reply);
        editor.edit(1);
        editor.send(DraftMsg::Due(id, editor.timers[&id]));
        editor.settle(id, Ok(DraftWritten::Conflict { revision: Some(2) }));
        let mut stopped = Prompt::new(format!("{id} saved"));
        stopped.append(&Prompt::new("stopped prompt"));
        let mut expected = Prompt::new(&editor.latest[&id]);
        expected.append(&Prompt::new("stopped prompt"));
        editor.latest.insert(id, expected.text.clone());
        let mut reply = editor.reads.pop().expect("conflict read");
        if let DraftMsg::Loaded { result, .. } = &mut reply {
            *result = Ok(Some(DraftBody {
                revision: 2,
                prompt: stopped,
            }));
        }
        editor.send(reply);
        let write = &editor.writes[&id];
        assert_eq!(write.expected, Some(2));
        assert_eq!(
            write.draft.as_ref().map(|draft| &draft.prompt),
            Some(&expected)
        );
        assert_eq!(editor.shown.expect("merged").text, expected.text);
    }
}
