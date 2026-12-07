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

use std::collections::{HashMap, HashSet};

use rune::{El, ScrollFade, ScrollSpec, Tx, col, icon, row, text};
use rune_kit::{ScrollBar, ScrollBarStyle, diff::FileDiff};
use viz_client::protocol::ToolDiff;

use self::{user_row::StackPos, work_log::EntryDetail};
use crate::{
    app::{Desktop, motion_switch},
    motion,
    state::{
        ProjectedTurn, TimelineItem, TurnSegment, TurnView, item_by_index, turn_items,
        turn_specs_from, turns::TurnSpec,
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
    move |s: &mut Desktop, tx: &mut Tx| {
        s.timeline_toggle_fold(&key, default_open, anchor.clone(), Some(tx));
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
    fn for_item(item: &TimelineItem) -> Self {
        match item {
            TimelineItem::User(_) => Self::UserRow(item.key().to_owned()),
            TimelineItem::Continued { key, .. } => Self::ContinuedRow(key.clone()),
            _ => Self::Item(item.key().to_owned()),
        }
    }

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

/// Active thread/window scope for [`TimelineRows`]; a change forces a reset.
#[derive(Clone, PartialEq, Eq)]
struct TimelineScope {
    epoch: u64,
    page: String,
    transcript_instance: Option<u64>,
}

/// Indexed timeline rows maintained incrementally across state transitions:
/// settled committed prefix turns stay untouched while live streaming tokens or
/// tail appends update only the trailing turn and bookends.
#[derive(Default)]
pub struct TimelineRows {
    scope: Option<TimelineScope>,
    committed_full_rev: u64,
    committed_append_rev: u64,
    live_rev: u64,
    fold_rev: u64,
    busy: bool,
    has_status: bool,
    version: u64,
    index: RowIndex,
    /// [`FileDiff`]s for tool rows in the active transcript, keyed by tool
    /// row key, each paired with the wire diff it was computed from. A file
    /// is recomputed only when its wire diff changes, compared by content:
    /// the server revises tool entries in place, so sizes or status alone
    /// would serve a stale diff.
    tool_diffs: HashMap<String, Vec<(ToolDiff, FileDiff)>>,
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
        self.tool_diffs
            .get(tool_key)?
            .get(index)
            .filter(|(wire, _)| wire == diff)
            .map(|(_, file)| file)
    }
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
    Tail,
}

#[derive(Clone, Copy)]
enum RowKind {
    Item(usize, StackPos),
    Continue(usize),
    Prose {
        item: usize,
        streaming: bool,
    },
    LiveWorkingHeader(TurnSlot),
    WorkFoldHeader(TurnSlot),
    WorkGroupHeader {
        slot: TurnSlot,
        segment: usize,
        default_open: bool,
        in_fold: bool,
    },
    WorkEntry {
        item: usize,
        in_fold: bool,
    },
    WorkInspector(usize),
    WorkThoughtPreview(usize),
    TurnTrailer(TurnSlot),
    BareWorking,
    StatusLines,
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

    fn prefix_item_end(&self) -> usize {
        self.prefix_turns
            .last()
            .map_or(0, |entry| entry.turn.spec.end)
    }

    fn turn(&self, slot: TurnSlot) -> Option<(&ProjectedTurn, bool)> {
        match slot {
            TurnSlot::Prefix(idx) => self.prefix_turns.get(idx).map(|entry| (&entry.turn, false)),
            TurnSlot::Tail => self.tail_turn.as_ref().map(|turn| (turn, true)),
        }
    }

    fn clear(&mut self) {
        self.prefix_turns.clear();
        self.prefix_rows.clear();
        self.tail_turn = None;
        self.tail_rows.clear();
    }

    fn rebuild_all(
        &mut self,
        s: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) {
        self.clear();
        self.reindex_from_tail(s, transcript, has_status);
    }

    /// Rebuilds rows from existing pre-projected turns after a fold toggle
    /// without re-scanning transcript items, changed files, or tool diffs.
    fn rebuild_rows_for_folds(
        &mut self,
        s: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) {
        self.prefix_rows.clear();
        for (turn_idx, entry) in self.prefix_turns.iter_mut().enumerate() {
            entry.row_start = self.prefix_rows.len();
            push_turn_rows(
                s,
                transcript,
                &entry.turn,
                TurnSlot::Prefix(turn_idx),
                &mut self.prefix_rows,
            );
        }
        self.tail_rows.clear();
        if let Some(tail) = &self.tail_turn {
            push_turn_rows(s, transcript, tail, TurnSlot::Tail, &mut self.tail_rows);
        }
        push_bookends(&s.model, has_status, &mut self.tail_rows);
    }

    /// Re-indexes only from [`Self::prefix_item_end`] onward, promoting any
    /// newly settled turns into [`Self::prefix_turns`] / [`Self::prefix_rows`]
    /// and rebuilding only [`Self::tail_turn`] / [`Self::tail_rows`].
    ///
    /// Returns the starting item index that was re-indexed so callers only
    /// refresh `tool_diffs` for newly indexed items.
    fn reindex_from_tail(
        &mut self,
        s: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) -> usize {
        let m = &s.model;
        let history_len = transcript.displayed_history().len();
        while self.prefix_item_end() > history_len {
            if let Some(popped) = self.prefix_turns.pop() {
                self.prefix_rows.truncate(popped.row_start);
            } else {
                break;
            }
        }
        let start_offset = self.prefix_item_end();
        let mut specs = turn_specs_from(transcript, start_offset);
        let tail_spec = specs.pop();
        for spec in specs {
            let turn_idx = self.prefix_turns.len();
            let projected = ProjectedTurn::build(m, transcript, spec, false);
            let row_start = self.prefix_rows.len();
            push_turn_rows(
                s,
                transcript,
                &projected,
                TurnSlot::Prefix(turn_idx),
                &mut self.prefix_rows,
            );
            self.prefix_turns.push(PrefixTurn {
                turn: projected,
                row_start,
            });
        }
        self.tail_rows.clear();
        self.tail_turn = tail_spec.map(|spec| {
            let projected = ProjectedTurn::build(m, transcript, spec, true);
            push_turn_rows(
                s,
                transcript,
                &projected,
                TurnSlot::Tail,
                &mut self.tail_rows,
            );
            projected
        });
        push_bookends(m, has_status, &mut self.tail_rows);
        start_offset
    }

    fn build(&self, s: &Desktop, index: usize, t: &'static Theme) -> El {
        let Some(spec) = self.get(index) else {
            return rune::el();
        };
        match spec.kind {
            RowKind::BareWorking => lane(bare_working(t)),
            RowKind::StatusLines => status_line::timeline_status(s, t).map_or_else(
                || lane(rune::el().key("thread-status-lines").h(0.0).a11y_hidden()),
                lane,
            ),
            kind => self.build_turn_row(s, kind, t),
        }
    }

    fn build_turn_row(&self, s: &Desktop, kind: RowKind, t: &'static Theme) -> El {
        let transcript = s
            .model
            .transcript()
            .expect("turn rows belong to a loaded transcript");
        match kind {
            RowKind::Item(item_index, pos) => {
                let Some(item) = item_by_index(transcript, item_index) else {
                    return rune::el();
                };
                render_item(s, item, pos, t)
            }
            RowKind::Continue(item_index) => {
                let item = item_by_index(transcript, item_index)
                    .expect("continue prompt has a transcript boundary");
                lane(user_row::continue_prompt(s, item.key(), t).pb(S4))
            }
            RowKind::Prose { item, streaming } => {
                let Some(TimelineItem::Text {
                    key, text: source, ..
                }) = item_by_index(transcript, item)
                else {
                    return rune::el();
                };
                if streaming {
                    lane(assistant_row::prose(s, key, source, true, t).pb(S4))
                } else {
                    let copied = s
                        .model
                        .timeline
                        .copied_key
                        .as_deref()
                        .is_some_and(|k| k.starts_with(key.as_str()));
                    let wrap_hash = wrapped_hash_for(&s.model.timeline.wrapped_code, key);
                    let cwd = s.model.thread_state().map_or("", |st| st.cwd.as_str());
                    rune::memo(
                        key.as_str(),
                        (t.kit.dark, copied, wrap_hash, cwd.len(), source.len()),
                        || lane(assistant_row::prose(s, key, source, false, t).pb(S4)),
                    )
                }
            }
            RowKind::LiveWorkingHeader(slot)
            | RowKind::WorkFoldHeader(slot)
            | RowKind::TurnTrailer(slot) => {
                let Some((projected, is_latest)) = self.turn(slot) else {
                    return rune::el();
                };
                let turn = projected.to_view(transcript);
                match kind {
                    RowKind::LiveWorkingHeader(_) => fold::live_working_header(s, &turn, t),
                    RowKind::WorkFoldHeader(_) => fold::completed_fold_header(s, &turn, t),
                    RowKind::TurnTrailer(_) => render_turn_trailer(s, &turn, is_latest, t),
                    _ => unreachable!(),
                }
            }
            RowKind::WorkGroupHeader {
                slot,
                segment,
                default_open,
                in_fold,
            } => {
                let Some((projected, _)) = self.turn(slot) else {
                    return rune::el();
                };
                let Some(group) = projected.work_group(segment) else {
                    return rune::el();
                };
                work_log::work_group_header_row(s, group, default_open, in_fold, t)
            }
            RowKind::WorkEntry { item, in_fold } => {
                let Some((entry, streaming)) = turn_items(transcript, item, item + 1).next() else {
                    return rune::el();
                };
                work_log::entry_header_row(s, entry, streaming, in_fold, t)
            }
            RowKind::WorkInspector(item) => {
                let Some((entry, streaming)) = turn_items(transcript, item, item + 1).next() else {
                    return rune::el();
                };
                work_log::entry_inspector_row(s, entry, streaming, t)
            }
            RowKind::WorkThoughtPreview(item) => {
                let Some(entry) = item_by_index(transcript, item) else {
                    return rune::el();
                };
                work_log::thought_live_preview_row(entry, t)
            }
            RowKind::BareWorking | RowKind::StatusLines => unreachable!(),
        }
    }
}

fn push_bookends(m: &crate::state::Model, has_status: bool, rows: &mut Vec<RowSpec>) {
    let transcript = m.transcript();
    if transcript.is_none_or(|thread| thread.items.is_empty() && thread.acp_partial.is_empty())
        && m.busy()
    {
        rows.push(RowSpec {
            key: RowKey::BareWorking,
            kind: RowKind::BareWorking,
        });
    }
    if has_status {
        rows.push(RowSpec {
            key: RowKey::StatusLines,
            kind: RowKind::StatusLines,
        });
    }
}

fn push_turn_rows(
    s: &Desktop,
    transcript: &crate::state::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    rows: &mut Vec<RowSpec>,
) {
    let m = &s.model;
    let turn = &projected.spec;

    // 1. Leading prompt / continuation / task-result rows.
    push_leading_rows(transcript, turn, rows);

    // 2. Outer turn activity header (`Working for Xs` or `Worked for 22m ∨`).
    let turn_fold_open = if projected.live {
        rows.push(RowSpec {
            key: RowKey::LiveWorking(turn.key.clone()),
            kind: RowKind::LiveWorkingHeader(slot),
        });
        true
    } else if projected.has_work() {
        let fold_key = format!("{}-fold", turn.key);
        let default_open = projected.interrupted || projected.work.failures > 0;
        let open = m.is_fold_open(&fold_key, default_open);
        rows.push(RowSpec {
            key: RowKey::WorkFold(turn.key.clone()),
            kind: RowKind::WorkFoldHeader(slot),
        });
        open
    } else {
        false
    };

    // 3. Interleaved chronological segments: work groups, assistant prose,
    //    plans, media, compaction.
    push_turn_segments(s, transcript, projected, slot, turn_fold_open, rows);

    // 4. Turn trailer: non-default status dividers, error banners, and footer.
    let has_trailer =
        !projected.statuses.is_empty() || !projected.notices.is_empty() || projected.end.is_some();
    if has_trailer {
        rows.push(RowSpec {
            key: RowKey::TurnTrailer(turn.key.clone()),
            kind: RowKind::TurnTrailer(slot),
        });
    }
}

fn push_leading_rows(
    transcript: &crate::state::Transcript,
    turn: &TurnSpec,
    rows: &mut Vec<RowSpec>,
) {
    let user_count = turn_items(transcript, turn.start, turn.end)
        .filter(|(item, _)| matches!(item, TimelineItem::User(_)))
        .count();
    let mut users = 0;
    for (offset, (item, _)) in turn_items(transcript, turn.start, turn.end).enumerate() {
        let index = turn.start + offset;
        let pos = if matches!(item, TimelineItem::User(_)) {
            users += 1;
            match (users, user_count) {
                (1, 1) => StackPos::Single,
                (1, _) => StackPos::First,
                (i, n) if i == n => StackPos::Last,
                _ => StackPos::Middle,
            }
        } else {
            StackPos::Single
        };
        let kind = match item {
            TimelineItem::User(_) | TimelineItem::TaskResult(_) => RowKind::Item(index, pos),
            TimelineItem::Continued { resumed: true, .. } => RowKind::Continue(index),
            _ => continue,
        };
        rows.push(RowSpec {
            key: RowKey::for_item(item),
            kind,
        });
    }
}

fn push_turn_segments(
    s: &Desktop,
    transcript: &crate::state::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    turn_fold_open: bool,
    rows: &mut Vec<RowSpec>,
) {
    let m = &s.model;
    let single_work_group = projected.work.groups == 1;
    for (seg_idx, segment) in projected.segments.iter().enumerate() {
        match segment {
            TurnSegment::Work(group) => {
                if !projected.live && single_work_group && !turn_fold_open {
                    continue;
                }
                let default_open = if projected.live {
                    group.is_live() || single_work_group || group.items.len() <= 3
                } else {
                    turn_fold_open
                };
                let open = m.is_fold_open(&group.key, default_open);
                let in_fold = !projected.live && single_work_group;
                rows.push(RowSpec {
                    key: RowKey::WorkGroupHeader(group.key.clone()),
                    kind: RowKind::WorkGroupHeader {
                        slot,
                        segment: seg_idx,
                        default_open,
                        in_fold,
                    },
                });
                if open {
                    for &(item_index, streaming) in &group.items {
                        if let Some(item) = item_by_index(transcript, item_index) {
                            let entry_in_fold =
                                !projected.live || !fold::is_live_work_item(item, streaming);
                            push_work_entry(s, rows, item_index, item, streaming, entry_in_fold);
                        }
                    }
                }
            }
            TurnSegment::Prose { item, streaming } => {
                if let Some(entry) = item_by_index(transcript, *item) {
                    // Only the trailing partial item can still receive tokens.
                    // A streaming growth row holds back part of its last line
                    // under the feathered edge (`stream_height_lag`), so
                    // marking earlier prose in a live run as streaming would
                    // leave its last line clipped and unscrollable until
                    // the run commits.
                    let trailing = *item + 1
                        == transcript.displayed_history().len() + transcript.acp_partial.len();
                    rows.push(RowSpec {
                        key: RowKey::Prose(entry.key().to_owned()),
                        kind: RowKind::Prose {
                            item: *item,
                            streaming: *streaming && trailing,
                        },
                    });
                }
            }
            TurnSegment::Plan(item) | TurnSegment::Media(item) | TurnSegment::Compaction(item) => {
                if let Some(entry) = item_by_index(transcript, *item) {
                    rows.push(RowSpec {
                        key: RowKey::for_item(entry),
                        kind: RowKind::Item(*item, StackPos::Single),
                    });
                }
            }
        }
    }
}

fn wrapped_hash_for(wrapped: &HashSet<String>, msg_key: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for key in wrapped {
        if key.starts_with(msg_key) {
            key.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn push_work_entry(
    s: &Desktop,
    rows: &mut Vec<RowSpec>,
    index: usize,
    item: &TimelineItem,
    streaming: bool,
    in_fold: bool,
) {
    let key = item.key().to_owned();
    rows.push(RowSpec {
        key: RowKey::WorkEntry(key.clone()),
        kind: RowKind::WorkEntry {
            item: index,
            in_fold,
        },
    });
    if let Some(detail) = work_log::entry_detail(s, item, streaming) {
        match detail {
            EntryDetail::ToolInspector => rows.push(RowSpec {
                key: RowKey::WorkToolInspector(key),
                kind: RowKind::WorkInspector(index),
            }),
            EntryDetail::ThoughtInspector => rows.push(RowSpec {
                key: RowKey::WorkThoughtInspector(key),
                kind: RowKind::WorkInspector(index),
            }),
            EntryDetail::ThoughtPreview => rows.push(RowSpec {
                key: RowKey::WorkThoughtPreview(key),
                kind: RowKind::WorkThoughtPreview(index),
            }),
        }
    }
}

/// `tool`'s file diffs, reusing each entry of `prev` whose wire diff is
/// unchanged.
fn tool_file_diffs(
    tool: &crate::state::ToolRow,
    prev: Option<Vec<(ToolDiff, FileDiff)>>,
) -> Vec<(ToolDiff, FileDiff)> {
    let mut prev = prev.unwrap_or_default().into_iter();
    tool.record
        .diffs()
        .map(|diff| match prev.next() {
            Some(entry) if entry.0 == *diff => entry,
            _ => (diff.clone(), diff_card::projected_diff(diff)),
        })
        .collect()
}

fn sync_tool_diffs_range(
    transcript: &crate::state::Transcript,
    start_offset: usize,
    diffs: &mut HashMap<String, Vec<(ToolDiff, FileDiff)>>,
) {
    let end = transcript.displayed_history().len() + transcript.acp_partial.len();
    for (item, _) in turn_items(transcript, start_offset, end) {
        if let TimelineItem::Tool(tool) = item
            && tool.record.diffs().next().is_some()
        {
            let files = tool_file_diffs(tool, diffs.remove(&tool.key));
            diffs.insert(tool.key.clone(), files);
        }
    }
}

fn rebuild_tool_diffs_all(
    transcript: &crate::state::Transcript,
    prev: &mut HashMap<String, Vec<(ToolDiff, FileDiff)>>,
) -> HashMap<String, Vec<(ToolDiff, FileDiff)>> {
    let mut next = HashMap::new();
    for item in transcript.items.iter().chain(&transcript.acp_partial) {
        if let TimelineItem::Tool(tool) = item
            && tool.record.diffs().next().is_some()
        {
            next.insert(
                tool.key.clone(),
                tool_file_diffs(tool, prev.remove(&tool.key)),
            );
        }
    }
    next
}

/// Synchronizes [`TimelineRows`] incrementally after a state transition:
/// - Skips all work when no timeline-visible state changed.
/// - Rebuilds only the live tail turn and bookends on streaming token deltas or
///   tail-only committed appends, leaving settled prefix turns untouched.
/// - Rebuilds only row visibility (skipping turn projection and diffing) on
///   fold toggles.
pub fn sync_rows(s: &mut Desktop) {
    let m = &s.model;
    let thread = m.transcript();
    let has_status = status_line::has_timeline_status(m);
    let scope = TimelineScope {
        epoch: m.connection.epoch,
        page: m.timeline_page_key(),
        transcript_instance: thread.map(|thread| thread.instance),
    };
    let committed_full_rev = thread.map_or(0, |thread| thread.committed_full_rev);
    let committed_append_rev = thread.map_or(0, |thread| thread.committed_append_rev);
    let live_rev = thread.map_or(0, |thread| thread.live_rev);
    let fold_rev = m.timeline.fold_rev;
    let busy = m.busy();

    let rows = &s.widgets.timeline_rows;
    let same_scope = rows.scope.as_ref() == Some(&scope);
    let same_committed_full = same_scope && rows.committed_full_rev == committed_full_rev;
    let same_committed = same_committed_full && rows.committed_append_rev == committed_append_rev;
    let same_live = rows.live_rev == live_rev && rows.busy == busy && rows.has_status == has_status;
    let same_folds = rows.fold_rev == fold_rev;

    if same_committed && same_live && same_folds {
        return;
    }

    let mut index = std::mem::take(&mut s.widgets.timeline_rows.index);
    let mut tool_diffs = std::mem::take(&mut s.widgets.timeline_rows.tool_diffs);

    if let Some(thread) = thread {
        if !same_scope {
            tool_diffs.clear();
        }
        if !same_committed_full || thread.acp_start < index.prefix_item_end() {
            index.rebuild_all(s, thread, has_status);
            tool_diffs = rebuild_tool_diffs_all(thread, &mut tool_diffs);
        } else if same_committed && same_live && !same_folds {
            index.rebuild_rows_for_folds(s, thread, has_status);
        } else {
            if !same_folds {
                index.rebuild_rows_for_folds(s, thread, has_status);
            }
            let start = index.reindex_from_tail(s, thread, has_status);
            sync_tool_diffs_range(thread, start, &mut tool_diffs);
        }
    } else {
        tool_diffs.clear();
        index.clear();
        push_bookends(&s.model, has_status, &mut index.tail_rows);
    }

    let state = &mut s.widgets.timeline_rows;
    state.scope = Some(scope);
    state.committed_full_rev = committed_full_rev;
    state.committed_append_rev = committed_append_rev;
    state.live_rev = live_rev;
    state.fold_rev = fold_rev;
    state.busy = busy;
    state.has_status = has_status;
    state.version = state.version.wrapping_add(1);
    state.index = index;
    state.tool_diffs = tool_diffs;
}

fn render_version(s: &Desktop, t: &Theme) -> u64 {
    use std::hash::{Hash as _, Hasher as _};

    let m = &s.model;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.widgets.timeline_rows.version.hash(&mut hasher);
    t.kit.dark.hash(&mut hasher);
    m.timeline.copied_key.hash(&mut hasher);
    m.timeline.open_plan_menu.hash(&mut hasher);
    m.timeline.wrapped_code.len().hash(&mut hasher);
    for key in &m.timeline.wrapped_code {
        key.hash(&mut hasher);
    }
    s.widgets.open_thread_media.len().hash(&mut hasher);
    std::mem::discriminant(&m.connection.status).hash(&mut hasher);
    if let Some(selected) = m.selection.selected() {
        if let Some(summary) = m.summary(selected) {
            let shelf = summary.shelf;
            std::mem::discriminant(&shelf).hash(&mut hasher);
        }
        for task in m.delegated() {
            if task.parent == selected
                && matches!(
                    task.status,
                    viz_client::protocol::RunStatus::Running
                        | viz_client::protocol::RunStatus::Queued
                )
            {
                task.id.hash(&mut hasher);
                std::mem::discriminant(&task.status).hash(&mut hasher);
                task.open_thread().hash(&mut hasher);
            }
        }
        for thread in m.cache().threads() {
            if thread.parent == Some(selected)
                && matches!(
                    thread.attention,
                    Some(viz_client::protocol::Attention::Question)
                )
            {
                thread.id.hash(&mut hasher);
                thread
                    .attention
                    .map(|attention| std::mem::discriminant(&attention))
                    .hash(&mut hasher);
            }
        }
    }
    if m.busy() {
        (m.clock_ms() / 500).hash(&mut hasher);
    }
    hasher.finish()
}

fn build_rows(s: &Desktop, t: &'static Theme) -> El {
    let rows = &s.widgets.timeline_rows;
    let count = rows.index.len();
    let version = render_version(s, t);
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
        |s: &Desktop, i| {
            s.widgets
                .timeline_rows
                .index
                .get(i)
                .map_or_else(
                    || format!("row-missing-{i}"),
                    |row| row.key.to_element_key(),
                )
                .into()
        },
        move |s: &Desktop, i| s.widgets.timeline_rows.index.build(s, i, t),
    )
    .virtual_rows_version(version)
    .on_visible_rows(visible_rows)
}

fn visible_rows(s: &mut Desktop, range: std::ops::Range<usize>) -> bool {
    if range.is_empty() || !s.model.connected() {
        return false;
    }
    let paging = range.start <= 2
        && s.model
            .transcript()
            .is_some_and(|thread| thread.before.is_some())
        && s.model.history_request().is_none();
    if paging {
        s.timeline_load_earlier();
    }
    let images = visible_images(s, range.clone());
    let mut seen = HashSet::new();
    let index = &s.widgets.timeline_rows.index;
    let total = index.len();
    let clamped = range.start.min(total)..range.end.min(total);
    let requests: Vec<_> = clamped
        .filter_map(|row_idx| {
            let spec = index.get(row_idx)?;
            let (RowKind::Item(item_index, _)
            | RowKind::WorkEntry {
                item: item_index, ..
            }
            | RowKind::WorkInspector(item_index)) = spec.kind
            else {
                return None;
            };
            let item = item_by_index(s.model.transcript()?, item_index)?;
            let thread = s.model.selection.selected()?;
            let (entry, full) = item.partial_entry()?;
            let open = match item {
                TimelineItem::Plan(_)
                | TimelineItem::Compaction(_)
                | TimelineItem::TaskResult(_) => true,
                TimelineItem::User(user) => {
                    s.model.is_fold_open(&format!("{}-full", user.key), false)
                }
                TimelineItem::Tool(tool) => s.model.is_fold_open(&tool.key, false),
                _ => false,
            };
            (open
                && full <= viz_client::protocol::limits::AUTO_HYDRATE_ENTRY_BYTES
                && !s.model.connection.live.has_entry_fetch(thread, entry)
                && seen.insert(entry))
            .then(|| (item.key().to_owned(), entry))
        })
        .collect();
    if !images.is_empty() {
        s.timeline_load_images(images);
    }
    if requests.is_empty() {
        paging
    } else {
        s.timeline_hydrate_entries(requests);
        true
    }
}

/// Image attachment ids of visible prompts with no decoded image, marking
/// decoded ones as recently seen so the bounded image cache keeps them.
fn visible_images(s: &mut Desktop, range: std::ops::Range<usize>) -> Vec<String> {
    let Some(thread) = s.model.selection.selected() else {
        return Vec::new();
    };
    let index = &s.widgets.timeline_rows.index;
    let clamped = range.start.min(index.len())..range.end.min(index.len());
    let media = &mut s.widgets.open_thread_media;
    media.sync(s.model.active_env_key(), Some(thread));
    let Some(transcript) = s.model.transcript() else {
        return Vec::new();
    };
    clamped
        .filter_map(|row| match index.get(row)?.kind {
            RowKind::Item(item, _) => match item_by_index(transcript, item)? {
                TimelineItem::User(user) => Some(user),
                _ => None,
            },
            _ => None,
        })
        .flat_map(|user| user.prompt.attachments())
        .filter(|attachment| attachment.mime.starts_with("image/"))
        .map(|attachment| attachment.id)
        .filter(|id| !media.touch(id))
        .collect()
}

/// The scrolling timeline with a floating jump-to-latest pill and
/// empty, loading, or offline content when applicable.
pub fn timeline(s: &Desktop, t: &'static Theme, layer: &mut Vec<El>) -> El {
    let m = &s.model;
    let thread = m.transcript();
    plan_card::mount_menu(s, t, layer);
    let has_status = status_line::has_timeline_status(m);
    let is_empty = thread.is_none_or(|thread| thread.items.is_empty() && thread.before.is_none())
        && !m.busy()
        && !has_status
        && crate::state::requests::pending(m).next().is_none();

    let body = if m.is_loading() && m.connected() {
        ui::reading(empty::loading(t))
            .key("timeline-body")
            .min_h(0.0)
            .pt(S24)
            .pb(S32)
    } else if is_empty {
        ui::reading(empty::empty_state(s, t).pt(EMPTY_TOP))
            .key("timeline-body")
            .min_h(0.0)
            .pt(S24)
            .pb(S32)
    } else {
        build_rows(s, t)
    };

    let page = m.timeline_page_key();
    let switch = motion_switch(m.selection.switch);

    let mut scroll = col()
        .key(page)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .transition(switch.enter(motion::TRAVEL_PANE))
        .scroll(ScrollSpec {
            stick_bottom: !m.detached(),
        })
        .scroll_fade(ScrollFade::strength(S24).linear())
        .scroll_anchor()
        .on_far_from_bottom_if(FAR_FROM_BOTTOM_PX, None, |s: &mut Desktop, far: bool| {
            if s.model.timeline.far_from_bottom == far {
                return false;
            }
            s.timeline_set_far_from_bottom(far);
            true
        })
        .child(body)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.kit));
    if m.detached() {
        scroll = scroll.on_at_bottom_if(detached_bottom);
    }
    if switch == motion::Switch::Fade {
        scroll = scroll.enter_delay(motion::TITLE_ENTER_DELAY);
    }

    let jump_pill = ((m.timeline.far_from_bottom || m.detached())
        && !is_empty
        && !(m.is_loading() && m.connected()))
    .then(|| scroll_to_end_button(m.timeline.unseen_activity, t));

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

fn detached_bottom(s: &mut Desktop, at_bottom: bool) -> bool {
    let Some(thread) = s.model.selection.selected() else {
        return false;
    };
    let Some(window) = s.model.cache_mut().open_thread_mut(thread).history.as_mut() else {
        return false;
    };
    let prior = window.at_bottom.replace(at_bottom);
    let has_newer = window.after.is_some();
    if !at_bottom {
        return false;
    }
    if has_newer && s.model.connected() && s.model.history_request().is_none() {
        s.timeline_load_later();
        true
    } else if prior == Some(false) && !has_newer {
        s.timeline_scroll_to_end(None);
        true
    } else {
        false
    }
}

fn render_item(s: &Desktop, item: &TimelineItem, pos: StackPos, t: &Theme) -> El {
    let card = match item {
        TimelineItem::User(user) => {
            return lane(user_row::user_row(s, user, pos, t).pb(S4));
        }
        TimelineItem::TaskResult(result) => task_result::task_result(s, result, t),
        TimelineItem::Compaction(notice) => dividers::compaction_divider(s, notice, t),
        TimelineItem::Plan(plan) => plan_card::plan_card(s, plan, t),
        TimelineItem::Media(media) => dividers::media_card(s, media, t),
        _ => unreachable!("only independently rendered items have item rows"),
    };
    if let Some((entry, full)) = item.partial_entry()
        && full > viz_client::protocol::limits::AUTO_HYDRATE_ENTRY_BYTES
    {
        let key = item.key().to_owned();
        let title = match item {
            TimelineItem::Plan(_) => "Plan",
            TimelineItem::TaskResult(_) => "Subagent result",
            _ => "Compaction summary",
        };
        let action = rune_kit::Button::new(format!("View full {}", title.to_lowercase()))
            .variant(rune_kit::ButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .disabled(!s.model.connected())
            .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
                s.timeline_open_entry_preview(key.clone(), entry, title.into(), tx);
            })
            .build(&t.kit)
            .key("view-entry");
        lane(col().child(card).child(action))
    } else {
        lane(card)
    }
}

fn render_turn_trailer(s: &Desktop, turn: &TurnView<'_>, is_latest: bool, t: &Theme) -> El {
    let footer = assistant_row::turn_footer(s, turn, is_latest, t);
    let mut trailer = col().w_full().max_w(READING_WIDTH).pb(S16);
    if footer.is_some() {
        trailer = trailer.hover_group();
    }
    for (key, reason, words) in &turn.statuses {
        let redundant_cancel = **reason == viz_client::protocol::StopReason::Cancelled
            && (turn.work.has_work() || turn.end.is_some());
        if !redundant_cancel {
            trailer = trailer.child(dividers::status_divider(key, reason, words, t));
        }
    }
    for (key, failure, message) in &turn.notices {
        if let Some(banner) = dividers::error_banner(s, key, *failure, message, is_latest, t) {
            trailer = trailer.child(banner);
        }
    }
    trailer.children(footer)
}

fn bare_working(t: &Theme) -> El {
    let lead = row()
        .gap(S6)
        .center_y()
        .child(ui::spinner(t))
        .child(text("Working…").font(t.ui).color(t.muted));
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
fn scroll_to_end_button(unseen: bool, t: &Theme) -> El {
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
        t,
    )
    .hover(t.hover_wash)
    .focusable(true)
    .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
    .on_press_tx(|s: &mut Desktop, tx: &mut Tx| {
        s.timeline_scroll_to_end(Some(tx));
    });
    // Keyed so the arrow and label hold still as the unseen dot comes and goes.
    if unseen {
        pill = pill.child(ui::dot(t.accent).key("unseen"));
    }
    pill = pill
        .child(
            icon(&ui::ARROW_DOWN, ICON_SMALL)
                .key("arrow")
                .color(t.text_secondary)
                .a11y_hidden(),
        )
        .child(
            text(if unseen {
                "New activity"
            } else {
                "Jump to latest"
            })
            .key("label")
            .font(t.small_medium)
            .color(t.text),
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

    use super::{RowKind, RowSpec, push_leading_rows};
    use crate::state::{Transcript, turn_specs_from};

    fn entry(id: u128, data: EntryData) -> Entry {
        Entry {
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

        let mut rows = Vec::new();
        push_leading_rows(&transcript, &specs[0], &mut rows);
        assert!(
            rows.is_empty(),
            "an unprompted continuation must start at its activity header"
        );

        push_leading_rows(&transcript, &specs[1], &mut rows);
        assert!(matches!(
            rows.as_slice(),
            [RowSpec {
                kind: RowKind::Continue(3),
                ..
            }]
        ));
    }
}
