//! Decides when a thread's entries are final enough to write to scrollback.
//!
//! The TUI renders inline: finished output goes into the terminal's own
//! scrollback, where it can no longer change, and only the unfinished tail is
//! redrawn below it. An entry is written once nothing can still change it or
//! appear before it: committed text is final, but a tool call waits until it
//! settles, and anything committed after an unsettled entry waits behind it.
//! A turn's end entry writes everything before it.

use std::collections::{HashMap, HashSet};

use viz_client::protocol::{
    Body, CompactionStatus, Entry, EntryData, EntryId, LiveDelta, LiveTurn, TranscriptEntry,
};

/// Committed entries not yet written, and the running turn's live tail.
#[derive(Debug, Default)]
pub struct Transcript {
    /// The newest entry written to scrollback. Entries are ordered by id, so a
    /// fresh baseline skips everything at or before it.
    written: Option<EntryId>,
    /// Committed entries waiting to be written, in commit order.
    pending: Vec<Entry>,
    /// Keys of committed transcript entries, to hide their live previews.
    committed: HashSet<String>,
    /// For a pending tool updated since it was committed, the update holding
    /// its latest record: the row to read for its full content.
    payloads: HashMap<EntryId, EntryId>,
    live: Option<LiveTurn>,
}

/// An entry ready for scrollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub entry: Entry,
    /// The stored row with the entry's full content: the entry itself, or a
    /// tool's latest update.
    pub payload: EntryId,
}

/// One row of the unfinished tail.
#[derive(Debug, Clone, Copy)]
pub enum Tail<'a> {
    Committed(&'a Entry),
    Live(&'a TranscriptEntry),
}

impl Transcript {
    /// Starts over for another thread.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Accepts a watch baseline, skipping entries already written. Used for
    /// the first snapshot and for every resync after a gap.
    pub fn baseline(&mut self, entries: Vec<Entry>, live: Option<LiveTurn>) {
        self.pending.clear();
        self.committed.clear();
        self.payloads.clear();
        let written = self.written;
        self.append(
            entries
                .into_iter()
                .filter(|entry| written.is_none_or(|written| entry.id > written)),
        );
        self.live = live;
    }

    /// Accepts newly committed entries.
    pub fn append(&mut self, entries: impl IntoIterator<Item = Entry>) {
        for entry in entries {
            if let EntryData::ToolUpdate {
                entry: target,
                record,
            } = &entry.data
            {
                // An update to a tool already in scrollback is dropped: the
                // tool was written once it settled, and history is final.
                if let Some(pending) = self
                    .pending
                    .iter_mut()
                    .find(|pending| pending.id == *target)
                    && let EntryData::Transcript(TranscriptEntry {
                        body: Body::Tool(tool),
                        ..
                    }) = &mut pending.data
                {
                    (**tool).clone_from(record);
                    pending.full = entry.full;
                    self.payloads.insert(*target, entry.id);
                }
                continue;
            }
            if let EntryData::Transcript(transcript) = &entry.data {
                self.committed.insert(transcript.key.clone());
            }
            self.pending.push(entry);
        }
    }

    /// Accepts a change to the live tail.
    pub fn live(&mut self, delta: LiveDelta) {
        delta.apply(&mut self.live);
        if self.live.is_none() {
            self.committed.clear();
        }
    }

    /// Removes and returns the entries that are ready for scrollback.
    pub fn drain_ready(&mut self) -> Vec<Ready> {
        let blocker = self.live_blocker();
        let forced = self
            .pending
            .iter()
            .rposition(|entry| matches!(entry.data, EntryData::Run(_)))
            .map_or(0, |index| index + 1);
        let mut ready = forced;
        while ready < self.pending.len() && is_final(&self.pending[ready], blocker.as_ref()) {
            ready += 1;
        }
        let drained: Vec<Entry> = self.pending.drain(..ready).collect();
        if let Some(last) = drained.last() {
            self.written = Some(last.id);
        }
        drained
            .into_iter()
            .map(|entry| Ready {
                payload: self.payloads.remove(&entry.id).unwrap_or(entry.id),
                entry,
            })
            .collect()
    }

    /// The unfinished tail: unwritten committed entries, then the live
    /// entries that have not been committed, in start order.
    pub fn tail(&self) -> Vec<Tail<'_>> {
        let mut tail: Vec<Tail<'_>> = self.pending.iter().map(Tail::Committed).collect();
        let mut live: Vec<&TranscriptEntry> = self
            .live
            .iter()
            .flat_map(|live| &live.entries)
            .filter(|entry| !self.committed.contains(&entry.key))
            .collect();
        live.sort_by_key(|entry| entry.order);
        tail.extend(live.into_iter().map(Tail::Live));
        tail
    }

    /// The running tool calls and whether any text is streaming, for status.
    pub fn running_tool(&self) -> Option<&str> {
        self.tail().into_iter().rev().find_map(|row| {
            let entry = match row {
                Tail::Committed(Entry {
                    data: EntryData::Transcript(entry),
                    ..
                })
                | Tail::Live(entry) => entry,
                Tail::Committed(_) => return None,
            };
            match &entry.body {
                Body::Tool(tool) if !tool.status.is_settled() => Some(tool.title.as_str()),
                _ => None,
            }
        })
    }

    /// The start order of the earliest live entry not yet committed: the
    /// running turn's committed entries that started after it wait for it,
    /// so scrollback keeps start order.
    fn live_blocker(&self) -> Option<(String, u64)> {
        let live = self.live.as_ref()?;
        live.entries
            .iter()
            .filter(|entry| !self.committed.contains(&entry.key))
            .map(|entry| entry.order)
            .min()
            .map(|order| (live.turn.clone(), order))
    }
}

/// Whether nothing can still change `entry` or start before it.
fn is_final(entry: &Entry, blocker: Option<&(String, u64)>) -> bool {
    let EntryData::Transcript(transcript) = &entry.data else {
        return true;
    };
    let waiting = blocker.is_some_and(|(turn, order)| {
        transcript.order > *order
            && transcript
                .key
                .strip_prefix(turn.as_str())
                .is_some_and(|rest| rest.starts_with(':'))
    });
    !waiting
        && match &transcript.body {
            Body::Tool(tool) => tool.status.is_settled(),
            Body::Compaction(compaction) => compaction.status != CompactionStatus::InProgress,
            Body::Text(_) | Body::Thought(_) | Body::Media(_) | Body::Plan(_) => true,
        }
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        Prompt, RunEnd, Segment, ToolCall, ToolCallStatus, ToolPayload, TranscriptEntry,
    };

    use super::*;

    fn id(n: u128) -> EntryId {
        EntryId::from_u128(n)
    }

    fn entry(n: u128, data: EntryData) -> Entry {
        Entry {
            id: id(n),
            full: None,
            data,
        }
    }

    fn text(key: &str, order: u64, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Text(Segment {
                text: text.into(),
                message: key.into(),
                started_at: None,
                ended_at: None,
            }),
        }
    }

    fn tool(key: &str, order: u64, status: ToolCallStatus) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Tool(Box::new(ToolCall {
                payload: ToolPayload::Other { summary: None },
                id: key.into(),
                title: "tool".into(),
                name: None,
                kind: None,
                status,
                locations: Vec::new(),
                arguments: None,
                display_output: None,
                task_id: None,
                raw_input: None,
                raw_output: None,
                content: Vec::new(),
                terminals: Vec::new(),
                parent: None,
                started_at: None,
                ended_at: None,
                exit: None,
                viz: None,
                review: None,
                meta: None,
            })),
        }
    }

    fn ids(ready: &[Ready]) -> Vec<EntryId> {
        ready.iter().map(|ready| ready.entry.id).collect()
    }

    #[test]
    fn unsettled_tools_hold_back_later_entries() {
        let mut transcript = Transcript::default();
        transcript.append([
            entry(
                1,
                EntryData::Prompt {
                    prompt: Prompt::new("hi"),
                },
            ),
            entry(
                2,
                EntryData::Transcript(tool("t:0", 0, ToolCallStatus::InProgress)),
            ),
            entry(3, EntryData::Transcript(text("t:1", 1, "after"))),
        ]);
        assert_eq!(ids(&transcript.drain_ready()), [id(1)]);
        assert_eq!(transcript.tail().len(), 2);

        transcript.append([entry(
            4,
            EntryData::ToolUpdate {
                entry: id(2),
                record: match tool("t:0", 0, ToolCallStatus::Completed).body {
                    Body::Tool(tool) => tool,
                    _ => unreachable!(),
                },
            },
        )]);
        let ready = transcript.drain_ready();
        assert_eq!(ids(&ready), [id(2), id(3)]);
        // The update holds the tool's latest full record.
        assert_eq!(ready[0].payload, id(4));
        assert_eq!(ready[1].payload, id(3));
        assert!(transcript.tail().is_empty());
    }

    #[test]
    fn committed_entries_wait_for_earlier_live_entries() {
        let mut transcript = Transcript::default();
        transcript.live(LiveDelta {
            turn: Some("t".into()),
            upsert: vec![
                tool("t:0", 0, ToolCallStatus::InProgress),
                text("t:1", 1, "later"),
            ],
            append: Vec::new(),
            remove: Vec::new(),
        });
        transcript.append([entry(1, EntryData::Transcript(text("t:1", 1, "later")))]);
        assert_eq!(transcript.drain_ready(), Vec::<Ready>::new());
        // The committed text hides its live preview.
        assert_eq!(transcript.tail().len(), 2);

        transcript.live(LiveDelta {
            turn: Some("t".into()),
            upsert: Vec::new(),
            append: Vec::new(),
            remove: vec!["t:1".into()],
        });
        transcript.append([entry(
            2,
            EntryData::Transcript(tool("t:0", 0, ToolCallStatus::Completed)),
        )]);
        transcript.live(LiveDelta {
            turn: Some("t".into()),
            upsert: Vec::new(),
            append: Vec::new(),
            remove: vec!["t:0".into()],
        });
        assert_eq!(ids(&transcript.drain_ready()), [id(1), id(2)]);
    }

    #[test]
    fn turn_end_writes_everything() {
        let mut transcript = Transcript::default();
        transcript.append([
            entry(
                1,
                EntryData::Transcript(tool("t:0", 0, ToolCallStatus::InProgress)),
            ),
            entry(
                2,
                EntryData::Run(RunEnd {
                    stop_reason: None,
                    error: None,
                    answer: None,
                    usage: None,
                }),
            ),
        ]);
        assert_eq!(ids(&transcript.drain_ready()), [id(1), id(2)]);
    }

    #[test]
    fn baselines_skip_written_entries() {
        let mut transcript = Transcript::default();
        let first = entry(1, EntryData::Transcript(text("t:0", 0, "a")));
        let second = entry(2, EntryData::Transcript(text("t:1", 1, "b")));
        transcript.baseline(vec![first.clone()], None);
        assert_eq!(ids(&transcript.drain_ready()), [id(1)]);
        transcript.baseline(vec![first, second], None);
        assert_eq!(ids(&transcript.drain_ready()), [id(2)]);
    }
}
