//! What a turn produced: the entries a caller stores and renders.
//!
//! Every [`TranscriptEntry`] has a key that stays the same from its first live
//! appearance to its commit, so a client can animate and diff it. Keys are
//! `<turn>:<n>`, where `n` counts up in the order things started. A long tool
//! call can be committed after text that started later;
//! [`TranscriptEntry::order`] recovers the start order.

use serde::{Deserialize, Serialize};

use crate::{EntryId, PlanEntry, ToolCall};

/// One part of a turn's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    /// Stable identity, shared by the live and the committed entry.
    pub key: String,
    /// Where the entry started relative to the others of its turn.
    pub order: u64,
    pub body: Body,
}

/// The content of an [`TranscriptEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    /// Agent prose.
    Text(Segment),
    /// Agent thinking.
    Thought(Segment),
    /// A non-text block the agent sent as part of a message or a thought.
    Media(Box<Media>),
    Tool(Box<ToolCall>),
    Plan(Plan),
    /// The harness summarized the conversation to free its context.
    Compaction(Compaction),
    /// An inter-session message sent to or received from another session.
    SessionMessage(SessionMessageRecord),
}

/// An inter-session message observed in a thread's transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessageRecord {
    /// Transcript-local message ID reported by the harness.
    pub id: String,
    /// Sending session ID, when reported.
    pub sender_session_id: Option<String>,
    /// Receiving session ID, when reported.
    pub recipient_session_id: Option<String>,
    /// Accumulated text content of the message.
    pub text: String,
}

/// A context compaction, live while it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    /// The harness's id, unique within the session.
    pub id: String,
    pub status: CompactionStatus,
    /// What the harness kept, for the user to read.
    pub summary: String,
    /// The newest thread entry the summary stands for, when the server knows
    /// it: the prompt of the turn the session compacted in. Only a completed
    /// compaction that knows it cuts history short for a handoff seed;
    /// entries after it, and every entry when it is unknown, are kept.
    pub covered_through: Option<EntryId>,
    pub error: Option<String>,
    /// Context tokens used before compaction, when reported.
    pub tokens_before: Option<u64>,
    /// Context tokens used after compaction, when reported.
    pub tokens_after: Option<u64>,
    /// Unix milliseconds of the first and last report.
    pub started_at: i64,
    pub ended_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// A run of streamed text. Long messages are committed as several segments, so
/// little is lost when the server stops mid-turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub text: String,
    /// Key of the message's first segment. Adjacent segments of one message
    /// are one text, without a separator.
    pub message: String,
    /// Unix milliseconds of the first and last observed chunk.
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

/// On-disk content-addressed media payload extracted at server ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBlob {
    /// The stored blob, readable via `blob.read`.
    pub id: crate::BlobDigest,
    /// Media MIME type.
    pub mime: String,
    /// Decoded byte length stored on disk.
    pub size: u64,
}

/// An image, audio clip, or resource in the agent's own output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Media {
    pub block: ContentBlock,
    /// Content-addressed blob reference when inline binary bytes were extracted
    /// to disk at ingestion.
    pub blob: Option<MediaBlob>,
    pub source: TextKind,
    /// Unix milliseconds when the block was observed.
    pub at: i64,
}

/// Whether streamed content is prose or thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextKind {
    Text,
    Thought,
}

/// A plan as it stood at one moment; each change is a new entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// The harness's plan id, when it keeps several plans.
    pub id: Option<String>,
    /// Unix milliseconds when observed, when known.
    pub at: Option<i64>,
    pub content: PlanContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanContent {
    Items {
        entries: Vec<PlanEntry>,
    },
    Markdown {
        text: String,
        path: Option<String>,
    },
    /// The harness removed the plan identified by [`Plan::id`].
    Removed,
}

/// The running turn's uncommitted entries, in start order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTurn {
    /// The caller's identity for the turn, the prefix of its entry keys.
    pub turn: String,
    pub entries: Vec<TranscriptEntry>,
}

/// One ACP content block, including the payload, annotations and extension
/// fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentBlock {
    pub kind: ContentKind,
    /// The original block with its ACP field names.
    pub payload: crate::JsonValue,
}

/// The content types clients can use to render a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Text,
    Image,
    Audio,
    ResourceLink,
    Resource,
    Other,
}

/// Incremental suffix appended to an existing live [`Body::Text`] or
/// [`Body::Thought`] segment so streaming tokens send only new bytes rather
/// than resending the accumulated prose string on every chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTextAppend {
    /// Key of the existing live [`TranscriptEntry`] to append to.
    pub key: String,
    /// Newly appended UTF-8 suffix.
    pub text: String,
    /// Updated Unix millisecond timestamp of the last observed chunk, if
    /// present.
    pub ended_at: Option<i64>,
}

/// Changes to a previously delivered live snapshot.
///
/// Entries in [`Self::upsert`] replace values with matching keys,
/// [`Self::append`] extends existing live text/thought segments in place, and
/// [`Self::remove`] drops keys. A changed turn discards the previous tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveDelta {
    pub turn: Option<String>,
    pub upsert: Vec<TranscriptEntry>,
    pub append: Vec<LiveTextAppend>,
    pub remove: Vec<String>,
}

impl LiveDelta {
    /// Compare bounded snapshots of two successive views of a thread.
    #[must_use]
    pub fn between(prior: Option<&LiveTurn>, next: Option<&LiveTurn>) -> Self {
        let Some(next) = next else {
            return Self {
                turn: None,
                upsert: Vec::new(),
                append: Vec::new(),
                remove: Vec::new(),
            };
        };
        let prior = prior.filter(|prior| prior.turn == next.turn);
        let previous = prior
            .into_iter()
            .flat_map(|prior| &prior.entries)
            .map(|entry| (entry.key.as_str(), entry))
            .collect::<std::collections::HashMap<_, _>>();
        let next_keys = next
            .entries
            .iter()
            .map(|entry| entry.key.as_str())
            .collect::<std::collections::HashSet<_>>();
        let mut upsert = Vec::new();
        let mut append = Vec::new();
        for entry in &next.entries {
            match previous.get(entry.key.as_str()).copied() {
                Some(prev) if prev == entry => {}
                Some(prev) => {
                    if let Some(patch) = prev.live_text_append_to(entry) {
                        append.push(patch);
                    } else {
                        upsert.push(entry.clone());
                    }
                }
                None => upsert.push(entry.clone()),
            }
        }
        Self {
            turn: Some(next.turn.clone()),
            upsert,
            append,
            remove: prior
                .into_iter()
                .flat_map(|prior| &prior.entries)
                .filter(|entry| !next_keys.contains(entry.key.as_str()))
                .map(|entry| entry.key.clone())
                .collect(),
        }
    }

    /// Apply to the client's live snapshot after applying preceding changes.
    pub fn apply(self, live: &mut Option<LiveTurn>) {
        let Some(turn) = self.turn else {
            *live = None;
            return;
        };
        let mut entries = live
            .take()
            .filter(|prior| prior.turn == turn)
            .map_or_default(|prior| prior.entries);
        let replacing: std::collections::HashSet<_> =
            self.upsert.iter().map(|entry| entry.key.as_str()).collect();
        let removing: std::collections::HashSet<_> =
            self.remove.iter().map(String::as_str).collect();
        entries.retain(|entry| {
            !replacing.contains(entry.key.as_str()) && !removing.contains(entry.key.as_str())
        });
        for patch in self.append {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.key == patch.key)
                && let Body::Text(seg) | Body::Thought(seg) = &mut entry.body
            {
                seg.text.push_str(&patch.text);
                if patch.ended_at.is_some() {
                    seg.ended_at = patch.ended_at;
                }
            }
        }
        entries.extend(self.upsert);
        entries.sort_unstable_by_key(|entry| entry.order);
        *live = Some(LiveTurn { turn, entries });
    }
}

impl TranscriptEntry {
    /// The suffix `next` appends to this entry when both are successive
    /// snapshots of the same live text or thought message.
    fn live_text_append_to(&self, next: &Self) -> Option<LiveTextAppend> {
        if self.order != next.order {
            return None;
        }
        let ((Body::Text(prev), Body::Text(curr)) | (Body::Thought(prev), Body::Thought(curr))) =
            (&self.body, &next.body)
        else {
            return None;
        };
        if prev.message != curr.message || prev.started_at != curr.started_at {
            return None;
        }
        let suffix = curr.text.strip_prefix(&prev.text)?;
        Some(LiveTextAppend {
            key: next.key.clone(),
            text: suffix.to_owned(),
            ended_at: curr.ended_at,
        })
    }
}
