//! Turn-grouped chat timeline: right-aligned user bubbles, canvas assistant
//! prose with horizontal-rule Markdown tables and framed code blocks, live
//! Working header and Completed Turn Fold, grouped `WorkLog` with tool
//! inspectors, subagent cards, `ProposedPlanCard`, system
//! dividers, and a floating jump-to-latest button.

pub mod ansi;
mod assistant_row;
mod diff_card;
mod dividers;
mod empty;
pub mod file_preview;
mod fold;
mod inspector;
mod markdown;
mod ops;
mod plan_card;
mod search_card;
mod status_line;
mod subagents;
mod task_result;
mod user_row;
mod work_log;

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash as _, Hasher as _},
    ops::Range,
};

use rune::{El, ScrollFade, ScrollSpec, Tx, col, icon, row, text};
use rune_kit::{ScrollBar, ScrollBarStyle, diff::FileDiff};
use viz_client::{
    protocol::{PromptAttachment, RunStatus, StopReason, ToolDiff, limits},
    triage::{Attention, ThreadTriage as _},
};

use self::{
    user_row::StackPos,
    work_log::{EntryDetail, WorkEntry},
};
use crate::{
    app::{Desktop, motion_switch},
    motion,
    state::{
        Model, ProjectedTurn, StreamItem, TimelineItem, ToolRow, Transcript, TurnSegment,
        item_by_index, stream_items, stream_len, turn_specs_from,
    },
    theme::{
        EMPTY_TOP, HAIRLINE, ICON_SMALL, RADIUS_PILL, READING_INSET, READING_WIDTH, S4, S6, S8,
        S12, S16, S24, S32, Size, Theme,
    },
    ui,
};

/// Press handler toggling timeline fold `key`, keeping `anchor` steady.
fn toggle_fold(
    key: String,
    default_open: bool,
    anchor: Option<String>,
) -> impl Fn(&mut Desktop, &mut Tx) + 'static {
    move |desktop: &mut Desktop, tx: &mut Tx| {
        desktop.timeline_toggle_fold(&key, default_open, anchor.clone(), Some(tx));
    }
}

/// Constrains a direct child of the timeline's flat growth stack to the
/// centered reading lane width.
pub fn lane(child: El) -> El {
    child.w_full().max_w(READING_WIDTH)
}

/// Distance in points from the scroll bottom before showing
/// [`scroll_to_end_button`].
const FAR_FROM_BOTTOM_PX: f32 = 120.0;

/// Typed identity for every row in the timeline's flat virtual growth stack.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RowKey {
    UserRow(String),
    ContinuedRow(String),
    Item(String),
    Prose(String),
    LiveWorking(String),
    WorkFold(String),
    WorkGroupHeader(String),
    WorkEntry(String),
    WorkToolInspector(String),
    WorkThoughtInspector(String),
    WorkThoughtPreview(String),
    TurnTrailer(String),
    BareWorking,
    StatusLines,
}

impl RowKey {
    fn to_element_key(&self) -> String {
        match self {
            Self::UserRow(key) => format!("{key}-row"),
            Self::ContinuedRow(key) => format!("{key}-continue-row"),
            Self::Item(key)
            | Self::Prose(key)
            | Self::WorkGroupHeader(key)
            | Self::WorkEntry(key) => key.clone(),
            Self::LiveWorking(turn) => format!("{turn}-working"),
            Self::WorkFold(turn) => format!("{turn}-fold"),
            Self::WorkToolInspector(key) => format!("{key}-inspector"),
            Self::WorkThoughtInspector(key) => format!("{key}-thought-detail"),
            Self::WorkThoughtPreview(key) => format!("{key}-live-preview"),
            Self::TurnTrailer(turn) => format!("{turn}-trailer"),
            Self::BareWorking => "working-bare".to_owned(),
            Self::StatusLines => "thread-status-lines".to_owned(),
        }
    }
}

/// Everything [`TimelineRows`] is derived from; rows rebuild only when one of
/// these changes.
#[derive(Clone, PartialEq, Eq)]
struct RowInputs {
    /// Active connection epoch, page, and transcript instance; a change
    /// forces a full reset.
    epoch: u64,
    page: String,
    transcript_instance: Option<u64>,
    committed_full_rev: u64,
    committed_append_rev: u64,
    live_rev: u64,
    fold_rev: u64,
    busy: bool,
    has_status: bool,
}

impl RowInputs {
    fn of(model: &Model) -> Self {
        let transcript = model.transcript();
        Self {
            epoch: model.connection.epoch,
            page: model.timeline_page_key(),
            transcript_instance: transcript.map(|transcript| transcript.instance),
            committed_full_rev: transcript.map_or(0, |transcript| transcript.committed_full_rev),
            committed_append_rev: transcript
                .map_or(0, |transcript| transcript.committed_append_rev),
            live_rev: transcript.map_or(0, |transcript| transcript.live_rev),
            fold_rev: model.timeline.fold_rev,
            busy: model.busy(),
            has_status: status_line::has_timeline_status(model),
        }
    }

    fn same_scope(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.page == other.page
            && self.transcript_instance == other.transcript_instance
    }
}

/// Indexed timeline rows maintained incrementally across state transitions:
/// settled committed prefix turns stay untouched while live streaming tokens or
/// tail appends update only the trailing turn and bookends.
#[derive(Default)]
pub struct TimelineRows {
    inputs: Option<RowInputs>,
    /// Bumped on every rebuild so the virtual list re-renders.
    version: u64,
    index: RowIndex,
    tool_diffs: ToolDiffs,
}

impl TimelineRows {
    /// The [`FileDiff`] for `tool_key`'s `index`-th diff, if computed from
    /// exactly `diff`.
    pub(super) fn tool_diff(
        &self,
        tool_key: &str,
        index: usize,
        diff: &ToolDiff,
    ) -> Option<&FileDiff> {
        let computed = self.tool_diffs.0.get(tool_key)?.get(index)?;
        (computed.wire == *diff).then_some(&computed.file)
    }

    /// Synchronizes the rows incrementally after a state transition:
    /// - Skips all work when no timeline-visible state changed.
    /// - Rebuilds only the live tail turn and bookends on streaming token
    ///   deltas or tail-only committed appends, leaving settled prefix turns
    ///   untouched.
    /// - Rebuilds only row visibility (skipping turn projection and diffing) on
    ///   fold toggles.
    pub fn sync(desktop: &mut Desktop) {
        let inputs = RowInputs::of(&desktop.model);
        let previous = desktop.widgets.timeline_rows.inputs.as_ref();
        if previous == Some(&inputs) {
            return;
        }
        let same_scope = previous.is_some_and(|previous| previous.same_scope(&inputs));
        let same_full = same_scope
            && previous
                .is_some_and(|previous| previous.committed_full_rev == inputs.committed_full_rev);
        let same_committed = same_full
            && previous.is_some_and(|previous| {
                previous.committed_append_rev == inputs.committed_append_rev
            });
        let same_live = previous.is_some_and(|previous| {
            previous.live_rev == inputs.live_rev
                && previous.busy == inputs.busy
                && previous.has_status == inputs.has_status
        });
        let same_folds = previous.is_some_and(|previous| previous.fold_rev == inputs.fold_rev);

        let mut index = std::mem::take(&mut desktop.widgets.timeline_rows.index);
        let mut tool_diffs = std::mem::take(&mut desktop.widgets.timeline_rows.tool_diffs);
        let has_status = inputs.has_status;
        if let Some(transcript) = desktop.model.transcript() {
            if !same_scope {
                tool_diffs = ToolDiffs::default();
            }
            if !same_full || transcript.acp_start < index.prefix_item_end() {
                index.rebuild_all(desktop, transcript, has_status);
                tool_diffs.rebuild(transcript);
            } else if same_committed && same_live {
                index.rebuild_rows_for_folds(desktop, transcript, has_status);
            } else {
                if !same_folds {
                    index.rebuild_rows_for_folds(desktop, transcript, has_status);
                }
                let start = index.reindex_from_tail(desktop, transcript, has_status);
                tool_diffs.refresh_from(transcript, start);
            }
        } else {
            tool_diffs = ToolDiffs::default();
            index = RowIndex::default();
            let mut builder = RowBuilder::new(desktop, None);
            builder.push_bookends(has_status);
            index.tail_rows = builder.rows;
        }

        let rows = &mut desktop.widgets.timeline_rows;
        rows.inputs = Some(inputs);
        rows.version = rows.version.wrapping_add(1);
        rows.index = index;
        rows.tool_diffs = tool_diffs;
    }
}

/// A tool row's [`FileDiff`] with the wire diff it was computed from.
struct ComputedDiff {
    wire: ToolDiff,
    file: FileDiff,
}

/// [`FileDiff`]s for tool rows in the active transcript, keyed by tool row
/// key. A file is recomputed only when its wire diff changes, compared by
/// content: the server revises tool entries in place, so sizes or status alone
/// would serve a stale diff.
#[derive(Default)]
struct ToolDiffs(HashMap<String, Vec<ComputedDiff>>);

impl ToolDiffs {
    /// Recomputes diffs for tool rows from stream index `start` on.
    fn refresh_from(&mut self, transcript: &Transcript, start: usize) {
        let mut previous = HashMap::new();
        for (_, item) in stream_items(transcript, start..stream_len(transcript)) {
            if let TimelineItem::Tool(tool) = item
                && let Some(old) = self.0.remove(&tool.key)
            {
                previous.insert(tool.key.clone(), old);
            }
        }
        self.insert_from(transcript, start, previous);
    }

    /// Recomputes every tool row's diffs, dropping rows that left the
    /// transcript.
    fn rebuild(&mut self, transcript: &Transcript) {
        let previous = std::mem::take(&mut self.0);
        self.insert_from(transcript, 0, previous);
    }

    fn insert_from(
        &mut self,
        transcript: &Transcript,
        start: usize,
        mut previous: HashMap<String, Vec<ComputedDiff>>,
    ) {
        for (_, item) in stream_items(transcript, start..stream_len(transcript)) {
            if let TimelineItem::Tool(tool) = item
                && tool.record.diffs().next().is_some()
            {
                let reuse = previous.remove(&tool.key).unwrap_or_default();
                self.0.insert(tool.key.clone(), computed_diffs(tool, reuse));
            }
        }
    }
}

/// `tool`'s file diffs, reusing each entry of `previous` whose wire diff is
/// unchanged.
fn computed_diffs(tool: &ToolRow, previous: Vec<ComputedDiff>) -> Vec<ComputedDiff> {
    let mut previous = previous.into_iter();
    let mut diffs = Vec::new();
    for wire in tool.record.diffs() {
        match previous.next() {
            Some(computed) if computed.wire == *wire => diffs.push(computed),
            Some(_) | None => diffs.push(ComputedDiff {
                wire: wire.clone(),
                file: diff_card::projected_diff(wire),
            }),
        }
    }
    diffs
}

/// One settled turn in [`RowIndex::prefix_turns`] paired with the starting
/// offset of its rows inside [`RowIndex::prefix_rows`].
struct PrefixTurn {
    turn: ProjectedTurn,
    row_start: usize,
}

#[derive(Default)]
struct RowIndex {
    /// Settled committed turns strictly before the final (potentially live)
    /// turn.
    prefix_turns: Vec<PrefixTurn>,
    /// Flat rows for `prefix_turns`.
    prefix_rows: Vec<RowSpec>,
    /// Final turn (may contain live `acp_partial` entries or receive new
    /// committed appends).
    tail_turn: Option<ProjectedTurn>,
    /// Flat rows for `tail_turn` + bookends (`BareWorking`,
    /// `StatusLines`).
    tail_rows: Vec<RowSpec>,
}

struct RowSpec {
    key: RowKey,
    kind: RowKind,
}

/// Identifies a turn inside [`RowIndex`] without copying strings or scanning.
#[derive(Clone, Copy)]
enum TurnSlot {
    Prefix(usize),
    /// The trailing turn, the only one that can be live.
    Tail,
}

/// How a work row moves with its turn's completed fold.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkMotion {
    /// Inside the turn's collapsible fold: glides open and shut with it.
    InFold,
    /// Outside any fold: a live row that arrives whole.
    Standalone,
}

impl WorkMotion {
    fn apply(self, row: El) -> El {
        match self {
            Self::InFold => motion::fold_row(row),
            Self::Standalone => row.arrives_whole(),
        }
    }
}

#[derive(Clone, Copy)]
enum RowKind {
    /// A prompt, task result, plan, media, or compaction card.
    Item {
        index: usize,
        stack: StackPos,
    },
    /// A user-requested continuation prompt.
    Continue(usize),
    /// Assistant prose; `streaming` only for the trailing live item.
    Prose(StreamItem),
    LiveWorkingHeader(TurnSlot),
    WorkFoldHeader(TurnSlot),
    WorkGroupHeader {
        slot: TurnSlot,
        segment: usize,
        default_open: bool,
        motion: WorkMotion,
    },
    WorkEntry {
        at: StreamItem,
        motion: WorkMotion,
    },
    WorkInspector(StreamItem),
    WorkThoughtPreview(usize),
    TurnTrailer(TurnSlot),
    BareWorking,
    StatusLines,
}

impl RowKind {
    /// The transcript item a row renders, for hydration and image loading.
    const fn item_index(self) -> Option<usize> {
        match self {
            Self::Item { index, .. } => Some(index),
            Self::WorkEntry { at, .. } | Self::WorkInspector(at) => Some(at.index),
            Self::Continue(_)
            | Self::Prose(_)
            | Self::LiveWorkingHeader(_)
            | Self::WorkFoldHeader(_)
            | Self::WorkGroupHeader { .. }
            | Self::WorkThoughtPreview(_)
            | Self::TurnTrailer(_)
            | Self::BareWorking
            | Self::StatusLines => None,
        }
    }
}

impl RowIndex {
    const fn len(&self) -> usize {
        self.prefix_rows.len() + self.tail_rows.len()
    }

    fn get(&self, index: usize) -> Option<&RowSpec> {
        if index < self.prefix_rows.len() {
            self.prefix_rows.get(index)
        } else {
            self.tail_rows.get(index - self.prefix_rows.len())
        }
    }

    /// Row indices of `range` that exist.
    fn clamp(&self, range: Range<usize>) -> Range<usize> {
        range.start.min(self.len())..range.end.min(self.len())
    }

    fn prefix_item_end(&self) -> usize {
        self.prefix_turns
            .last()
            .map_or(0, |prefix| prefix.turn.spec.items.end)
    }

    fn turn(&self, slot: TurnSlot) -> Option<&ProjectedTurn> {
        match slot {
            TurnSlot::Prefix(index) => self.prefix_turns.get(index).map(|prefix| &prefix.turn),
            TurnSlot::Tail => self.tail_turn.as_ref(),
        }
    }

    fn rebuild_all(&mut self, desktop: &Desktop, transcript: &Transcript, has_status: bool) {
        *self = Self::default();
        self.reindex_from_tail(desktop, transcript, has_status);
    }

    /// Rebuilds rows from existing pre-projected turns after a fold toggle
    /// without re-scanning transcript items, changed files, or tool diffs.
    fn rebuild_rows_for_folds(
        &mut self,
        desktop: &Desktop,
        transcript: &Transcript,
        has_status: bool,
    ) {
        let mut prefix = RowBuilder::new(desktop, Some(transcript));
        for (turn_index, entry) in self.prefix_turns.iter_mut().enumerate() {
            entry.row_start = prefix.rows.len();
            prefix.push_turn(&entry.turn, TurnSlot::Prefix(turn_index));
        }
        self.prefix_rows = prefix.rows;
        let mut tail = RowBuilder::new(desktop, Some(transcript));
        if let Some(turn) = &self.tail_turn {
            tail.push_turn(turn, TurnSlot::Tail);
        }
        tail.push_bookends(has_status);
        self.tail_rows = tail.rows;
    }

    /// Re-indexes only from [`Self::prefix_item_end`] onward, promoting any
    /// newly settled turns into [`Self::prefix_turns`] / [`Self::prefix_rows`]
    /// and rebuilding only [`Self::tail_turn`] / [`Self::tail_rows`].
    ///
    /// Returns the first re-indexed item so callers refresh tool diffs only
    /// for newly indexed items.
    fn reindex_from_tail(
        &mut self,
        desktop: &Desktop,
        transcript: &Transcript,
        has_status: bool,
    ) -> usize {
        let model = &desktop.model;
        let history_len = transcript.displayed_history().len();
        while self.prefix_item_end() > history_len {
            let Some(popped) = self.prefix_turns.pop() else {
                break;
            };
            self.prefix_rows.truncate(popped.row_start);
        }
        let start = self.prefix_item_end();
        let mut specs = turn_specs_from(transcript, start);
        let tail_spec = specs.pop();
        let mut prefix = RowBuilder::new(desktop, Some(transcript));
        prefix.rows = std::mem::take(&mut self.prefix_rows);
        for spec in specs {
            let turn = ProjectedTurn::build(model, transcript, spec, false);
            let row_start = prefix.rows.len();
            prefix.push_turn(&turn, TurnSlot::Prefix(self.prefix_turns.len()));
            self.prefix_turns.push(PrefixTurn { turn, row_start });
        }
        self.prefix_rows = prefix.rows;
        let mut tail = RowBuilder::new(desktop, Some(transcript));
        self.tail_turn = tail_spec.map(|spec| {
            let turn = ProjectedTurn::build(model, transcript, spec, true);
            tail.push_turn(&turn, TurnSlot::Tail);
            turn
        });
        tail.push_bookends(has_status);
        self.tail_rows = tail.rows;
        start
    }

    fn build(&self, desktop: &Desktop, index: usize, theme: &'static Theme) -> El {
        let Some(spec) = self.get(index) else {
            return rune::el();
        };
        let transcript = desktop.model.transcript();
        let item =
            |index: usize| transcript.and_then(|transcript| item_by_index(transcript, index));
        let work_entry = |index: usize| item(index).and_then(WorkEntry::of);
        match spec.kind {
            RowKind::BareWorking => lane(bare_working(theme)),
            RowKind::StatusLines => status_lines(desktop, theme),
            RowKind::Item { index, stack } => {
                item(index).map_or_else(rune::el, |item| render_item(desktop, item, stack, theme))
            }
            RowKind::Continue(index) => item(index).map_or_else(rune::el, |item| {
                lane(user_row::continue_prompt(desktop, item.key(), theme).pb(S4))
            }),
            RowKind::Prose(at) => item(at.index).map_or_else(rune::el, |item| {
                prose_row(desktop, item, at.streaming, theme)
            }),
            RowKind::LiveWorkingHeader(slot) => self.turn(slot).map_or_else(rune::el, |turn| {
                fold::live_working_header(desktop, turn, theme)
            }),
            RowKind::WorkFoldHeader(slot) => self.turn(slot).map_or_else(rune::el, |turn| {
                fold::completed_fold_header(desktop, turn, theme)
            }),
            RowKind::TurnTrailer(slot) => {
                self.turn(slot)
                    .zip(transcript)
                    .map_or_else(rune::el, |(turn, transcript)| {
                        let is_latest = matches!(slot, TurnSlot::Tail);
                        turn_trailer(desktop, transcript, turn, is_latest, theme)
                    })
            }
            RowKind::WorkGroupHeader {
                slot,
                segment,
                default_open,
                motion,
            } => self
                .turn(slot)
                .and_then(|turn| turn.work_group(segment))
                .map_or_else(rune::el, |group| {
                    let header =
                        work_log::work_group_header_row(desktop, group, default_open, theme);
                    match motion {
                        WorkMotion::InFold => motion::fold_row(header),
                        WorkMotion::Standalone => header,
                    }
                }),
            RowKind::WorkEntry { at, motion } => work_entry(at.index)
                .map_or_else(rune::el, |entry| {
                    motion.apply(entry.header_row(desktop, at.streaming, theme))
                }),
            RowKind::WorkInspector(at) => work_entry(at.index).map_or_else(rune::el, |entry| {
                entry.inspector_row(desktop, at.streaming, theme)
            }),
            RowKind::WorkThoughtPreview(index) => {
                work_entry(index).map_or_else(rune::el, |entry| entry.preview_row(theme))
            }
        }
    }
}

/// Appends the flat rows of whole turns and the trailing bookends.
struct RowBuilder<'a> {
    desktop: &'a Desktop,
    transcript: Option<&'a Transcript>,
    rows: Vec<RowSpec>,
}

impl<'a> RowBuilder<'a> {
    const fn new(desktop: &'a Desktop, transcript: Option<&'a Transcript>) -> Self {
        Self {
            desktop,
            transcript,
            rows: Vec::new(),
        }
    }

    fn push(&mut self, key: RowKey, kind: RowKind) {
        self.rows.push(RowSpec { key, kind });
    }

    fn item(&self, index: usize) -> Option<&'a TimelineItem> {
        item_by_index(self.transcript?, index)
    }

    /// The working indicator for a busy thread with nothing in its transcript
    /// yet, and the thread status lines.
    fn push_bookends(&mut self, has_status: bool) {
        let empty = self.transcript.is_none_or(|transcript| {
            transcript.items.is_empty() && transcript.acp_partial.is_empty()
        });
        if empty && self.desktop.model.busy() {
            self.push(RowKey::BareWorking, RowKind::BareWorking);
        }
        if has_status {
            self.push(RowKey::StatusLines, RowKind::StatusLines);
        }
    }

    fn push_turn(&mut self, turn: &ProjectedTurn, slot: TurnSlot) {
        // 1. Leading prompt / continuation / task-result rows.
        self.push_leading_rows(turn.spec.items.clone());

        // 2. Outer turn activity header (`Working for Xs` or `Worked for 22m
        //    ∨`).
        let fold_open = if turn.is_live() {
            self.push(
                RowKey::LiveWorking(turn.spec.key.clone()),
                RowKind::LiveWorkingHeader(slot),
            );
            true
        } else if turn.has_work() {
            self.push(
                RowKey::WorkFold(turn.spec.key.clone()),
                RowKind::WorkFoldHeader(slot),
            );
            self.desktop
                .model
                .is_fold_open(&turn.fold_key(), turn.fold_default_open())
        } else {
            false
        };

        // 3. Interleaved chronological segments: work groups, assistant prose,
        //    plans, media, compaction.
        for (segment_index, segment) in turn.segments.iter().enumerate() {
            self.push_segment(turn, slot, segment_index, segment, fold_open);
        }

        // 4. Turn trailer: non-default status dividers, error banners, and
        //    footer.
        if !turn.statuses.is_empty() || !turn.notices.is_empty() || turn.end.is_some() {
            self.push(
                RowKey::TurnTrailer(turn.spec.key.clone()),
                RowKind::TurnTrailer(slot),
            );
        }
    }

    fn push_leading_rows(&mut self, items: Range<usize>) {
        let Some(transcript) = self.transcript else {
            return;
        };
        let user_count = stream_items(transcript, items.clone())
            .filter(|(_, item)| matches!(item, TimelineItem::User(_)))
            .count();
        let mut users = 0;
        for (at, item) in stream_items(transcript, items) {
            if let TimelineItem::User(user) = item {
                users += 1;
                let stack = StackPos::of(users, user_count);
                self.push(
                    RowKey::UserRow(user.key.clone()),
                    RowKind::Item {
                        index: at.index,
                        stack,
                    },
                );
            } else if let TimelineItem::TaskResult(result) = item {
                self.push(
                    RowKey::Item(result.key.clone()),
                    RowKind::Item {
                        index: at.index,
                        stack: StackPos::Single,
                    },
                );
            } else if let TimelineItem::Continued { key, resumed: true } = item {
                self.push(
                    RowKey::ContinuedRow(key.clone()),
                    RowKind::Continue(at.index),
                );
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one segment fold keeps coalescing and live-row replacement rules together"
    )]
    fn push_segment(
        &mut self,
        turn: &ProjectedTurn,
        slot: TurnSlot,
        segment_index: usize,
        segment: &TurnSegment,
        fold_open: bool,
    ) {
        let live = turn.is_live();
        match segment {
            TurnSegment::Work(group) => {
                let single_group = turn.work.groups == 1;
                if !live && single_group && !fold_open {
                    return;
                }
                let default_open = if live {
                    group.live || single_group || group.items.len() <= 3
                } else {
                    fold_open
                };
                let motion = if !live && single_group {
                    WorkMotion::InFold
                } else {
                    WorkMotion::Standalone
                };
                self.push(
                    RowKey::WorkGroupHeader(group.key.clone()),
                    RowKind::WorkGroupHeader {
                        slot,
                        segment: segment_index,
                        default_open,
                        motion,
                    },
                );
                if self.desktop.model.is_fold_open(&group.key, default_open) {
                    for &at in &group.items {
                        self.push_work_entry(at, live);
                    }
                }
            }
            TurnSegment::Prose(at) => {
                let Some((transcript, item)) = self.transcript.zip(self.item(at.index)) else {
                    return;
                };
                // Only the trailing partial item can still receive tokens. A
                // streaming growth row holds back part of its last line under
                // the feathered edge (`stream_height_lag`), so marking earlier
                // prose in a live run as streaming would leave its last line
                // clipped and unscrollable until the run commits.
                let trailing = at.index + 1 == stream_len(transcript);
                self.push(
                    RowKey::Prose(item.key().to_owned()),
                    RowKind::Prose(StreamItem {
                        index: at.index,
                        streaming: at.streaming && trailing,
                    }),
                );
            }
            TurnSegment::Plan(index)
            | TurnSegment::Media(index)
            | TurnSegment::SessionMessage(index)
            | TurnSegment::Compaction(index) => {
                if let Some(item) = self.item(*index) {
                    self.push(
                        RowKey::Item(item.key().to_owned()),
                        RowKind::Item {
                            index: *index,
                            stack: StackPos::Single,
                        },
                    );
                }
            }
        }
    }

    /// Pushes a work entry's header and, when shown, its detail row.
    fn push_work_entry(&mut self, at: StreamItem, turn_live: bool) {
        let Some(item) = self.item(at.index) else {
            return;
        };
        let Some(entry) = WorkEntry::of(item) else {
            return;
        };
        let motion = if turn_live && entry.is_live(at.streaming) {
            WorkMotion::Standalone
        } else {
            WorkMotion::InFold
        };
        let key = item.key().to_owned();
        self.push(
            RowKey::WorkEntry(key.clone()),
            RowKind::WorkEntry { at, motion },
        );
        match entry.detail(self.desktop, at.streaming) {
            Some(EntryDetail::ToolInspector) => {
                self.push(RowKey::WorkToolInspector(key), RowKind::WorkInspector(at));
            }
            Some(EntryDetail::ThoughtInspector) => {
                self.push(
                    RowKey::WorkThoughtInspector(key),
                    RowKind::WorkInspector(at),
                );
            }
            Some(EntryDetail::ThoughtPreview) => {
                self.push(
                    RowKey::WorkThoughtPreview(key),
                    RowKind::WorkThoughtPreview(at.index),
                );
            }
            None => {}
        }
    }
}

fn status_lines(desktop: &Desktop, theme: &Theme) -> El {
    status_line::timeline_status(desktop, theme).map_or_else(
        || lane(rune::el().key("thread-status-lines").h(0.0).a11y_hidden()),
        lane,
    )
}

fn reaction_chips(desktop: &Desktop, item: &TimelineItem, theme: &Theme) -> Option<El> {
    let mut reactions = desktop.model.transcript()?.reactions(item).peekable();
    reactions.peek()?;
    let mut chips = row().w_full().flex_wrap().gap(S4);
    if matches!(item, TimelineItem::User(_)) {
        chips = chips.justify_end();
    }
    for reaction in reactions {
        chips = chips.child(
            row()
                .radius(RADIUS_PILL)
                .fill(theme.surface_recessed)
                .px(S8)
                .py(crate::theme::S2)
                .child(
                    text(viz_transcript::present::reaction_label(reaction))
                        .font(theme.small)
                        .color(theme.muted),
                ),
        );
    }
    Some(chips)
}

/// Assistant prose; settled prose is memoized on everything it renders from.
fn prose_row(desktop: &Desktop, item: &TimelineItem, streaming: bool, theme: &'static Theme) -> El {
    let TimelineItem::Text {
        key, text: source, ..
    } = item
    else {
        return rune::el();
    };
    if streaming {
        return lane(assistant_row::prose(desktop, key, source, true, theme).pb(S4));
    }
    let timeline = &desktop.model.timeline;
    let copied = timeline
        .copied_key
        .as_deref()
        .is_some_and(|open_key| open_key.starts_with(key.as_str()));
    let mut wrapped = DefaultHasher::new();
    for wrapped_key in &timeline.wrapped_code {
        if wrapped_key.starts_with(key.as_str()) {
            wrapped_key.hash(&mut wrapped);
        }
    }
    let cwd = desktop
        .model
        .thread_state()
        .map_or("", |state| state.cwd.as_str());
    let prose = rune::memo(
        key.as_str(),
        (
            theme.kit.dark,
            copied,
            wrapped.finish(),
            cwd.len(),
            source.len(),
        ),
        || lane(assistant_row::prose(desktop, key, source, false, theme).pb(S4)),
    );
    match reaction_chips(desktop, item, theme) {
        Some(chips) => lane(col().child(prose).child(chips.pb(S4))),
        None => prose,
    }
}

/// Hash of everything rows render from beyond [`TimelineRows::version`], so the
/// virtual list re-renders when any of it changes.
fn render_version(desktop: &Desktop, theme: &Theme) -> u64 {
    let model = &desktop.model;
    let mut hasher = DefaultHasher::new();
    desktop.widgets.timeline_rows.version.hash(&mut hasher);
    theme.kit.dark.hash(&mut hasher);
    model.timeline.copied_key.hash(&mut hasher);
    model.timeline.open_plan_menu.hash(&mut hasher);
    model.timeline.wrapped_code.len().hash(&mut hasher);
    for key in &model.timeline.wrapped_code {
        key.hash(&mut hasher);
    }
    desktop.widgets.open_thread_media.len().hash(&mut hasher);
    std::mem::discriminant(model.core.link()).hash(&mut hasher);
    if let Some(selected) = model.selection.selected() {
        if let Some(summary) = model.summary(selected) {
            std::mem::discriminant(&summary.shelf()).hash(&mut hasher);
        }
        for task in model.delegated() {
            if task.parent == selected
                && matches!(task.status, RunStatus::Running | RunStatus::Queued)
            {
                task.id.hash(&mut hasher);
                std::mem::discriminant(&task.status).hash(&mut hasher);
                task.open_thread().hash(&mut hasher);
            }
        }
        for thread in model.core.workspace().threads() {
            if thread.parent == Some(selected) && thread.attention() == Some(Attention::Question) {
                thread.id.hash(&mut hasher);
            }
        }
    }
    if model.busy() {
        (model.clock_ms() / 500).hash(&mut hasher);
    }
    hasher.finish()
}

fn build_rows(desktop: &Desktop, theme: &'static Theme) -> El {
    let count = desktop.widgets.timeline_rows.index.len();
    let version = render_version(desktop, theme);
    motion::fold_container(
        col()
            .key("timeline-turns")
            .w_full()
            .px(READING_INSET)
            .items_center()
            .min_h(0.0)
            .pt(S24)
            .pb(S32),
    )
    .child_exit(motion::fade(motion::SETTLE_PAIR))
    .virtual_rows(
        count,
        84.0,
        |desktop: &Desktop, i| {
            desktop
                .widgets
                .timeline_rows
                .index
                .get(i)
                .map_or_else(
                    || format!("row-missing-{i}"),
                    |row| row.key.to_element_key(),
                )
                .into()
        },
        move |desktop: &Desktop, i| desktop.widgets.timeline_rows.index.build(desktop, i, theme),
    )
    .virtual_rows_version(version)
    .on_visible_rows(visible_rows)
}

/// Pages in earlier history near the top, loads visible images, and hydrates
/// visible trimmed entries whose disclosure is open. Returns whether anything
/// was requested.
fn visible_rows(desktop: &mut Desktop, range: Range<usize>) -> bool {
    if range.is_empty() || !desktop.model.connected() {
        return false;
    }
    let paging = range.start <= 2
        && desktop
            .model
            .transcript()
            .is_some_and(|transcript| transcript.before.is_some())
        && desktop.model.history_request().is_none();
    if paging {
        desktop.timeline_load_earlier();
    }
    let images = visible_images(desktop, range.clone());
    if !images.is_empty() {
        desktop.timeline_load_images(images);
    }
    let requests = hydration_requests(desktop, range);
    if requests.is_empty() {
        paging
    } else {
        desktop.timeline_hydrate_entries(requests);
        true
    }
}

/// Trimmed entries in visible rows that are open and small enough to hydrate
/// automatically, keyed by their item key.
fn hydration_requests(
    desktop: &Desktop,
    range: Range<usize>,
) -> Vec<(String, viz_client::protocol::EntryId)> {
    let model = &desktop.model;
    let (Some(transcript), Some(thread)) = (model.transcript(), model.selection.selected()) else {
        return Vec::new();
    };
    let index = &desktop.widgets.timeline_rows.index;
    let mut seen = HashSet::new();
    let mut requests = Vec::new();
    for row in index.clamp(range) {
        let Some(item_index) = index.get(row).and_then(|spec| spec.kind.item_index()) else {
            continue;
        };
        let Some(item) = item_by_index(transcript, item_index) else {
            continue;
        };
        let Some((entry, full)) = item.partial_entry() else {
            continue;
        };
        let open = if let TimelineItem::User(user) = item {
            model.is_fold_open(&format!("{}-full", user.key), false)
        } else if let TimelineItem::Tool(tool) = item {
            model.is_fold_open(&tool.key, false)
        } else {
            matches!(
                item,
                TimelineItem::Plan(_)
                    | TimelineItem::Compaction(_)
                    | TimelineItem::SessionMessage(_)
                    | TimelineItem::TaskResult(_)
            )
        };
        if open
            && full <= limits::AUTO_HYDRATE_ENTRY_BYTES
            && !model.connection.live.has_entry_fetch(thread, entry)
            && seen.insert(entry)
        {
            requests.push((item.key().to_owned(), entry));
        }
    }
    requests
}

/// Image attachment ids of visible prompts with no decoded image, marking
/// decoded ones as recently seen so the bounded image cache keeps them.
fn visible_images(desktop: &mut Desktop, range: Range<usize>) -> Vec<PromptAttachment> {
    let Some(thread) = desktop.model.selection.selected() else {
        return Vec::new();
    };
    let media = &mut desktop.widgets.open_thread_media;
    media.sync(desktop.model.active_env_key(), Some(thread));
    let Some(transcript) = desktop.model.transcript() else {
        return Vec::new();
    };
    let index = &desktop.widgets.timeline_rows.index;
    let mut missing = Vec::new();
    for row in index.clamp(range) {
        let Some(RowSpec {
            kind: RowKind::Item { index: item, .. },
            ..
        }) = index.get(row)
        else {
            continue;
        };
        let Some(TimelineItem::User(user)) = item_by_index(transcript, *item) else {
            continue;
        };
        for attachment in user.prompt.attachments() {
            if attachment.mime.starts_with("image/") && !media.touch(&attachment.id) {
                missing.push(attachment);
            }
        }
    }
    missing
}

/// The scrolling timeline with a floating jump-to-latest pill and
/// empty, loading, or offline content when applicable.
#[expect(
    clippy::too_many_lines,
    reason = "the timeline composes its rows, virtualization, and overlays as one tree"
)]
pub fn timeline(desktop: &Desktop, theme: &'static Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    let thread = model.transcript();
    plan_card::mount_menu(desktop, theme, layer);
    let has_status = status_line::has_timeline_status(model);
    let is_empty = thread.is_none_or(|thread| thread.items.is_empty() && thread.before.is_none())
        && !model.busy()
        && !has_status
        && crate::state::requests::pending(model).next().is_none();

    let body = if model.is_loading() && model.connected() {
        ui::reading(empty::loading(theme))
            .key("timeline-body")
            .min_h(0.0)
            .pt(S24)
            .pb(S32)
    } else if is_empty {
        ui::reading(empty::empty_state(desktop, theme).pt(EMPTY_TOP))
            .key("timeline-body")
            .min_h(0.0)
            .pt(S24)
            .pb(S32)
    } else {
        build_rows(desktop, theme)
    };

    let page = model.timeline_page_key();
    let switch = motion_switch(model.selection.switch);

    let mut scroll = col()
        .key(page)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .transition(switch.enter(motion::TRAVEL_PANE))
        .scroll(ScrollSpec {
            stick_bottom: !model.detached(),
        })
        .scroll_fade(ScrollFade::strength(S24).linear())
        .scroll_anchor()
        .on_far_from_bottom_if(
            FAR_FROM_BOTTOM_PX,
            None,
            |desktop: &mut Desktop, far: bool| {
                if desktop.model.timeline.far_from_bottom == far {
                    return false;
                }
                desktop.timeline_set_far_from_bottom(far);
                true
            },
        )
        .child(body)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit));
    if model.detached() {
        scroll = scroll.on_at_bottom_if(detached_bottom);
    }
    if switch == motion::Switch::Fade {
        scroll = scroll.enter_delay(motion::TITLE_ENTER_DELAY);
    }

    let jump_pill = ((model.timeline.far_from_bottom || model.detached())
        && !is_empty
        && !(model.is_loading() && model.connected()))
    .then(|| scroll_to_end_button(model.timeline.unseen_activity, theme));

    let pages = col()
        .key("timeline-pages")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_rounded(0.0)
        .child_exit(switch.exit(motion::TRAVEL_PANE))
        .child(scroll);

    col()
        .key("timeline")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(pages)
        .children(jump_pill)
}

fn detached_bottom(desktop: &mut Desktop, at_bottom: bool) -> bool {
    let Some(thread) = desktop.model.selection.selected() else {
        return false;
    };
    let Some(window) = desktop.model.cache.open_thread_mut(thread).history.as_mut() else {
        return false;
    };
    let prior = window.at_bottom.replace(at_bottom);
    let has_newer = window.after.is_some();
    if !at_bottom {
        return false;
    }
    if has_newer && desktop.model.connected() && desktop.model.history_request().is_none() {
        desktop.timeline_load_later();
        true
    } else if prior == Some(false) && !has_newer {
        desktop.timeline_scroll_to_end(None);
        true
    } else {
        false
    }
}

fn render_item(desktop: &Desktop, item: &TimelineItem, stack: StackPos, theme: &Theme) -> El {
    let (card, title) = match item {
        TimelineItem::User(user) => {
            let chips = reaction_chips(desktop, item, theme);
            return lane(user_row::user_row(desktop, user, stack, chips, theme).pb(S4));
        }
        TimelineItem::Media(media) => return lane(dividers::media_card(desktop, media, theme)),
        TimelineItem::SessionMessage(message) => (
            dividers::session_message_card(desktop, message, theme),
            "Session message",
        ),
        TimelineItem::TaskResult(result) => (
            task_result::task_result(desktop, result, theme),
            "Subagent result",
        ),
        TimelineItem::Compaction(notice) => (
            dividers::compaction_divider(desktop, notice, theme),
            "Compaction summary",
        ),
        TimelineItem::Plan(plan) => (plan_card::plan_card(desktop, plan, theme), "Plan"),
        TimelineItem::Text { .. }
        | TimelineItem::Thinking { .. }
        | TimelineItem::Tool(_)
        | TimelineItem::Continued { .. }
        | TimelineItem::TurnStatus { .. }
        | TimelineItem::Notice { .. }
        | TimelineItem::TurnEnd(_) => return rune::el(),
    };
    let Some((entry, _)) = item
        .partial_entry()
        .filter(|&(_, full)| full > limits::AUTO_HYDRATE_ENTRY_BYTES)
    else {
        return lane(card);
    };
    let key = item.key().to_owned();
    let action = rune_kit::Button::new(format!("View full {}", title.to_lowercase()))
        .variant(rune_kit::ButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .disabled(!desktop.model.connected())
        .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_open_entry_preview(key.clone(), entry, title.into(), tx);
        })
        .build(&theme.kit)
        .key("view-entry");
    lane(col().child(card).child(action))
}

/// A turn's non-default stop dividers, error banners, and footer.
fn turn_trailer(
    desktop: &Desktop,
    transcript: &Transcript,
    turn: &ProjectedTurn,
    is_latest: bool,
    theme: &Theme,
) -> El {
    let footer = assistant_row::turn_footer(desktop, turn, is_latest, theme);
    let mut trailer = col().w_full().max_w(READING_WIDTH).pb(S16);
    if footer.is_some() {
        trailer = trailer.hover_group();
    }
    for &index in &turn.statuses {
        let Some(TimelineItem::TurnStatus {
            key,
            stop_reason,
            text,
        }) = item_by_index(transcript, index)
        else {
            continue;
        };
        let redundant_cancel =
            *stop_reason == StopReason::Cancelled && (turn.has_work() || turn.end.is_some());
        if !redundant_cancel {
            trailer = trailer.child(dividers::status_divider(key, stop_reason, text, theme));
        }
    }
    for &index in &turn.notices {
        let Some(TimelineItem::Notice { key, failure, text }) = item_by_index(transcript, index)
        else {
            continue;
        };
        if let Some(banner) =
            dividers::error_banner(desktop, key, failure.as_ref(), text, is_latest, theme)
        {
            trailer = trailer.child(banner);
        }
    }
    trailer.children(footer)
}

fn bare_working(theme: &Theme) -> El {
    let lead = row()
        .gap(S6)
        .center_y()
        .child(ui::spinner(theme))
        .child(text("Working…").font(theme.ui).color(theme.muted));
    row()
        .key("working-bare")
        .role("status")
        .label("Working")
        .w_full()
        .px(S4)
        .py(S8)
        .center_y()
        .child(lead)
}

/// Flat opaque floating jump-to-latest pill displayed when scrolled > `120pt`
/// above the bottom.
fn scroll_to_end_button(unseen: bool, theme: &Theme) -> El {
    let mut pill = ui::overlay_surface(
        row()
            .key("scroll-to-end")
            .role("button")
            .label("Jump to latest")
            .h(Size::Compact.height())
            .px(S12)
            .gap(S6)
            .center_y(),
        RADIUS_PILL,
        theme,
    )
    .hover(theme.hover_wash)
    .focusable(true)
    .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
    .on_press_tx(|desktop: &mut Desktop, tx: &mut Tx| {
        desktop.timeline_scroll_to_end(Some(tx));
    });
    // Keyed so the arrow and label hold still as the unseen dot comes and goes.
    if unseen {
        pill = pill.child(ui::dot(theme.accent).key("unseen"));
    }
    pill = pill
        .child(
            icon(&ui::ARROW_DOWN, ICON_SMALL)
                .key("arrow")
                .color(theme.text_secondary)
                .a11y_hidden(),
        )
        .child(
            text(if unseen {
                "New activity"
            } else {
                "Jump to latest"
            })
            .key("label")
            .font(theme.small_medium)
            .color(theme.text),
        );
    row()
        .key("scroll-to-end-anchor")
        .pin(Some(0.0), None, Some(0.0), Some(S12))
        .center()
        .transition(motion::popover(motion::TRAVEL_SMALL))
        .child(pill)
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{Body, Entry, EntryData, EntryId, RunEnd, Segment, StopReason};

    use super::{RowBuilder, RowKind, RowSpec};
    use crate::{
        app::Desktop,
        state::{Transcript, turn_specs_from},
    };

    fn entry(id: u128, data: EntryData) -> Entry {
        Entry {
            reactions: Vec::new(),
            id: EntryId::from_u128(id),
            rev: 0,
            full: None,
            data,
        }
    }

    fn text(key: &str) -> EntryData {
        EntryData::Transcript(viz_client::protocol::TranscriptEntry {
            key: key.into(),
            order: 0,
            body: Body::Text(Segment {
                text: "Work finished.".into(),
                message: key.into(),
                started_at: Some(0),
                ended_at: Some(1_000),
            }),
        })
    }

    fn end() -> EntryData {
        EntryData::Run(RunEnd {
            stop_reason: Some(StopReason::EndTurn),
            usage: None,
            answer: None,
            error: None,
            failure: None,
        })
    }

    /// An unprompted continuation opens the turn at its activity header; only
    /// a user-requested continue adds a visible prompt row.
    #[test]
    fn continuation_rows_show_only_for_user_requested_runs() {
        let transcript = Transcript::from_entries(
            &[
                entry(1, EntryData::Continued),
                entry(2, text("1:0")),
                entry(3, end()),
                entry(4, EntryData::Resumed),
                entry(5, text("2:0")),
                entry(6, end()),
            ],
            None,
        );
        let specs = turn_specs_from(&transcript, 0);
        assert_eq!(specs.len(), 2);

        let desktop = Desktop::detached();
        let mut builder = RowBuilder::new(&desktop, Some(&transcript));
        builder.push_leading_rows(specs[0].items.clone());
        assert!(
            builder.rows.is_empty(),
            "an unprompted continuation must start at its activity header"
        );

        builder.push_leading_rows(specs[1].items.clone());
        assert!(matches!(
            builder.rows.as_slice(),
            [RowSpec {
                kind: RowKind::Continue(3),
                ..
            }]
        ));
    }
}
