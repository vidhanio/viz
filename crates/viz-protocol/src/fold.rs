//! Incremental folding of committed entries into stable transcript rows.

use std::collections::HashMap;

use crate::{Body, Entry, EntryData, EntryId, ToolCall, TranscriptEntry};

/// One displayed entry. A tool update replaces the payload of its original
/// entry, while the newest entry ID identifies the payload for hydration.
#[derive(Debug, Clone)]
pub struct FoldedEntry {
    pub entry: Entry,
    pub payload: EntryId,
}

impl FoldedEntry {
    /// Applies a complete tool replacement to its original row.
    pub fn update_tool(
        &mut self,
        target: EntryId,
        payload: EntryId,
        full: Option<u64>,
        record: &ToolCall,
    ) -> bool {
        if self.entry.id != target {
            return false;
        }
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(current),
            ..
        }) = &mut self.entry.data
        else {
            return false;
        };
        (**current).clone_from(record);
        self.entry.full = full;
        self.payload = payload;
        true
    }
}

/// Ordered committed transcript with its tool and turn indexes.
#[derive(Debug, Clone, Default)]
pub struct TranscriptFold {
    entries: Vec<FoldedEntry>,
    tools: HashMap<EntryId, usize>,
    turns: Vec<usize>,
}

impl TranscriptFold {
    #[must_use]
    pub fn entries(&self) -> &[FoldedEntry] {
        &self.entries
    }

    /// Unwraps the folded rows for a consumer that owns the transcript.
    pub fn into_entries(self) -> impl Iterator<Item = Entry> {
        self.entries.into_iter().map(|row| row.entry)
    }

    /// Index of the first entry of each turn. The oldest loaded page can
    /// start inside a turn.
    #[must_use]
    pub fn turns(&self) -> &[usize] {
        &self.turns
    }

    /// Folds a batch in commit order. An update whose original is outside the
    /// loaded window retains its identity until an older page is loaded.
    pub fn extend(&mut self, entries: impl IntoIterator<Item = Entry>) {
        for entry in entries {
            if let EntryData::ToolUpdate {
                entry: target,
                record,
            } = &entry.data
                && let Some(&index) = self.tools.get(target)
                && self.entries[index].update_tool(*target, entry.id, entry.full, record)
            {
                continue;
            }
            let index = self.entries.len();
            if matches!(
                entry.data,
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Tool(_),
                    ..
                })
            ) {
                self.tools.insert(entry.id, index);
            }
            if index == 0 || entry.data.starts_turn() {
                self.turns.push(index);
            }
            self.entries.push(FoldedEntry {
                payload: entry.id,
                entry,
            });
        }
    }
}

impl EntryData {
    /// Whether this entry data begins a durable turn.
    #[must_use]
    pub const fn starts_turn(&self) -> bool {
        matches!(
            self,
            Self::Prompt { .. } | Self::Continued | Self::Resumed | Self::TaskResult { .. }
        )
    }
}

/// A prompt, continuation, or delegated result begins a durable turn.
///
/// Prefer [`EntryData::starts_turn`]; this free function remains for callers
/// outside the protocol crate.
#[must_use]
pub const fn starts_turn(data: &EntryData) -> bool {
    data.starts_turn()
}
