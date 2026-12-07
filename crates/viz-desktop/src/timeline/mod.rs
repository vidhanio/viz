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
        desktop: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) {
        self.clear();
        self.reindex_from_tail(desktop, transcript, has_status);
    }

    /// Rebuilds rows from existing pre-projected turns after a fold toggle
    /// without re-scanning transcript items, changed files, or tool diffs.
    fn rebuild_rows_for_folds(
        &mut self,
        desktop: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) {
        self.prefix_rows.clear();
        for (turn_idx, entry) in self.prefix_turns.iter_mut().enumerate() {
            entry.row_start = self.prefix_rows.len();
            push_turn_rows(
                desktop,
                transcript,
                &entry.turn,
                TurnSlot::Prefix(turn_idx),
                &mut self.prefix_rows,
            );
        }
        self.tail_rows.clear();
        if let Some(tail) = &self.tail_turn {
            push_turn_rows(
                desktop,
                transcript,
                tail,
                TurnSlot::Tail,
                &mut self.tail_rows,
            );
        }
        push_bookends(&desktop.model, has_status, &mut self.tail_rows);
    }

    /// Re-indexes only from [`Self::prefix_item_end`] onward, promoting any
    /// newly settled turns into [`Self::prefix_turns`] / [`Self::prefix_rows`]
    /// and rebuilding only [`Self::tail_turn`] / [`Self::tail_rows`].
    ///
    /// Returns the starting item index that was re-indexed so callers only
    /// refresh `tool_diffs` for newly indexed items.
    fn reindex_from_tail(
        &mut self,
        desktop: &Desktop,
        transcript: &crate::state::Transcript,
        has_status: bool,
    ) -> usize {
        let model = &desktop.model;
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
            let projected = ProjectedTurn::build(model, transcript, spec, false);
            let row_start = self.prefix_rows.len();
            push_turn_rows(
                desktop,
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
            let projected = ProjectedTurn::build(model, transcript, spec, true);
            push_turn_rows(
                desktop,
                transcript,
                &projected,
                TurnSlot::Tail,
                &mut self.tail_rows,
            );
            projected
        });
        push_bookends(model, has_status, &mut self.tail_rows);
        start_offset
    }

    fn build(&self, desktop: &Desktop, index: usize, theme: &'static Theme) -> El {
        let Some(spec) = self.get(index) else {
            return rune::el();
        };
        match spec.kind {
            RowKind::BareWorking => lane(bare_working(theme)),
            RowKind::StatusLines => status_line::timeline_status(desktop, theme).map_or_else(
                || lane(rune::el().key("thread-status-lines").h(0.0).a11y_hidden()),
                lane,
            ),
            kind => self.build_turn_row(desktop, kind, theme),
        }
    }

    fn build_turn_row(&self, desktop: &Desktop, kind: RowKind, theme: &'static Theme) -> El {
        let transcript = desktop
            .model
            .transcript()
            .expect("turn rows belong to a loaded transcript");
        match kind {
            RowKind::Item(item_index, pos) => {
                let Some(item) = item_by_index(transcript, item_index) else {
                    return rune::el();
                };
                render_item(desktop, item, pos, theme)
            }
            RowKind::Continue(item_index) => {
                let item = item_by_index(transcript, item_index)
                    .expect("continue prompt has a transcript boundary");
                lane(user_row::continue_prompt(desktop, item.key(), theme).pb(S4))
            }
            RowKind::Prose { item, streaming } => {
                let Some(TimelineItem::Text {
                    key, text: source, ..
                }) = item_by_index(transcript, item)
                else {
                    return rune::el();
                };
                if streaming {
                    lane(assistant_row::prose(desktop, key, source, true, theme).pb(S4))
                } else {
                    let copied = desktop
                        .model
                        .timeline
                        .copied_key
                        .as_deref()
                        .is_some_and(|open_key| open_key.starts_with(key.as_str()));
                    let wrap_hash = wrapped_hash_for(&desktop.model.timeline.wrapped_code, key);
                    let cwd = desktop
                        .model
                        .thread_state()
                        .map_or("", |st| st.cwd.as_str());
                    rune::memo(
                        key.as_str(),
                        (theme.kit.dark, copied, wrap_hash, cwd.len(), source.len()),
                        || lane(assistant_row::prose(desktop, key, source, false, theme).pb(S4)),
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
                    RowKind::LiveWorkingHeader(_) => {
                        fold::live_working_header(desktop, &turn, theme)
                    }
                    RowKind::WorkFoldHeader(_) => {
                        fold::completed_fold_header(desktop, &turn, theme)
                    }
                    RowKind::TurnTrailer(_) => {
                        render_turn_trailer(desktop, &turn, is_latest, theme)
                    }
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
                work_log::work_group_header_row(desktop, group, default_open, in_fold, theme)
            }
            RowKind::WorkEntry { item, in_fold } => {
                let Some((entry, streaming)) = turn_items(transcript, item, item + 1).next() else {
                    return rune::el();
                };
                work_log::entry_header_row(desktop, entry, streaming, in_fold, theme)
            }
            RowKind::WorkInspector(item) => {
                let Some((entry, streaming)) = turn_items(transcript, item, item + 1).next() else {
                    return rune::el();
                };
                work_log::entry_inspector_row(desktop, entry, streaming, theme)
            }
            RowKind::WorkThoughtPreview(item) => {
                let Some(entry) = item_by_index(transcript, item) else {
                    return rune::el();
                };
                work_log::thought_live_preview_row(entry, theme)
            }
            RowKind::BareWorking | RowKind::StatusLines => unreachable!(),
        }
    }
}

fn push_bookends(model: &crate::state::Model, has_status: bool, rows: &mut Vec<RowSpec>) {
    let transcript = model.transcript();
    if transcript.is_none_or(|thread| thread.items.is_empty() && thread.acp_partial.is_empty())
        && model.busy()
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
    desktop: &Desktop,
    transcript: &crate::state::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    rows: &mut Vec<RowSpec>,
) {
    let model = &desktop.model;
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
        let open = model.is_fold_open(&fold_key, default_open);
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
    push_turn_segments(desktop, transcript, projected, slot, turn_fold_open, rows);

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
    desktop: &Desktop,
    transcript: &crate::state::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    turn_fold_open: bool,
    rows: &mut Vec<RowSpec>,
) {
    let model = &desktop.model;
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
                let open = model.is_fold_open(&group.key, default_open);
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
                            push_work_entry(
                                desktop,
                                rows,
                                item_index,
                                item,
                                streaming,
                                entry_in_fold,
                            );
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
    desktop: &Desktop,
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
    if let Some(detail) = work_log::entry_detail(desktop, item, streaming) {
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
pub fn sync_rows(desktop: &mut Desktop) {
    let model = &desktop.model;
    let thread = model.transcript();
    let has_status = status_line::has_timeline_status(model);
    let scope = TimelineScope {
        epoch: model.connection.epoch,
        page: model.timeline_page_key(),
        transcript_instance: thread.map(|thread| thread.instance),
    };
    let committed_full_rev = thread.map_or(0, |thread| thread.committed_full_rev);
    let committed_append_rev = thread.map_or(0, |thread| thread.committed_append_rev);
    let live_rev = thread.map_or(0, |thread| thread.live_rev);
    let fold_rev = model.timeline.fold_rev;
    let busy = model.busy();

    let rows = &desktop.widgets.timeline_rows;
    let same_scope = rows.scope.as_ref() == Some(&scope);
    let same_committed_full = same_scope && rows.committed_full_rev == committed_full_rev;
    let same_committed = same_committed_full && rows.committed_append_rev == committed_append_rev;
    let same_live = rows.live_rev == live_rev && rows.busy == busy && rows.has_status == has_status;
    let same_folds = rows.fold_rev == fold_rev;

    if same_committed && same_live && same_folds {
        return;
    }

    let mut index = std::mem::take(&mut desktop.widgets.timeline_rows.index);
    let mut tool_diffs = std::mem::take(&mut desktop.widgets.timeline_rows.tool_diffs);

    if let Some(thread) = thread {
        if !same_scope {
            tool_diffs.clear();
        }
        if !same_committed_full || thread.acp_start < index.prefix_item_end() {
            index.rebuild_all(desktop, thread, has_status);
            tool_diffs = rebuild_tool_diffs_all(thread, &mut tool_diffs);
        } else if same_committed && same_live && !same_folds {
            index.rebuild_rows_for_folds(desktop, thread, has_status);
        } else {
            if !same_folds {
                index.rebuild_rows_for_folds(desktop, thread, has_status);
            }
            let start = index.reindex_from_tail(desktop, thread, has_status);
            sync_tool_diffs_range(thread, start, &mut tool_diffs);
        }
    } else {
        tool_diffs.clear();
        index.clear();
        push_bookends(&desktop.model, has_status, &mut index.tail_rows);
    }

    let state = &mut desktop.widgets.timeline_rows;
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

fn render_version(desktop: &Desktop, theme: &Theme) -> u64 {
    use std::hash::{Hash as _, Hasher as _};

    let model = &desktop.model;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    desktop.widgets.timeline_rows.version.hash(&mut hasher);
    theme.kit.dark.hash(&mut hasher);
    model.timeline.copied_key.hash(&mut hasher);
    model.timeline.open_plan_menu.hash(&mut hasher);
    model.timeline.wrapped_code.len().hash(&mut hasher);
    for key in &model.timeline.wrapped_code {
        key.hash(&mut hasher);
    }
    desktop.widgets.open_thread_media.len().hash(&mut hasher);
    std::mem::discriminant(&model.connection.status).hash(&mut hasher);
    if let Some(selected) = model.selection.selected() {
        if let Some(summary) = model.summary(selected) {
            let shelf = summary.shelf;
            std::mem::discriminant(&shelf).hash(&mut hasher);
        }
        for task in model.delegated() {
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
        for thread in model.cache().threads() {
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
    if model.busy() {
        (model.clock_ms() / 500).hash(&mut hasher);
    }
    hasher.finish()
}

fn build_rows(desktop: &Desktop, theme: &'static Theme) -> El {
    let rows = &desktop.widgets.timeline_rows;
    let count = rows.index.len();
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

fn visible_rows(desktop: &mut Desktop, range: std::ops::Range<usize>) -> bool {
    if range.is_empty() || !desktop.model.connected() {
        return false;
    }
    let paging = range.start <= 2
        && desktop
            .model
            .transcript()
            .is_some_and(|thread| thread.before.is_some())
        && desktop.model.history_request().is_none();
    if paging {
        desktop.timeline_load_earlier();
    }
    let images = visible_images(desktop, range.clone());
    let mut seen = HashSet::new();
    let index = &desktop.widgets.timeline_rows.index;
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
            let item = item_by_index(desktop.model.transcript()?, item_index)?;
            let thread = desktop.model.selection.selected()?;
            let (entry, full) = item.partial_entry()?;
            let open = match item {
                TimelineItem::Plan(_)
                | TimelineItem::Compaction(_)
                | TimelineItem::TaskResult(_) => true,
                TimelineItem::User(user) => desktop
                    .model
                    .is_fold_open(&format!("{}-full", user.key), false),
                TimelineItem::Tool(tool) => desktop.model.is_fold_open(&tool.key, false),
                _ => false,
            };
            (open
                && full <= viz_client::protocol::limits::AUTO_HYDRATE_ENTRY_BYTES
                && !desktop.model.connection.live.has_entry_fetch(thread, entry)
                && seen.insert(entry))
            .then(|| (item.key().to_owned(), entry))
        })
        .collect();
    if !images.is_empty() {
        desktop.timeline_load_images(images);
    }
    if requests.is_empty() {
        paging
    } else {
        desktop.timeline_hydrate_entries(requests);
        true
    }
}

/// Image attachment ids of visible prompts with no decoded image, marking
/// decoded ones as recently seen so the bounded image cache keeps them.
fn visible_images(desktop: &mut Desktop, range: std::ops::Range<usize>) -> Vec<String> {
    let Some(thread) = desktop.model.selection.selected() else {
        return Vec::new();
    };
    let index = &desktop.widgets.timeline_rows.index;
    let clamped = range.start.min(index.len())..range.end.min(index.len());
    let media = &mut desktop.widgets.open_thread_media;
    media.sync(desktop.model.active_env_key(), Some(thread));
    let Some(transcript) = desktop.model.transcript() else {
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
    let Some(window) = desktop
        .model
        .cache_mut()
        .open_thread_mut(thread)
        .history
        .as_mut()
    else {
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

fn render_item(desktop: &Desktop, item: &TimelineItem, pos: StackPos, theme: &Theme) -> El {
    let card = match item {
        TimelineItem::User(user) => {
            return lane(user_row::user_row(desktop, user, pos, theme).pb(S4));
        }
        TimelineItem::TaskResult(result) => task_result::task_result(desktop, result, theme),
        TimelineItem::Compaction(notice) => dividers::compaction_divider(desktop, notice, theme),
        TimelineItem::Plan(plan) => plan_card::plan_card(desktop, plan, theme),
        TimelineItem::Media(media) => dividers::media_card(desktop, media, theme),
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
            .disabled(!desktop.model.connected())
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_entry_preview(key.clone(), entry, title.into(), tx);
            })
            .build(&theme.kit)
            .key("view-entry");
        lane(col().child(card).child(action))
    } else {
        lane(card)
    }
}

fn render_turn_trailer(
    desktop: &Desktop,
    turn: &TurnView<'_>,
    is_latest: bool,
    theme: &Theme,
) -> El {
    let footer = assistant_row::turn_footer(desktop, turn, is_latest, theme);
    let mut trailer = col().w_full().max_w(READING_WIDTH).pb(S16);
    if footer.is_some() {
        trailer = trailer.hover_group();
    }
    for (key, reason, words) in &turn.statuses {
        let redundant_cancel = **reason == viz_client::protocol::StopReason::Cancelled
            && (turn.work.has_work() || turn.end.is_some());
        if !redundant_cancel {
            trailer = trailer.child(dividers::status_divider(key, reason, words, theme));
        }
    }
    for (key, failure, message) in &turn.notices {
        if let Some(banner) =
            dividers::error_banner(desktop, key, *failure, message, is_latest, theme)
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
