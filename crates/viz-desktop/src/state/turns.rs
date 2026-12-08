//! Pure chronological turn grouping for interleaved timeline rendering with
//! nested work bursts.

use std::ops::Range;

use viz_client::protocol::{CompactionStatus, EntryId, StopReason};
use viz_transcript::present::{WorkSummaryCounts, WorkedState};

use super::{Model, RunSummaryRow, TimelineItem, ToolBadge, ToolRow, Transcript};

/// A position in the displayed item stream: committed history followed by the
/// live `acp_partial` tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamItem {
    /// Flat index into the stream.
    pub index: usize,
    /// True for live tail items that can still receive tokens.
    pub streaming: bool,
}

/// Earliest start and latest end across a run of timestamped items, in Unix
/// ms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimeSpan {
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

impl TimeSpan {
    /// Widens the span to cover `start..end`. Non-positive timestamps are
    /// unknown, and a missing `end` falls back to `start`.
    fn record(&mut self, start: Option<i64>, end: Option<i64>) {
        if let Some(started) = start.filter(|&value| value > 0) {
            self.started_at = Some(self.started_at.map_or(started, |prev| prev.min(started)));
        }
        if let Some(ended) = end.or(start).filter(|&value| value > 0) {
            self.ended_at = Some(self.ended_at.map_or(ended, |prev| prev.max(ended)));
        }
    }

    /// The span's length when both ends are known and ordered.
    #[must_use]
    pub const fn duration_ms(self) -> Option<i64> {
        match (self.started_at, self.ended_at) {
            (Some(start), Some(end)) if end >= start => Some(end - start),
            _ => None,
        }
    }

    /// Milliseconds elapsed from the start until `now_ms`, never negative.
    #[must_use]
    pub fn elapsed_ms(self, now_ms: i64) -> Option<i64> {
        self.started_at
            .map(|start| now_ms.saturating_sub(start).max(0))
    }
}

/// One contiguous burst of reasoning and tool calls inside a turn.
#[derive(Debug, Clone)]
pub struct WorkGroup {
    /// Stable fold key for this group (`"{turn_key}-wg-{seq}"`).
    pub key: String,
    /// Work items in chronological order.
    pub items: Vec<StreamItem>,
    /// Concise summary (e.g. `"Read 3 files, ran 2 commands"`).
    pub summary: String,
    /// Latest known timestamp in this group (Unix ms).
    pub ended_at: Option<i64>,
    /// Number of failed tool calls in this group.
    pub failures: usize,
    /// Whether any item in this group is still streaming or running.
    pub live: bool,
}

/// One chronological segment within a turn's assistant activity.
#[derive(Debug, Clone)]
pub enum TurnSegment {
    /// Contiguous burst of thoughts and/or tool calls.
    Work(WorkGroup),
    /// One assistant prose message.
    Prose(StreamItem),
    /// Proposed or active plan card (item index).
    Plan(usize),
    /// Standalone media attachment card (item index).
    Media(usize),
    /// Inter-session message card (item index).
    SessionMessage(usize),
    /// Context compaction notice (item index).
    Compaction(usize),
}

/// Aggregated work-step counters across all work bursts in a turn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkStats {
    /// Number of contiguous work bursts in the turn.
    pub groups: usize,
    /// Total work steps (tools + thoughts) across all bursts.
    pub total_steps: usize,
    /// Failed tool calls across all bursts.
    pub failures: usize,
    /// True when the turn has work and every work item is a thought.
    pub only_thought: bool,
}

/// Whether a turn is still running, and how a finished one stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnProgress {
    /// The trailing turn of an attached thread that is still running.
    Live,
    /// Ended on its own.
    Finished,
    /// The user cancelled it.
    Interrupted,
}

/// A turn's boundary in the displayed item stream.
#[derive(Debug, Clone)]
pub struct TurnSpec {
    /// Stable element key (`"turn-{first item key}"`).
    pub key: String,
    /// Item indices the turn covers.
    pub items: Range<usize>,
}

/// Owned turn projection computed once when a turn is indexed so rendering
/// multiple rows of the same turn never re-scans items.
#[derive(Debug, Clone)]
pub struct ProjectedTurn {
    /// Turn boundary in the displayed item stream.
    pub spec: TurnSpec,
    /// True when the turn began via `Continued` rather than a user prompt.
    pub continued: bool,
    /// Chronological assistant segments (work bursts, prose, plans, media,
    /// compaction).
    pub segments: Vec<TurnSegment>,
    /// Aggregated work-step counters across all work bursts.
    pub work: WorkStats,
    /// Whether compaction is active or completed in this turn.
    pub compaction: Option<CompactionStatus>,
    /// Item indices of non-default stop-reason dividers.
    pub statuses: Vec<usize>,
    /// Item indices of inline error banners.
    pub notices: Vec<usize>,
    /// Item index of the settled run boundary, if any.
    pub end: Option<usize>,
    pub progress: TurnProgress,
    /// Known activity timestamps for elapsed, duration, and clock labels.
    pub span: TimeSpan,
}

impl ProjectedTurn {
    /// Projects one turn in a single chronological pass, grouping contiguous
    /// work items into [`WorkGroup`]s while keeping prose, plans, media, and
    /// compaction interleaved in arrival order. Only the `last` turn can be
    /// [`TurnProgress::Live`].
    #[must_use]
    pub fn build(model: &Model, transcript: &Transcript, spec: TurnSpec, last: bool) -> Self {
        let mut builder = TurnBuilder::new(spec);
        for (at, item) in stream_items(transcript, builder.turn.spec.items.clone()) {
            builder.push(at, item);
        }
        let live = last
            && !model.detached()
            && builder.turn.end.is_none()
            && (model.busy() || builder.has_live_activity);
        builder.finish(live)
    }

    /// True when this turn has any work burst (thoughts or tool calls).
    #[must_use]
    pub const fn has_work(&self) -> bool {
        self.work.groups > 0
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        self.progress == TurnProgress::Live
    }

    /// Returns the work group at segment index `segment`, if it is a
    /// [`TurnSegment::Work`].
    #[must_use]
    pub fn work_group(&self, segment: usize) -> Option<&WorkGroup> {
        if let TurnSegment::Work(group) = self.segments.get(segment)? {
            Some(group)
        } else {
            None
        }
    }

    /// Stable key for this turn's collapsible work fold.
    #[must_use]
    pub fn fold_key(&self) -> String {
        format!("{}-fold", self.spec.key)
    }

    /// A finished turn's work fold starts open when something went wrong.
    #[must_use]
    pub fn fold_default_open(&self) -> bool {
        self.progress == TurnProgress::Interrupted || self.work.failures > 0
    }

    /// How the completed fold header describes the turn's work.
    #[must_use]
    pub fn worked_state(&self) -> WorkedState {
        if self.progress == TurnProgress::Interrupted {
            WorkedState::Interrupted
        } else if self.continued {
            WorkedState::Continued
        } else if self.work.only_thought {
            WorkedState::Thought
        } else {
            WorkedState::Worked
        }
    }

    /// The settled run boundary carrying answer text, stop reason, and usage.
    #[must_use]
    pub fn end_row<'a>(&self, transcript: &'a Transcript) -> Option<&'a RunSummaryRow> {
        if let TimelineItem::TurnEnd(run_end) = item_by_index(transcript, self.end?)? {
            Some(run_end)
        } else {
            None
        }
    }
}

/// The work burst still accepting thoughts and tool calls.
#[derive(Default)]
struct OpenWorkGroup {
    items: Vec<StreamItem>,
    counts: WorkSummaryCounts,
    span: TimeSpan,
    failures: usize,
    live: bool,
}

/// A [`ProjectedTurn`] under construction.
struct TurnBuilder {
    turn: ProjectedTurn,
    open_work: Option<OpenWorkGroup>,
    has_live_activity: bool,
}

impl TurnBuilder {
    const fn new(spec: TurnSpec) -> Self {
        Self {
            turn: ProjectedTurn {
                spec,
                continued: false,
                segments: Vec::new(),
                work: WorkStats {
                    groups: 0,
                    total_steps: 0,
                    failures: 0,
                    only_thought: true,
                },
                compaction: None,
                statuses: Vec::new(),
                notices: Vec::new(),
                end: None,
                progress: TurnProgress::Finished,
                span: TimeSpan {
                    started_at: None,
                    ended_at: None,
                },
            },
            open_work: None,
            has_live_activity: false,
        }
    }

    fn finish(mut self, live: bool) -> ProjectedTurn {
        self.close_work_group();
        let mut turn = self.turn;
        turn.work.only_thought &= turn.work.total_steps > 0;
        if live {
            turn.progress = TurnProgress::Live;
        }
        turn
    }

    fn close_work_group(&mut self) {
        let Some(open) = self.open_work.take() else {
            return;
        };
        if open.items.is_empty() {
            return;
        }
        let turn = &mut self.turn;
        let seq = turn.work.groups;
        turn.work.groups += 1;
        turn.segments.push(TurnSegment::Work(WorkGroup {
            key: format!("{}-wg-{seq}", turn.spec.key),
            items: open.items,
            summary: open.counts.format(),
            ended_at: open.span.ended_at,
            failures: open.failures,
            live: open.live,
        }));
    }

    /// Adds one work item to the open burst, recording its activity.
    fn push_work(&mut self, at: StreamItem, live: bool, start: Option<i64>, end: Option<i64>) {
        self.turn.span.record(start, end);
        self.has_live_activity |= live;
        self.turn.work.total_steps += 1;
        let group = self.open_work.get_or_insert_default();
        group.span.record(start, end);
        group.live |= live;
        group.items.push(at);
    }

    fn push_tool(&mut self, at: StreamItem, tool: &ToolRow) {
        if !is_work_tool(tool) {
            return;
        }
        let live = at.streaming || matches!(tool.status, ToolBadge::Pending | ToolBadge::Running);
        self.push_work(at, live, tool.record.started_at, tool.record.ended_at);
        self.turn.work.only_thought = false;
        let failed = tool.status == ToolBadge::Failed;
        if failed {
            self.turn.work.failures += 1;
        }
        let group = self.open_work.get_or_insert_default();
        group.counts.record_tool(tool.action);
        if failed {
            group.failures += 1;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "folding one streamed item keeps the turn buffer's ordering rules together"
    )]
    fn push(&mut self, at: StreamItem, item: &TimelineItem) {
        match item {
            TimelineItem::Continued { .. } => self.turn.continued = true,
            TimelineItem::Text {
                started_at,
                ended_at,
                ..
            } => {
                self.close_work_group();
                self.turn.span.record(*started_at, *ended_at);
                self.has_live_activity |= at.streaming;
                self.turn.segments.push(TurnSegment::Prose(at));
            }
            TimelineItem::Thinking {
                text,
                started_at,
                ended_at,
                ..
            } => {
                self.push_work(at, at.streaming, *started_at, *ended_at);
                if !text.trim().is_empty() {
                    self.open_work
                        .get_or_insert_default()
                        .counts
                        .record_thought();
                }
            }
            TimelineItem::Tool(tool) => self.push_tool(at, tool),
            TimelineItem::Plan(plan) => {
                self.close_work_group();
                self.turn.span.record(plan.at, plan.at);
                self.turn.segments.push(TurnSegment::Plan(at.index));
            }
            TimelineItem::Media(_) => {
                self.close_work_group();
                self.turn.segments.push(TurnSegment::Media(at.index));
            }
            TimelineItem::SessionMessage(_) => {
                self.close_work_group();
                self.turn
                    .segments
                    .push(TurnSegment::SessionMessage(at.index));
            }
            TimelineItem::Compaction(notice) => {
                self.close_work_group();
                let started = (notice.started_at > 0).then_some(notice.started_at);
                let ended = (notice.ended_at > 0).then_some(notice.ended_at);
                self.turn.span.record(started, ended);
                if self.turn.compaction != Some(CompactionStatus::InProgress) {
                    self.turn.compaction = Some(notice.status);
                }
                self.turn.segments.push(TurnSegment::Compaction(at.index));
            }
            TimelineItem::TurnStatus { stop_reason, .. } => {
                if *stop_reason == StopReason::Cancelled {
                    self.turn.progress = TurnProgress::Interrupted;
                }
                self.turn.statuses.push(at.index);
            }
            TimelineItem::Notice { .. } => self.turn.notices.push(at.index),
            TimelineItem::TurnEnd(run_end) => {
                self.turn.span.record(run_end.started_at, run_end.ended_at);
                if run_end.end.stop_reason == Some(StopReason::Cancelled) {
                    self.turn.progress = TurnProgress::Interrupted;
                }
                self.turn.end = Some(at.index);
            }
            TimelineItem::User(_) | TimelineItem::TaskResult(_) => {}
        }
    }
}

/// Whether a tool call counts as turn work: review calls stay hidden unless
/// they failed.
fn is_work_tool(tool: &ToolRow) -> bool {
    tool.record.review.is_none() || tool.status == ToolBadge::Failed
}

/// Number of items in the displayed stream.
#[must_use]
pub fn stream_len(transcript: &Transcript) -> usize {
    transcript.displayed_history().len() + transcript.acp_partial.len()
}

/// Returns the displayed item at flat stream index `index` in O(1).
#[must_use]
pub fn item_by_index(transcript: &Transcript, index: usize) -> Option<&TimelineItem> {
    let history = transcript.displayed_history();
    if index < history.len() {
        history.get(index)
    } else {
        transcript.acp_partial.get(index - history.len())
    }
}

/// The displayed items in `range`, each with its stream position.
pub fn stream_items(
    transcript: &Transcript,
    range: Range<usize>,
) -> impl Iterator<Item = (StreamItem, &TimelineItem)> {
    let history = transcript.displayed_history();
    let committed = range.start.min(history.len())..range.end.min(history.len());
    let live = range.start.saturating_sub(history.len())..range.end.saturating_sub(history.len());
    let committed_start = committed.start;
    let live_start = history.len() + live.start;
    let committed_items = history[committed]
        .iter()
        .enumerate()
        .map(move |(offset, item)| {
            let at = StreamItem {
                index: committed_start + offset,
                streaming: false,
            };
            (at, item)
        });
    let live_items = transcript.acp_partial[live]
        .iter()
        .enumerate()
        .map(move |(offset, item)| {
            let at = StreamItem {
                index: live_start + offset,
                streaming: true,
            };
            (at, item)
        });
    committed_items.chain(live_items)
}

/// Indexes turn boundaries starting from `start` in the displayed item
/// stream without inspecting the contents of tools or prose.
///
/// A user prompt opens a turn unless it directly follows another prompt with
/// no assistant activity between them, in which case the prompts stack in one
/// turn.
#[must_use]
pub fn turn_specs_from(transcript: &Transcript, start: usize) -> Vec<TurnSpec> {
    let mut specs: Vec<TurnSpec> = Vec::new();
    let mut stack_users = false;
    for (at, item) in stream_items(transcript, start..stream_len(transcript)) {
        let opens_turn = matches!(
            item,
            TimelineItem::Continued { .. } | TimelineItem::TaskResult(_)
        );
        let is_user = matches!(item, TimelineItem::User(_));
        if opens_turn || (is_user && !stack_users) || specs.is_empty() {
            specs.push(TurnSpec {
                key: format!("turn-{}", item.key()),
                items: at.index..at.index,
            });
            stack_users = !opens_turn;
        }
        if let Some(spec) = specs.last_mut() {
            spec.items.end = at.index + 1;
        }
        let assistant_activity = matches!(
            item,
            TimelineItem::Thinking { .. }
                | TimelineItem::Text { .. }
                | TimelineItem::Plan(_)
                | TimelineItem::SessionMessage(_)
                | TimelineItem::TurnEnd(_)
        ) || matches!(item, TimelineItem::Tool(tool) if is_work_tool(tool));
        if assistant_activity {
            stack_users = false;
        }
    }
    specs
}

/// Search or URI jump destination and disclosures required to reveal it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageTarget {
    pub selector: String,
    pub folds: [Option<String>; 3],
}

/// Resolves a committed entry id to its virtual row selector and the folds
/// that must open to reveal it, mirroring [`ProjectedTurn::build`]'s work
/// grouping.
#[must_use]
pub fn message_row(transcript: &Transcript, entry: EntryId) -> Option<MessageTarget> {
    let key = transcript.message_row(entry)?;
    for turn in turn_specs_from(transcript, 0) {
        let mut group_seq = 0usize;
        let mut inside_group = false;
        for (_, item) in stream_items(transcript, turn.items.clone()) {
            let is_work = matches!(item, TimelineItem::Thinking { .. })
                || matches!(item, TimelineItem::Tool(tool) if is_work_tool(tool));
            let closes_group = matches!(
                item,
                TimelineItem::Text { .. }
                    | TimelineItem::Plan(_)
                    | TimelineItem::Media(_)
                    | TimelineItem::SessionMessage(_)
                    | TimelineItem::Compaction(_)
            );
            if is_work {
                inside_group = true;
            } else if inside_group && closes_group {
                inside_group = false;
                group_seq += 1;
            }
            if key != item.key() && key.strip_suffix("-row") != Some(item.key()) {
                continue;
            }
            let mut folds = [None, None, None];
            let selector = match item {
                TimelineItem::User(user) => format!("{}-row", user.key),
                TimelineItem::TaskResult(_)
                | TimelineItem::SessionMessage(_)
                | TimelineItem::Text { .. } => key.to_owned(),
                TimelineItem::Compaction(_) => {
                    folds[0] = Some(format!("{key}-summary"));
                    key.to_owned()
                }
                TimelineItem::Thinking { .. } | TimelineItem::Tool(_) => {
                    folds[0] = Some(format!("{}-fold", turn.key));
                    folds[1] = Some(format!("{}-wg-{group_seq}", turn.key));
                    if matches!(item, TimelineItem::Thinking { .. }) {
                        folds[2] = Some(key.to_owned());
                    }
                    key.to_owned()
                }
                TimelineItem::Plan(_)
                | TimelineItem::Media(_)
                | TimelineItem::Continued { .. }
                | TimelineItem::TurnStatus { .. }
                | TimelineItem::Notice { .. }
                | TimelineItem::TurnEnd(_) => return None,
            };
            return Some(MessageTarget { selector, folds });
        }
    }
    None
}
