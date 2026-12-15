//! Pure transcript read model shared by viz clients: user prompts,
//! coalesced assistant prose and reasoning, rich tool records, deduplicated
//! plans and compactions, media, and run ends.

mod fold;
pub mod present;
mod seed;
mod tool;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

pub use seed::{Seed, SeedBuilder};
use viz_protocol::{
    Compaction, Entry, EntryId, Exit, FileTarget, Media, Plan, Prompt, RunEnd, SearchMatch,
    Segment, SessionMessageRecord, StopReason, Terminal, TextKind, ThreadId, ToolCall, ToolPayload,
};

use crate::present::ToolAction;

static NEXT_TRANSCRIPT_ID: AtomicU64 = AtomicU64::new(1);

fn next_transcript_id() -> u64 {
    NEXT_TRANSCRIPT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Metadata paired 1:1 with each live item in [`Transcript::acp_partial`] so
/// streaming [`viz_protocol::LiveDelta`] patches update only the changed entry
/// in place without rebuilding the live tail.
#[derive(Debug, Clone)]
pub(crate) struct LiveEntryMeta {
    pub(crate) wire_key: String,
    pub(crate) order: u64,
    pub(crate) committed_prefix_len: usize,
}

/// Terminal-output fields a live tool snapshot contributes to a committed
/// tool row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolProgress {
    pub(crate) terminals: Vec<Terminal>,
    pub(crate) exit: Option<Exit>,
    pub(crate) display_output: Option<String>,
}

/// Live terminal progress layered over a committed open tool's stored row.
#[derive(Debug, Clone)]
pub(crate) struct LiveToolOverlay {
    pub(crate) wire_key: String,
    pub(crate) base: ToolProgress,
    pub(crate) live: ToolProgress,
}

/// Tracks whether newly appended entries can still belong to a leading
/// incomplete turn at the start of the oldest loaded page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LeadingPrefix {
    /// No committed entries have been folded yet.
    #[default]
    Empty,
    /// The oldest entry began mid-turn and no turn-start entry has arrived yet.
    MidTurn,
    /// A turn boundary has been observed; no subsequent entry belongs to
    /// `leading_raw`.
    TurnSeen,
}

/// A thread's folded transcript window and reconciled live uncommitted ACP
/// tail.
///
/// Adjacent `Body::Text` and `Body::Thought` segments belonging to the same
/// streamed message are coalesced without a separator (both among committed
/// entries and across the committed/live boundary), in-place revisions of
/// prose and tools update their rows, repeated `Plan` and `Compaction`
/// revisions update in place, and older pages splice cleanly across mid-turn
/// boundaries.
#[expect(
    clippy::partial_pub_fields,
    reason = "render caches read the public revision counters and item list while fold bookkeeping stays crate-private"
)]
#[derive(Debug, Clone)]
pub struct Transcript {
    /// Unique monotonic identity for this transcript instance, ensuring
    /// replacing a detached history window always triggers a full row rebuild.
    pub instance: u64,
    /// Monotonic revision bumped when committed history is reset, prepended, or
    /// mutated in place (hydration, in-place prose/tool/plan/compaction
    /// revisions), requiring committed prefix rows to re-index.
    pub committed_full_rev: u64,
    /// Monotonic revision bumped when committed entries are appended strictly
    /// at the tail, allowing already-settled prefix turns to stay untouched.
    pub committed_append_rev: u64,
    /// Monotonic revision bumped when the live uncommitted ACP tail changes.
    pub live_rev: u64,
    /// Committed timeline items in transcript order.
    pub items: Vec<TimelineItem>,
    /// Per-item monotonic revision aligned 1:1 with [`Self::items`], bumped
    /// whenever that slot is created or mutated in place.
    pub(crate) item_revs: Vec<u64>,
    /// Next per-item revision number to assign.
    pub(crate) next_item_rev: u64,
    /// Exclusive cursor for the next page of older entries.
    pub before: Option<EntryId>,
    /// Committed entry ids already folded into this transcript, making
    /// reconnect resync baselines idempotent without discarding hydrated data.
    pub(crate) seen_entries: HashSet<EntryId>,
    pub(crate) revisions: HashMap<EntryId, u64>,
    pub(crate) older_upserts: HashMap<EntryId, Entry>,
    /// Highest commit sequence folded into [`Self::items`].
    pub(crate) last_seq: Option<u64>,
    /// Multiple entries can share one row, including the final prose and run
    /// end.
    pub(crate) reactions: HashMap<String, BTreeMap<EntryId, Vec<viz_protocol::EntryReaction>>>,
    pub(crate) message_rows: BTreeMap<EntryId, String>,
    /// O(1) index from committed [`EntryId`] to its slot in [`Self::items`],
    /// eliminating linear scans on revisions and content-plane hydration.
    pub(crate) entry_indices: HashMap<EntryId, usize>,
    /// The contributing segments of each coalesced committed text row, keyed
    /// by the row's item key. A revision replaces only its own segment.
    pub(crate) text_segments: HashMap<String, Vec<TextSegment>>,
    /// Committed tool calls in the active turn (`acp_start..`), mapped to
    /// their entry ids for O(1) deduplication and live terminal overlays.
    pub(crate) committed_turn_tools: HashMap<String, EntryId>,
    /// Terminal progress observed from live snapshots for open committed
    /// tools, kept separate from each row's committed terminals.
    pub(crate) live_tool_overlays: HashMap<EntryId, LiveToolOverlay>,
    pub(crate) plan: Option<(Option<String>, usize)>,
    pub(crate) ended_run: bool,
    pub(crate) acp_turn: Option<String>,
    /// Index in [`Self::items`] where the active run began (not reset by
    /// steered user prompts so unfinished pre-steer tools still settle on
    /// `RunEnd`).
    pub(crate) run_start: usize,
    /// Index in [`Self::items`] where the current turn's prose/live boundary
    /// began.
    pub acp_start: usize,
    pub(crate) acp_text_index: Option<usize>,
    /// Active turn id for [`Self::acp_partial`].
    pub(crate) live_turn: Option<String>,
    /// Per-entry wire metadata aligned 1:1 with [`Self::acp_partial`].
    pub(crate) live_meta: Vec<LiveEntryMeta>,
    /// Live streaming text and unfinished tool calls for the active run.
    pub acp_partial: Vec<TimelineItem>,
    /// Raw entries belonging to a leading incomplete turn ONLY when the oldest
    /// loaded page did not begin on a turn boundary (empty for normal
    /// turn-aligned pages).
    pub(crate) leading_raw: Vec<Entry>,
    /// Number of items at the start of [`Self::items`] produced by
    /// [`Self::leading_raw`].
    pub(crate) leading_item_count: usize,
    /// Leading-turn boundary state machine.
    pub(crate) leading_prefix: LeadingPrefix,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            instance: next_transcript_id(),
            committed_full_rev: 0,
            committed_append_rev: 0,
            live_rev: 0,
            items: Vec::new(),
            item_revs: Vec::new(),
            next_item_rev: 1,
            before: None,
            seen_entries: HashSet::new(),
            revisions: HashMap::new(),
            older_upserts: HashMap::new(),
            last_seq: None,
            reactions: HashMap::new(),
            message_rows: BTreeMap::new(),
            entry_indices: HashMap::new(),
            text_segments: HashMap::new(),
            committed_turn_tools: HashMap::new(),
            live_tool_overlays: HashMap::new(),
            plan: None,
            ended_run: false,
            acp_turn: None,
            run_start: 0,
            acp_start: 0,
            acp_text_index: None,
            live_turn: None,
            live_meta: Vec::new(),
            acp_partial: Vec::new(),
            leading_raw: Vec::new(),
            leading_item_count: 0,
            leading_prefix: LeadingPrefix::Empty,
        }
    }
}

pub use viz_protocol::RunFailureReason as FailureReason;

/// One folded transcript row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    /// Something the user wrote.
    User(User),
    /// Assistant prose, Markdown.
    Text {
        /// Stable element key.
        key: String,
        /// Key of the first segment in this streamed message, for coalescing.
        message: String,
        /// The Markdown source.
        text: String,
        /// Unix ms of first chunk, when reported.
        started_at: Option<i64>,
        /// Unix ms of last chunk, when reported.
        ended_at: Option<i64>,
    },
    /// The assistant's reasoning.
    Thinking {
        /// Stable element key.
        key: String,
        /// Key of the first segment in this streamed message, for coalescing.
        message: String,
        /// The reasoning text (empty when redacted).
        text: String,
        /// Unix ms of first chunk, when reported.
        started_at: Option<i64>,
        /// Unix ms of last chunk, when reported.
        ended_at: Option<i64>,
    },
    /// A tool call and, once settled, its result.
    Tool(Box<ToolRow>),
    /// A structured checklist or markdown plan reported by the harness.
    Plan(PlanRow),
    /// Context compaction notice reported by the harness.
    Compaction(CompactionRow),
    /// Non-text media or embedded resource emitted by the agent.
    Media(MediaRow),
    /// An inter-session message sent to or received from another session.
    SessionMessage(SessionMessageRow),
    /// The agent picked up work after its turn ended: on its own, or because
    /// the user asked it to continue.
    Continued {
        /// Stable element key.
        key: String,
        /// The user asked for it (`EntryData::Resumed`).
        resumed: bool,
    },
    /// A non-default ACP stop reason shown in the activity timeline.
    TurnStatus {
        /// Stable element key.
        key: String,
        /// Typed wire stop reason.
        stop_reason: StopReason,
        /// Human-readable stop reason.
        text: String,
    },
    /// A delegated task's outcome, delivered back to the thread that
    /// delegated it.
    TaskResult(TaskResultRow),
    /// An assistant reply that ended with an error.
    Notice {
        /// Stable element key.
        key: String,
        /// The classified failure, when the server recorded one.
        failure: Option<viz_protocol::RunFailure>,
        /// Why the reply ended with an error.
        text: String,
    },
    /// A settled run boundary carrying copyable reply text and usage telemetry.
    TurnEnd(RunSummaryRow),
}

impl TimelineItem {
    /// Stable element key for this timeline row.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::User(user) => &user.key,
            Self::Tool(tool) => &tool.key,
            Self::Plan(plan) => &plan.key,
            Self::Compaction(notice) => &notice.key,
            Self::Media(media) => &media.key,
            Self::SessionMessage(message) => &message.key,
            Self::TaskResult(result) => &result.key,
            Self::TurnEnd(end) => &end.key,
            Self::Text { key, .. }
            | Self::Thinking { key, .. }
            | Self::Continued { key, .. }
            | Self::TurnStatus { key, .. }
            | Self::Notice { key, .. } => key,
        }
    }

    /// Returns `(entry_id, full_bytes)` when this item's wire projection was
    /// trimmed and can be hydrated over the content plane.
    #[must_use]
    pub const fn partial_entry(&self) -> Option<(EntryId, u64)> {
        let provenance = match self {
            Self::User(user) => user.provenance,
            Self::Tool(tool) => tool.provenance,
            Self::Plan(plan) => plan.provenance,
            Self::Compaction(notice) => notice.provenance,
            Self::SessionMessage(message) => message.provenance,
            Self::TaskResult(result) => result.provenance,
            Self::Text { .. }
            | Self::Thinking { .. }
            | Self::Media(_)
            | Self::Continued { .. }
            | Self::TurnStatus { .. }
            | Self::Notice { .. }
            | Self::TurnEnd(_) => return None,
        };
        provenance.partial_entry()
    }

    pub(crate) fn from_segment(key: String, segment: Segment, kind: TextKind) -> Self {
        match kind {
            TextKind::Text => Self::Text {
                key,
                message: segment.message,
                text: segment.text,
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            },
            TextKind::Thought => Self::Thinking {
                key,
                message: segment.message,
                text: segment.text,
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            },
        }
    }

    /// The mutable text fields of this item when it has `kind`.
    pub(crate) const fn text_parts_mut(&mut self, kind: TextKind) -> Option<TextParts<'_>> {
        match (kind, self) {
            (
                TextKind::Text,
                Self::Text {
                    key,
                    message,
                    text,
                    started_at,
                    ended_at,
                },
            )
            | (
                TextKind::Thought,
                Self::Thinking {
                    key,
                    message,
                    text,
                    started_at,
                    ended_at,
                },
            ) => Some(TextParts {
                key,
                message,
                text,
                started_at,
                ended_at,
            }),
            _ => None,
        }
    }
}

/// One segment of a coalesced committed text row.
#[derive(Debug, Clone)]
pub(crate) struct TextSegment {
    pub(crate) entry: EntryId,
    pub(crate) range: Range<usize>,
}

/// Mutable fields of a committed prose or thinking row.
pub(crate) struct TextParts<'a> {
    pub(crate) key: &'a mut String,
    pub(crate) message: &'a mut String,
    pub(crate) text: &'a mut String,
    pub(crate) started_at: &'a mut Option<i64>,
    pub(crate) ended_at: &'a mut Option<i64>,
}

/// Source of a timeline payload. A trimmed payload always has a stored entry to
/// fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryProvenance {
    /// Payload from the live timeline.
    Live,
    /// Payload from a committed entry.
    Stored {
        id: EntryId,
        /// Full size in bytes while the payload is trimmed.
        full_bytes: Option<u64>,
    },
}

impl EntryProvenance {
    pub(crate) const fn stored(id: EntryId, full_bytes: Option<u64>) -> Self {
        Self::Stored { id, full_bytes }
    }

    /// Returns the entry to fetch and its size when the payload is trimmed.
    #[must_use]
    pub const fn partial_entry(self) -> Option<(EntryId, u64)> {
        match self {
            Self::Stored {
                id,
                full_bytes: Some(size),
            } => Some((id, size)),
            Self::Live
            | Self::Stored {
                full_bytes: None, ..
            } => None,
        }
    }
}

/// Something the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// Stable element key.
    pub key: String,
    pub provenance: EntryProvenance,
    pub prompt: Prompt,
    /// What sent it.
    pub cause: viz_protocol::PromptCause,
    /// Whether this prompt arrived while a prior run was active (steer).
    pub steered: bool,
}

/// A protocol payload with one stable timeline key and its hydration source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRow<T> {
    pub key: String,
    pub provenance: EntryProvenance,
    pub data: T,
}

impl<T> std::ops::Deref for EntryRow<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.data
    }
}

pub type PlanRow = EntryRow<Plan>;
pub type CompactionRow = EntryRow<Compaction>;
pub type MediaRow = EntryRow<Media>;
pub type SessionMessageRow = EntryRow<SessionMessageRecord>;

impl<T: Clone> EntryRow<T> {
    pub(crate) fn from_wire(key: String, provenance: EntryProvenance, data: &T) -> Self {
        Self {
            key,
            provenance,
            data: data.clone(),
        }
    }
}

impl EntryRow<Compaction> {
    /// Applies a newer committed revision of the same compaction in place.
    pub(crate) fn absorb_compaction(&mut self, newer: Self) {
        let Compaction {
            status,
            summary,
            covered_through,
            error,
            tokens_before,
            tokens_after,
            started_at,
            ended_at,
            ..
        } = newer.data;
        self.provenance = newer.provenance;
        self.data.status = status;
        self.data.summary = summary;
        self.data.covered_through = covered_through.or(self.data.covered_through);
        self.data.error = error;
        self.data.tokens_before = tokens_before.or(self.data.tokens_before);
        self.data.tokens_after = tokens_after.or(self.data.tokens_after);
        self.data.started_at = started_at;
        self.data.ended_at = ended_at;
    }
}

/// A settled run boundary carrying copyable reply text, stop reason, and usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummaryRow {
    /// Stable element key.
    pub key: String,
    /// Assistant prose produced in this turn, for one-click copy.
    pub answer: String,
    pub end: RunEnd,
    /// Earliest timestamp observed during this run, in Unix ms.
    pub started_at: Option<i64>,
    /// Latest timestamp observed during this run, in Unix ms.
    pub ended_at: Option<i64>,
}

/// A delegated task's outcome delivered back to its parent thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResultRow {
    /// Stable element key.
    pub key: String,
    pub provenance: EntryProvenance,
    /// The child thread that did the work.
    pub thread: ThreadId,
    /// How the task ended, when the harness reported it.
    pub outcome: Option<viz_protocol::TaskOutcome>,
    /// The task's result or error.
    pub detail: String,
}

impl TaskResultRow {
    pub(crate) fn from_wire(
        id: EntryId,
        full: Option<u64>,
        thread: ThreadId,
        text: &str,
        outcome: Option<viz_protocol::TaskOutcome>,
    ) -> Self {
        Self {
            key: format!("e{id}"),
            provenance: EntryProvenance::stored(id, full),
            thread,
            outcome,
            detail: text.trim().to_owned(),
        }
    }
}

/// A tool call's progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolBadge {
    /// Queued behind other calls of its round, or still being written.
    Pending,
    /// Executing.
    Running,
    /// Finished with a result.
    Done,
    /// Finished with an error.
    Failed,
    /// No result and nothing running it: the run ended first.
    Abandoned,
}

/// A rich tool call row projected from wire [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRow {
    /// Stable element key.
    pub key: String,
    pub record: ToolCall,
    pub provenance: EntryProvenance,
    /// Normalized category/tool name.
    pub name: String,
    /// Semantic action derived from the wire payload.
    pub action: ToolAction,
    /// Primary file target for titles and previews.
    pub target: Option<FileTarget>,
    /// One-line summary of the arguments.
    pub summary: String,
    /// Recognized shell command text, never a serialized arguments object.
    pub input: Option<String>,
    /// Command timeout in milliseconds, when advertised.
    pub timeout_ms: Option<u64>,
    /// Progress.
    pub status: ToolBadge,
    /// Exit status code reported by the harness or terminal envelope.
    pub exit_code: Option<i32>,
    /// Termination signal name, when killed by a signal.
    pub exit_signal: Option<String>,
    /// Display-ready result text or running output.
    pub output: String,
    /// True when [`Self::output`] parses as a JSON object or array, computed
    /// once during tool projection rather than reparsed each frame.
    pub output_is_json: bool,
    /// True when the beginning of terminal output was dropped.
    pub terminal_truncated: bool,
}

impl ToolRow {
    #[must_use]
    pub fn search_matches(&self) -> &[SearchMatch] {
        match &self.record.payload {
            ToolPayload::Search { matches, .. } | ToolPayload::Fetch { matches, .. } => matches,
            ToolPayload::Execute { .. }
            | ToolPayload::Read { .. }
            | ToolPayload::Edit { .. }
            | ToolPayload::Mcp { .. }
            | ToolPayload::Other { .. } => &[],
        }
    }
}
