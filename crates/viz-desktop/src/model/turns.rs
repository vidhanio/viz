//! Pure chronological turn grouping and changed-files aggregation for
//! interleaved timeline rendering with nested work bursts.

use std::collections::BTreeMap;

use viz_client::{present::WorkSummaryCounts, protocol::CompactionStatus};

use super::{ErrorKind, Model, RunSummaryRow, TimelineItem, ToolBadge, Transcript, relative_path};

/// One contiguous burst of reasoning and tool calls inside a turn.
#[derive(Debug, Clone)]
pub struct WorkGroup {
    /// Stable fold key for this group (`"{turn_key}-wg-{seq}"`).
    pub key: String,
    /// Work item indices `(item_index, streaming)` in chronological order.
    pub items: Vec<(usize, bool)>,
    /// Concise summary (e.g. `"Read 3 files, ran 2 commands"`).
    pub summary: String,
    /// Latest known timestamp in this group (Unix ms).
    pub ended_at: Option<i64>,
    /// Number of failed tool calls in this group.
    pub failures: usize,
    /// Whether this group has any actively streaming or running item.
    pub has_live: bool,
}

impl WorkGroup {
    /// Returns true if any item in this group is still running or streaming.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.has_live
    }
}

/// One chronological segment within a turn's assistant activity.
#[derive(Debug, Clone)]
pub enum TurnSegment {
    /// Contiguous burst of thoughts and/or tool calls.
    Work(WorkGroup),
    /// One assistant prose message (`item`, `streaming`).
    Prose { item: usize, streaming: bool },
    /// Proposed or active plan card (`item`).
    Plan(usize),
    /// Standalone media attachment card (`item`).
    Media(usize),
    /// Context compaction notice (`item`).
    Compaction(usize),
}

/// Aggregated work-step counters across all work bursts in a turn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkStats {
    /// Number of contiguous work bursts in the turn.
    pub groups: usize,
    /// Total work steps (tools + thoughts) across all bursts.
    pub total_steps: usize,
    /// Settled (non-streaming, non-running) work steps across all bursts.
    pub settled_steps: usize,
    /// Failed tool calls across all bursts.
    pub failures: usize,
    /// True when every work item in this turn is a thought.
    pub only_thought: bool,
}

impl WorkStats {
    /// True when this turn contains at least one work burst.
    #[must_use]
    pub const fn has_work(self) -> bool {
        self.groups > 0
    }
}

/// One projected conversation turn ready for the timeline renderer.
#[derive(Debug)]
pub struct TurnView<'a> {
    /// Stable element key for the turn container.
    pub key: String,
    /// True when the turn began via `Continued` rather than a user prompt.
    pub continued: bool,
    /// Aggregated work-step counters across all work bursts.
    pub work: WorkStats,
    /// Whether compaction is currently in progress in this turn.
    pub compaction: Option<CompactionStatus>,
    /// Non-default stop-reason dividers inside this turn.
    pub statuses: Vec<(&'a str, &'a viz_client::protocol::StopReason, &'a str)>,
    /// Inline error banners produced by this turn.
    pub notices: Vec<(&'a str, ErrorKind, &'a str)>,
    /// Settled turn boundary carrying answer text, stop reason, and usage.
    pub end: Option<&'a RunSummaryRow>,
    /// Files modified by tool calls in this turn, aggregated with line stats.
    pub changed_files: Vec<ChangedFile>,
    /// Whether this turn was interrupted/cancelled by the user.
    pub interrupted: bool,
    /// Earliest known timestamp in Unix ms for elapsed/duration labels.
    pub started_at: Option<i64>,
    /// Latest known timestamp in Unix ms for completed duration & clock labels.
    pub ended_at: Option<i64>,
}

impl TurnView<'_> {
    /// Stable key for this turn's collapsible work fold header.
    #[must_use]
    pub fn fold_key(&self) -> String {
        format!("{}-fold", self.key)
    }

    /// Completed turn duration in milliseconds when timestamps are available.
    #[must_use]
    pub const fn duration_ms(&self) -> Option<i64> {
        match (self.started_at, self.ended_at) {
            (Some(start), Some(end)) if end >= start => Some(end - start),
            _ => None,
        }
    }

    /// Live elapsed milliseconds against `now_ms`.
    #[must_use]
    pub fn elapsed_ms(&self, now_ms: i64) -> Option<i64> {
        self.started_at
            .map(|start| now_ms.saturating_sub(start).max(0))
    }

    /// Total additions and deletions across all changed files in this turn.
    #[must_use]
    pub fn total_diff_stats(&self) -> (u32, u32) {
        self.changed_files.iter().fold((0, 0), |(add, del), file| {
            (
                add.saturating_add(file.added),
                del.saturating_add(file.removed),
            )
        })
    }
}

/// One aggregated file change in a turn's `ChangedFilesTree` card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Path relative to the thread's working directory.
    pub path: String,
    /// Total lines added across edits to this file in the turn.
    pub added: u32,
    /// Total lines removed across edits to this file in the turn.
    pub removed: u32,
}

/// An index into the displayed committed and live item stream.
#[derive(Debug, Clone)]
pub struct TurnSpec {
    pub key: String,
    pub start: usize,
    pub end: usize,
}

/// Owned turn projection computed once when a turn is indexed so rendering
/// multiple rows of the same turn never re-scans items or recomputes diff
/// stats.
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
    /// Aggregated file changes across tool calls in this turn.
    pub changed_files: Vec<ChangedFile>,
    /// Whether this turn is currently running live.
    pub live: bool,
    /// Whether this turn was interrupted/cancelled by the user.
    pub interrupted: bool,
    /// Earliest known timestamp in Unix ms for elapsed/duration labels.
    pub started_at: Option<i64>,
    /// Latest known timestamp in Unix ms for completed duration & clock labels.
    pub ended_at: Option<i64>,
}

impl ProjectedTurn {
    /// Projects one turn in a single chronological pass, grouping contiguous
    /// work items into [`WorkGroup`]s while keeping prose, plans, media, and
    /// compaction interleaved in arrival order.
    #[must_use]
    pub fn build(model: &Model, transcript: &Transcript, spec: TurnSpec, last: bool) -> Self {
        let mut acc = TurnAccumulator::new(&spec.key);
        for (offset, (item, streaming)) in turn_items(transcript, spec.start, spec.end).enumerate()
        {
            acc.push(model, spec.start + offset, item, streaming);
        }
        acc.finish_work_group();

        let live = last
            && !model.detached()
            && acc.end.is_none()
            && (model.busy() || acc.has_live_activity);
        let changed_files = acc
            .files
            .into_iter()
            .map(|(path, (added, removed))| ChangedFile {
                path,
                added,
                removed,
            })
            .collect();
        let TurnAccumulator {
            continued,
            segments,
            mut work,
            compaction,
            statuses,
            notices,
            end,
            interrupted,
            started_at,
            ended_at,
            ..
        } = acc;
        work.only_thought = work.total_steps > 0 && work.only_thought;

        Self {
            spec,
            continued,
            segments,
            work,
            compaction,
            statuses,
            notices,
            end,
            changed_files,
            live,
            interrupted,
            started_at,
            ended_at,
        }
    }

    /// True when this turn has any work burst (thoughts or tool calls).
    #[must_use]
    pub const fn has_work(&self) -> bool {
        self.work.has_work()
    }

    /// Returns the work group at segment index `segment_idx`, if it is a
    /// [`TurnSegment::Work`].
    #[must_use]
    pub fn work_group(&self, segment_idx: usize) -> Option<&WorkGroup> {
        match self.segments.get(segment_idx)? {
            TurnSegment::Work(group) => Some(group),
            _ => None,
        }
    }

    /// Borrows a [`TurnView`] directly from this pre-projected turn without
    /// re-scanning items or recomputing diff stats.
    #[must_use]
    pub fn to_view<'a>(&'a self, transcript: &'a Transcript) -> TurnView<'a> {
        let item_at = |index: usize| item_by_index(transcript, index);
        TurnView {
            key: self.spec.key.clone(),
            continued: self.continued,
            work: self.work,
            compaction: self.compaction,
            statuses: self
                .statuses
                .iter()
                .filter_map(|&idx| match item_at(idx)? {
                    TimelineItem::TurnStatus {
                        key,
                        stop_reason,
                        text,
                    } => Some((key.as_str(), stop_reason, text.as_str())),
                    _ => None,
                })
                .collect(),
            notices: self
                .notices
                .iter()
                .filter_map(|&idx| match item_at(idx)? {
                    TimelineItem::Notice { key, kind, text } => {
                        Some((key.as_str(), *kind, text.as_str()))
                    }
                    _ => None,
                })
                .collect(),
            end: self.end.and_then(|idx| match item_at(idx)? {
                TimelineItem::TurnEnd(run_end) => Some(run_end),
                _ => None,
            }),
            changed_files: self.changed_files.clone(),
            interrupted: self.interrupted,
            started_at: self.started_at,
            ended_at: self.ended_at,
        }
    }
}

struct OpenWorkGroup {
    items: Vec<(usize, bool)>,
    counts: WorkSummaryCounts,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    failures: usize,
    has_live: bool,
}

impl OpenWorkGroup {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            counts: WorkSummaryCounts::default(),
            started_at: None,
            ended_at: None,
            failures: 0,
            has_live: false,
        }
    }
}

struct TurnAccumulator<'a> {
    turn_key: &'a str,
    continued: bool,
    segments: Vec<TurnSegment>,
    open_work: Option<OpenWorkGroup>,
    work: WorkStats,
    compaction: Option<CompactionStatus>,
    statuses: Vec<usize>,
    notices: Vec<usize>,
    end: Option<usize>,
    files: BTreeMap<String, (u32, u32)>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    interrupted: bool,
    has_live_activity: bool,
}

impl<'a> TurnAccumulator<'a> {
    const fn new(turn_key: &'a str) -> Self {
        Self {
            turn_key,
            continued: false,
            segments: Vec::new(),
            open_work: None,
            work: WorkStats {
                groups: 0,
                total_steps: 0,
                settled_steps: 0,
                failures: 0,
                only_thought: true,
            },
            compaction: None,
            statuses: Vec::new(),
            notices: Vec::new(),
            end: None,
            files: BTreeMap::new(),
            started_at: None,
            ended_at: None,
            interrupted: false,
            has_live_activity: false,
        }
    }

    fn finish_work_group(&mut self) {
        let Some(open) = self.open_work.take() else {
            return;
        };
        if open.items.is_empty() {
            return;
        }
        let seq = self.work.groups;
        self.work.groups += 1;
        let summary = open.counts.format();
        self.segments.push(TurnSegment::Work(WorkGroup {
            key: format!("{}-wg-{seq}", self.turn_key),
            items: open.items,
            summary,
            ended_at: open.ended_at,
            failures: open.failures,
            has_live: open.has_live,
        }));
    }

    fn push_tool(&mut self, model: &Model, index: usize, tool: &super::ToolRow, streaming: bool) {
        if tool.record.review.is_some() && tool.status != ToolBadge::Failed {
            return;
        }
        record_span_opt(
            &mut self.started_at,
            &mut self.ended_at,
            tool.record.started_at,
            tool.record.ended_at,
        );
        let live_item = streaming || matches!(tool.status, ToolBadge::Pending | ToolBadge::Running);
        self.has_live_activity |= live_item;
        for diff in tool.record.diffs() {
            let rel = relative_path(model, &diff.path).to_owned();
            let entry = self.files.entry(rel).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(diff.added);
            entry.1 = entry.1.saturating_add(diff.removed);
        }
        let group = self.open_work.get_or_insert_with(OpenWorkGroup::new);
        record_span_opt(
            &mut group.started_at,
            &mut group.ended_at,
            tool.record.started_at,
            tool.record.ended_at,
        );
        group.counts.record_tool(tool.action);
        if tool.status == ToolBadge::Failed {
            group.failures += 1;
            self.work.failures += 1;
        }
        group.has_live |= live_item;
        group.items.push((index, streaming));
        self.work.only_thought = false;
        self.work.total_steps += 1;
        if !live_item {
            self.work.settled_steps += 1;
        }
    }

    fn push(&mut self, model: &Model, index: usize, item: &TimelineItem, streaming: bool) {
        match item {
            TimelineItem::Continued { .. } => self.continued = true,
            TimelineItem::Text {
                started_at,
                ended_at,
                ..
            } => {
                self.finish_work_group();
                record_span_opt(
                    &mut self.started_at,
                    &mut self.ended_at,
                    *started_at,
                    *ended_at,
                );
                self.has_live_activity |= streaming;
                self.segments.push(TurnSegment::Prose {
                    item: index,
                    streaming,
                });
            }
            TimelineItem::Thinking {
                text,
                started_at,
                ended_at,
                ..
            } => {
                record_span_opt(
                    &mut self.started_at,
                    &mut self.ended_at,
                    *started_at,
                    *ended_at,
                );
                self.has_live_activity |= streaming;
                let group = self.open_work.get_or_insert_with(OpenWorkGroup::new);
                record_span_opt(
                    &mut group.started_at,
                    &mut group.ended_at,
                    *started_at,
                    *ended_at,
                );
                if !text.trim().is_empty() {
                    group.counts.record_thought();
                }
                group.has_live |= streaming;
                group.items.push((index, streaming));
                self.work.total_steps += 1;
                if !streaming {
                    self.work.settled_steps += 1;
                }
            }
            TimelineItem::Tool(tool) => self.push_tool(model, index, tool, streaming),
            TimelineItem::Plan(plan) => {
                self.finish_work_group();
                record_span_opt(&mut self.started_at, &mut self.ended_at, plan.at, plan.at);
                self.segments.push(TurnSegment::Plan(index));
            }
            TimelineItem::Media(_) => {
                self.finish_work_group();
                self.segments.push(TurnSegment::Media(index));
            }
            TimelineItem::Compaction(notice) => {
                self.finish_work_group();
                let s = (notice.started_at > 0).then_some(notice.started_at);
                let e = (notice.ended_at > 0).then_some(notice.ended_at);
                record_span_opt(&mut self.started_at, &mut self.ended_at, s, e);
                if self.compaction != Some(CompactionStatus::InProgress) {
                    self.compaction = Some(notice.status);
                }
                self.segments.push(TurnSegment::Compaction(index));
            }
            TimelineItem::TurnStatus { stop_reason, .. } => {
                if *stop_reason == viz_client::protocol::StopReason::Cancelled {
                    self.interrupted = true;
                }
                self.statuses.push(index);
            }
            TimelineItem::Notice { .. } => self.notices.push(index),
            TimelineItem::TurnEnd(run_end) => {
                record_span_opt(
                    &mut self.started_at,
                    &mut self.ended_at,
                    run_end.started_at,
                    run_end.ended_at,
                );
                if run_end.end.stop_reason.as_ref()
                    == Some(&viz_client::protocol::StopReason::Cancelled)
                {
                    self.interrupted = true;
                }
                self.end = Some(index);
            }
            TimelineItem::User(_) | TimelineItem::TaskResult(_) => {}
        }
    }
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

pub fn turn_items(
    transcript: &Transcript,
    start: usize,
    end: usize,
) -> impl Iterator<Item = (&TimelineItem, bool)> {
    let history = transcript.displayed_history();
    history[start.min(history.len())..end.min(history.len())]
        .iter()
        .map(|item| (item, false))
        .chain(
            transcript.acp_partial
                [start.saturating_sub(history.len())..end.saturating_sub(history.len())]
                .iter()
                .map(|item| (item, true)),
        )
}

/// Indexes turn boundaries starting from `start_offset` in the displayed item
/// stream without inspecting the contents of tools or prose.
#[must_use]
pub fn turn_specs_from(transcript: &Transcript, start_offset: usize) -> Vec<TurnSpec> {
    let count = transcript.displayed_history().len() + transcript.acp_partial.len();
    if start_offset >= count {
        return Vec::new();
    }
    let mut specs: Vec<TurnSpec> = Vec::new();
    let mut stack_users = false;
    for (offset, (item, _)) in turn_items(transcript, start_offset, count).enumerate() {
        let index = start_offset + offset;
        let starts_turn = match item {
            TimelineItem::User(_) => !stack_users,
            TimelineItem::Continued { .. } | TimelineItem::TaskResult(_) => true,
            _ => false,
        };
        if starts_turn || specs.is_empty() {
            specs.push(TurnSpec {
                key: format!("turn-{}", item.key()),
                start: index,
                end: index,
            });
            stack_users = !matches!(
                item,
                TimelineItem::Continued { .. } | TimelineItem::TaskResult(_)
            );
        }
        specs.last_mut().expect("turn exists").end = index + 1;
        match item {
            TimelineItem::Thinking { .. }
            | TimelineItem::Text { .. }
            | TimelineItem::Plan(_)
            | TimelineItem::TurnEnd(_) => {
                stack_users = false;
            }
            TimelineItem::Tool(tool)
                if tool.record.review.is_none() || tool.status == ToolBadge::Failed =>
            {
                stack_users = false;
            }
            _ => {}
        }
    }
    specs
}

/// Indexes turn boundaries across the entire displayed item stream.
#[must_use]
pub fn turn_specs(transcript: &Transcript) -> Vec<TurnSpec> {
    turn_specs_from(transcript, 0)
}

fn record_span_opt(
    started_at: &mut Option<i64>,
    ended_at: &mut Option<i64>,
    start: Option<i64>,
    end: Option<i64>,
) {
    if let Some(s) = start.filter(|&v| v > 0) {
        *started_at = Some(started_at.map_or(s, |prev| prev.min(s)));
    }
    if let Some(e) = end.or(start).filter(|&v| v > 0) {
        *ended_at = Some(ended_at.map_or(e, |prev| prev.max(e)));
    }
}

/// Stable virtual-row key for a top-level transcript item.
#[must_use]
pub fn item_row_key(item: &TimelineItem) -> String {
    match item {
        TimelineItem::User(_) => format!("{}-row", item.key()),
        TimelineItem::Continued { key, .. } => format!("turn-{key}-continued"),
        _ => item.key().to_owned(),
    }
}

/// Search or URI jump destination and disclosures required to reveal it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageTarget {
    pub selector: String,
    pub folds: [Option<String>; 3],
}

/// Resolves a committed entry id to its virtual row selector and disclosures.
#[must_use]
pub fn message_row(
    transcript: &Transcript,
    entry: viz_client::protocol::EntryId,
) -> Option<MessageTarget> {
    let key = transcript.message_row(entry)?;
    turn_specs(transcript).into_iter().find_map(|turn| {
        let mut group_seq = 0usize;
        let mut inside_group = false;
        for (item, _) in turn_items(transcript, turn.start, turn.end) {
            let is_work = matches!(item, TimelineItem::Thinking { .. })
                || matches!(
                    item,
                    TimelineItem::Tool(tool)
                        if tool.record.review.is_none() || tool.status == ToolBadge::Failed
                );
            if is_work {
                if !inside_group {
                    inside_group = true;
                }
            } else if inside_group
                && matches!(
                    item,
                    TimelineItem::Text { .. }
                        | TimelineItem::Plan(_)
                        | TimelineItem::Media(_)
                        | TimelineItem::Compaction(_)
                )
            {
                inside_group = false;
                group_seq += 1;
            }
            if key != item.key() && key.strip_suffix("-row") != Some(item.key()) {
                continue;
            }
            let mut folds = [None, None, None];
            let selector = match item {
                TimelineItem::User(_) | TimelineItem::TaskResult(_) => item_row_key(item),
                TimelineItem::Compaction(_) => {
                    folds[0] = Some(format!("{key}-summary"));
                    key.to_owned()
                }
                TimelineItem::Text { .. } => key.to_owned(),
                TimelineItem::Thinking { .. } | TimelineItem::Tool(_) => {
                    folds[0] = Some(format!("{}-fold", turn.key));
                    folds[1] = Some(format!("{}-wg-{group_seq}", turn.key));
                    if matches!(item, TimelineItem::Thinking { .. }) {
                        folds[2] = Some(key.to_owned());
                    }
                    key.to_owned()
                }
                _ => return None,
            };
            return Some(MessageTarget { selector, folds });
        }
        None
    })
}
