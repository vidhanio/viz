//! Ephemeral streaming overlay for open threads.

use std::collections::BTreeMap;

use viz_protocol::{DeltaKind, EntryId};

/// Ephemeral streaming text for one entry, split by delta kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayEntry {
    text: String,
    thought: String,
    tool_output: String,
}

impl OverlayEntry {
    /// Streaming text for `kind`.
    #[must_use]
    pub fn text(&self, kind: DeltaKind) -> &str {
        match kind {
            DeltaKind::Text => &self.text,
            DeltaKind::Thought => &self.thought,
            DeltaKind::ToolOutput => &self.tool_output,
        }
    }

    fn append(&mut self, kind: DeltaKind, chunk: &str) {
        match kind {
            DeltaKind::Text => self.text.push_str(chunk),
            DeltaKind::Thought => self.thought.push_str(chunk),
            DeltaKind::ToolOutput => self.tool_output.push_str(chunk),
        }
    }
}

/// Live `StreamDelta` overlay for one open thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamOverlay {
    entries: BTreeMap<EntryId, OverlayEntry>,
}

impl StreamOverlay {
    /// Appends `chunk` to the live text for `(entry_id, kind)`.
    pub fn push(&mut self, entry_id: EntryId, kind: DeltaKind, chunk: &str) {
        self.entries
            .entry(entry_id)
            .or_default()
            .append(kind, chunk);
    }

    /// Removes all streaming text for `entry_id`; returns whether any existed.
    pub fn clear_entry(&mut self, entry_id: &EntryId) -> bool {
        self.entries.remove(entry_id).is_some()
    }

    /// Removes every streaming entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Streaming text for `entry_id`, if any.
    #[must_use]
    pub fn get(&self, entry_id: &EntryId) -> Option<&OverlayEntry> {
        self.entries.get(entry_id)
    }

    /// Iterates over streaming entries in entry-id order.
    pub fn iter(&self) -> impl Iterator<Item = (&EntryId, &OverlayEntry)> {
        self.entries.iter()
    }

    /// Whether no streaming chunks are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
