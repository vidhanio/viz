//! Lossless conversion between atomic editor pills and canonical prompt links.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use viz_protocol::{IdempotencyKey, Prompt, PromptRef};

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
    id: RefId,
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
