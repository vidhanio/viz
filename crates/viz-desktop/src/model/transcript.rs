//! Pure transcript data model: user prompts, assistant prose/reasoning,
//! rich tool records, plans, compactions, media, and run ends.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
};

use viz_client::protocol::{
    Compaction, Entry, EntryId, Media, Plan, RunEnd, Segment, TaskId, ToolCall,
};

static NEXT_TRANSCRIPT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_transcript_id() -> u64 {
    NEXT_TRANSCRIPT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Metadata paired 1:1 with each live item in [`Transcript::acp_partial`] so
/// streaming [`viz_client::protocol::LiveDelta`] patches update only the
/// changed entry in place without rebuilding the live tail.
#[derive(Debug, Clone)]
pub(super) struct LiveEntryMeta {
    pub(super) wire_key: String,
    pub(super) order: u64,
    pub(super) committed_prefix_len: usize,
}

/// Tracks whether newly appended entries can still belong to a leading
/// incomplete turn at the start of the oldest loaded page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LeadingPrefix {
    /// No committed entries have been folded yet.
    #[default]
    Empty,
    /// The oldest entry began mid-turn and no turn-start entry has arrived yet.
    MidTurn,
    /// A turn boundary has been observed; no subsequent entry belongs to
    /// `leading_raw`.
    TurnSeen,
}

/// A thread's transcript window and live uncommitted ACP tail.
#[derive(Debug, Clone)]
pub struct Transcript {
    /// Unique monotonic identity for this transcript instance, ensuring
    /// replacing a detached history window always triggers a full row rebuild.
    pub instance: u64,
    /// Monotonic revision bumped when committed history is reset, prepended, or
    /// mutated in place (hydration, `ToolUpdate`, in-place plan/compaction
    /// merge), requiring committed prefix rows to re-index.
    pub committed_full_rev: u64,
    /// Monotonic revision bumped when committed entries are appended strictly
    /// at the tail, allowing already-settled prefix turns to stay untouched.
    pub committed_append_rev: u64,
    /// Monotonic revision bumped when the live uncommitted ACP tail changes.
    pub live_rev: u64,
    /// Committed timeline items in transcript order.
    pub items: Vec<TimelineItem>,
    /// Exclusive cursor for the next page of older entries.
    pub before: Option<EntryId>,
    pub(super) message_rows: BTreeMap<EntryId, String>,
    /// O(1) index from committed [`EntryId`] to its slot in [`Self::items`],
    /// eliminating linear scans on `ToolUpdate` and content-plane hydration.
    pub(super) entry_indices: HashMap<EntryId, usize>,
    /// Tool call ids already committed in the active turn (`acp_start..`),
    /// giving O(1) deduplication in `reconcile_live_after_commit` and
    /// `upsert_live_entry` instead of an O(T²) scan.
    pub(super) committed_turn_tools: HashSet<String>,
    pub(super) plan: Option<(Option<String>, usize)>,
    pub(super) ended_run: bool,
    pub(super) acp_turn: Option<String>,
    /// Index in [`Self::items`] where the active run began (not reset by
    /// steered user prompts so unfinished pre-steer tools still settle on
    /// `RunEnd`).
    pub(super) run_start: usize,
    /// Index in [`Self::items`] where the current turn's prose/live boundary
    /// began.
    pub acp_start: usize,
    pub(super) acp_text_index: Option<usize>,
    /// Active turn id for [`Self::acp_partial`].
    pub(super) live_turn: Option<String>,
    /// Per-entry wire metadata aligned 1:1 with [`Self::acp_partial`].
    pub(super) live_meta: Vec<LiveEntryMeta>,
    /// Live streaming text and unfinished tool calls for the active run.
    pub acp_partial: Vec<TimelineItem>,
    /// Raw entries belonging to a leading incomplete turn ONLY when the oldest
    /// loaded page did not begin on a turn boundary (empty for normal
    /// turn-aligned pages).
    pub(super) leading_raw: Vec<Entry>,
    /// Number of items at the start of [`Self::items`] produced by
    /// [`Self::leading_raw`].
    pub(super) leading_item_count: usize,
    /// Leading-turn state machine replacing separate boundary booleans.
    pub(super) leading_prefix: LeadingPrefix,
    /// Latest `ToolUpdate` per target tool entry that is not loaded yet,
    /// as `(update entry, record, full bytes)`.
    ///
    /// An update committed on a newer page than its tool was dropped, so
    /// after scrolling up the tool loaded with its first (often running)
    /// state and spun forever. [`Self::prepend`] replays these once the
    /// target arrives. Bounded by the `ToolUpdate`s in loaded pages.
    pub(super) orphan_updates: HashMap<EntryId, (EntryId, ToolCall, Option<u64>)>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            instance: next_transcript_id(),
            committed_full_rev: 0,
            committed_append_rev: 0,
            live_rev: 0,
            items: Vec::new(),
            before: None,
            message_rows: BTreeMap::new(),
            entry_indices: HashMap::new(),
            committed_turn_tools: HashSet::new(),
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
            orphan_updates: HashMap::new(),
        }
    }
}

/// Semantic error severity for inline turn error banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Harness reported a quota or rate limit (includes reset window when
    /// known).
    UsageLimit,
    /// Harness reported an authentication or sign-in error.
    Auth,
    /// General run or protocol failure.
    General,
}

impl ErrorKind {
    /// Classifies an error string into a banner tone and heading.
    #[must_use]
    pub fn classify(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("usage limit")
            || lower.contains("rate limit")
            || lower.contains("5-hour limit")
            || lower.contains("quota")
            || lower.contains("too many requests")
        {
            Self::UsageLimit
        } else if lower.contains("not signed in")
            || lower.contains("authentication")
            || lower.contains("unauthorized")
            || lower.contains("api key")
            || lower.contains("sign in")
        {
            Self::Auth
        } else {
            Self::General
        }
    }

    /// Short human-readable heading for the inline error banner.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::UsageLimit => "Usage limit reached",
            Self::Auth => "Authentication required",
            Self::General => "Run failed",
        }
    }
}

/// One timeline row.
#[derive(Debug, Clone)]
pub enum TimelineItem {
    /// Something the user wrote.
    User(User),
    /// Assistant prose, Markdown.
    Text {
        /// Stable element key.
        key: String,
        /// The Markdown source.
        text: String,
        /// Unix ms of first chunk, when reported.
        started_at: Option<i64>,
        /// Unix ms of last chunk, when reported.
        ended_at: Option<i64>,
    },
    /// The assistant's reasoning, collapsed inside the turn fold.
    Thinking {
        /// Stable element key.
        key: String,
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
        stop_reason: viz_client::protocol::StopReason,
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
        /// Classified error kind.
        kind: ErrorKind,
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
        match self {
            Self::User(user) => match (user.entry_id, user.full) {
                (Some(id), Some(full)) => Some((id, full)),
                _ => None,
            },
            Self::Tool(tool) => match (tool.entry, tool.full) {
                (Some(id), Some(full)) => Some((id, full)),
                _ => None,
            },
            Self::Plan(plan) => match (plan.entry_id, plan.full) {
                (Some(id), Some(full)) => Some((id, full)),
                _ => None,
            },
            Self::Compaction(notice) => match (notice.entry_id, notice.full) {
                (Some(id), Some(full)) => Some((id, full)),
                _ => None,
            },
            Self::TaskResult(result) => match (result.entry_id, result.full) {
                (Some(id), Some(full)) => Some((id, full)),
                _ => None,
            },
            Self::Text { .. }
            | Self::Thinking { .. }
            | Self::Media(_)
            | Self::Continued { .. }
            | Self::TurnStatus { .. }
            | Self::Notice { .. }
            | Self::TurnEnd(_) => None,
        }
    }
}

/// Something the user wrote.
#[derive(Debug, Clone)]
pub struct User {
    /// Stable element key.
    pub key: String,
    /// Wire entry id, used for `thread.fork` (`Before` / `Through`) and
    /// hydration.
    pub entry_id: Option<EntryId>,
    /// Stored byte size when the wire prompt was trimmed; cleared once
    /// hydrated over the content plane.
    pub full: Option<u64>,
    pub prompt: viz_client::protocol::Prompt,
    /// Whether this prompt arrived while a prior run was active (steer).
    pub steered: bool,
}

/// A protocol payload with one stable timeline key and its hydration source.
#[derive(Debug, Clone)]
pub struct EntryRow<T> {
    pub key: String,
    pub entry_id: Option<EntryId>,
    pub full: Option<u64>,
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

impl<T: Clone> EntryRow<T> {
    pub(super) fn from_wire(
        key: String,
        entry_id: Option<EntryId>,
        full: Option<u64>,
        data: &T,
    ) -> Self {
        Self {
            key,
            entry_id,
            full,
            data: data.clone(),
        }
    }
}

/// A settled run boundary carrying copyable reply text, stop reason, and usage.
#[derive(Debug, Clone)]
pub struct RunSummaryRow {
    /// Stable element key.
    pub key: String,
    /// Wire entry id of the run-end record, for `ForkPoint::Through`.
    pub entry_id: Option<EntryId>,
    /// Assistant prose produced in this turn, for one-click copy.
    pub answer: String,
    pub end: RunEnd,
    /// Earliest timestamp observed during this run, in Unix ms.
    pub started_at: Option<i64>,
    /// Latest timestamp observed during this run, in Unix ms.
    pub ended_at: Option<i64>,
}

/// A delegated task's outcome delivered back to its parent thread.
#[derive(Debug, Clone)]
pub struct TaskResultRow {
    /// Stable element key.
    pub key: String,
    /// Wire entry id when committed.
    pub entry_id: Option<EntryId>,
    /// Stored byte size when the wire task result was trimmed.
    pub full: Option<u64>,
    /// The task's id, to find it among the thread's tasks.
    pub task: TaskId,
    /// Task title extracted from the delivery header.
    pub title: String,
    /// `completed`, `failed` or `cancelled`.
    pub status: String,
    /// The task's result or error.
    pub detail: String,
}

impl TaskResultRow {
    pub(super) fn parse(
        key: String,
        entry_id: Option<EntryId>,
        full: Option<u64>,
        task: TaskId,
        text: &str,
    ) -> Self {
        let (head, detail) = text.split_once("\n\n").unwrap_or((text, ""));
        let head = head.trim().trim_end_matches('.');
        let title = head
            .split_once(" (")
            .and_then(|(_, rest)| rest.rsplit_once(") on "))
            .map_or("", |(title, _)| title);
        let status = head.rsplit_once(' ').map_or("", |(_, status)| status);
        Self {
            key,
            entry_id,
            full,
            task,
            title: title.to_owned(),
            status: status.to_owned(),
            detail: detail.trim().to_owned(),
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

/// A rich tool call row projected from wire [`viz_client::protocol::ToolCall`].
#[derive(Debug, Clone)]
pub struct ToolRow {
    /// Stable element key.
    pub key: String,
    pub record: ToolCall,
    /// Committed entry id when persisted, used for `ToolUpdate` and content-
    /// plane hydration.
    pub entry: Option<EntryId>,
    /// Normalized category/tool name.
    pub name: String,
    /// Semantic action derived from the wire payload.
    pub action: super::ToolAction,
    /// Primary file target for titles and previews.
    pub target: Option<viz_client::protocol::FileTarget>,
    /// One-line summary of the arguments.
    pub summary: String,
    /// Recognized shell command text, never a serialized arguments object.
    pub input: Option<String>,
    /// The original arguments while the harness may still be waiting for
    /// approval.
    pub pending_input: Option<String>,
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
    /// Stored byte size when the wire tool entry was trimmed; cleared once
    /// hydrated over the content plane.
    pub full: Option<u64>,
}

impl TimelineItem {
    pub(super) fn from_segment(key: String, segment: Segment, thinking: bool) -> Self {
        if thinking {
            Self::Thinking {
                key,
                text: segment.text,
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            }
        } else {
            Self::Text {
                key,
                text: segment.text,
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            }
        }
    }
}

impl Transcript {
    /// Finds the displayed transcript row for a committed search result.
    pub fn message_row(&self, entry: EntryId) -> Option<&str> {
        self.message_rows.get(&entry).map(String::as_str)
    }
}

impl ToolRow {
    pub fn search_matches(&self) -> &[viz_client::protocol::SearchMatch] {
        use viz_client::protocol::ToolPayload;
        match &self.record.payload {
            ToolPayload::Search { matches, .. } | ToolPayload::Fetch { matches, .. } => matches,
            _ => &[],
        }
    }
}
