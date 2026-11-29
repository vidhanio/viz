//! Turn-grouped chat timeline: right-aligned user bubbles, canvas assistant
//! prose with horizontal-rule Markdown tables and framed code blocks, live
//! Working header and Completed Turn Fold, grouped `WorkLog` with tool
//! inspectors, `ChangedFilesTree`, subagent cards, `ProposedPlanCard`, system
//! dividers, and a floating jump-to-latest button.

pub mod ansi;
mod assistant_row;
mod changed_files;
mod diff_card;
mod dividers;
mod empty;
pub mod file_preview;
mod fold;
mod inspector;
mod markdown;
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
use viz_client::protocol::{ForkSource, RequestBody};

use self::{user_row::StackPos, work_log::EntryDetail};
use crate::{
    app::{Desktop, motion_switch},
    model::{
        ProjectedTurn, TimelineItem, ToolBadge, TurnView, item_by_index, item_row_key, turn_items,
        turn_specs_from,
    },
    motion,
    theme::{
        EMPTY_TOP, HAIRLINE, ICON_SMALL, RADIUS_PILL, READING_INSET, READING_WIDTH, S4, S6, S8,
        S12, S16, S24, S32, Size, Theme,
    },
    ui,
    update::{Msg, TimelineMsg},
};

/// Press handler toggling timeline fold `key`, keeping `anchor` steady.
fn toggle_fold(
    key: String,
    default_open: bool,
    anchor: Option<String>,
) -> impl Fn(&mut Desktop, &mut Tx) + 'static {
    move |s: &mut Desktop, tx: &mut Tx| {
        s.dispatch(
            Msg::Timeline(TimelineMsg::ToggleFold {
                key: key.clone(),
                default_open,
                anchor: anchor.clone(),
            }),
            tx,
        );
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
    ForkedFrom,
    UserRow(String),
    ContinuedRow(String),
    Item(String),
    LiveWorking(String),
    LiveEarlier(String),
    WorkFold(String),
    WorkGroupSummary(String),
    WorkEntry(String),
    WorkToolInspector(String),
    WorkThoughtInspector(String),
    WorkThoughtPreview(String),
    WorkGroupEnd(String),
    Answer(String),
    BareWorking,
    PendingRequests,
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
            Self::ForkedFrom => "forked-from".to_owned(),
            Self::UserRow(key) => format!("{key}-row"),
            Self::ContinuedRow(key) => format!("turn-{key}-continued"),
            Self::Item(key) | Self::WorkEntry(key) => key.clone(),
            Self::LiveWorking(turn) => format!("{turn}-working"),
            Self::LiveEarlier(turn) => format!("{turn}-live-earlier"),
            Self::WorkFold(turn) => format!("{turn}-fold"),
            Self::WorkGroupSummary(turn) => format!("{turn}-group-summary"),
            Self::WorkToolInspector(key) => format!("{key}-inspector"),
            Self::WorkThoughtInspector(key) => format!("{key}-thought-detail"),
            Self::WorkThoughtPreview(key) => format!("{key}-live-preview"),
            Self::WorkGroupEnd(turn) => format!("{turn}-workgroup-end"),
            Self::Answer(turn) => format!("{turn}-answer"),
            Self::BareWorking => "working-bare".to_owned(),
            Self::PendingRequests => "pending-requests".to_owned(),
            Self::StatusLines => "thread-status-lines".to_owned(),
        }
    }
}

/// Active thread/window scope for [`TimelineRows`]; a change forces a reset.
#[derive(Clone, PartialEq, Eq)]
struct TimelineScope {
    epoch: u64,
    page: String,
    transcript_instance: u64,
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
    forked_from: Option<ForkSource>,
    has_pending_requests: bool,
    has_status: bool,
    version: u64,
    index: RowIndex,
    /// Precomputed [`FileDiff`]s for tool rows in the active transcript, keyed
    /// by tool row key and paired with a lightweight content signature so
    /// unchanged tool diffs are never recomputed across frames or streaming
    /// tokens.
    tool_diffs: HashMap<String, (ToolDiffKey, Vec<FileDiff>)>,
}

#[derive(Clone, PartialEq, Eq)]
struct ToolDiffKey {
    status: ToolBadge,
    count: usize,
    bytes: usize,
}

impl TimelineRows {
    /// Returns the precomputed [`FileDiff`]s for `tool_key`, if present.
    pub(super) fn tool_diffs(&self, tool_key: &str) -> Option<&[FileDiff]> {
        self.tool_diffs
            .get(tool_key)
            .map(|(_, diffs)| diffs.as_slice())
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
    /// Flat rows for `forked_from` + `prefix_turns`.
    prefix_rows: Vec<RowSpec>,
    /// Final turn (may contain live `acp_partial` entries or receive new
    /// committed appends).
    tail_turn: Option<ProjectedTurn>,
    /// Flat rows for `tail_turn` + bookends (`BareWorking`, `PendingRequests`,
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
    ForkedFrom(ForkSource),
    Item(usize, StackPos),
    LiveWorkingHeader(TurnSlot),
    LiveEarlierHeader(TurnSlot),
    WorkFoldHeader(TurnSlot),
    WorkGroupSummary(TurnSlot),
    WorkEntry { item: usize, in_fold: bool },
    WorkInspector(usize),
    WorkThoughtPreview(usize),
    WorkGroupEnd(TurnSlot),
    Answer(TurnSlot),
    BareWorking,
    PendingRequests,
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
        forked_from: Option<ForkSource>,
        has_pending_requests: bool,
        has_status: bool,
    ) {
        self.clear();
        if let Some(source) = forked_from {
            self.prefix_rows.push(RowSpec {
                key: RowKey::ForkedFrom,
                kind: RowKind::ForkedFrom(source),
            });
        }
        self.reindex_from_tail(s, has_pending_requests, has_status);
    }

    /// Rebuilds rows from existing pre-projected turns after a fold toggle
    /// without re-scanning transcript items, changed files, or tool diffs.
    fn rebuild_rows_for_folds(
        &mut self,
        s: &Desktop,
        forked_from: Option<ForkSource>,
        has_pending_requests: bool,
        has_status: bool,
    ) {
        self.prefix_rows.clear();
        if let Some(source) = forked_from {
            self.prefix_rows.push(RowSpec {
                key: RowKey::ForkedFrom,
                kind: RowKind::ForkedFrom(source),
            });
        }
        let transcript = s.model.transcript();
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
        push_bookends(
            &s.model,
            has_pending_requests,
            has_status,
            &mut self.tail_rows,
        );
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
        has_pending_requests: bool,
        has_status: bool,
    ) -> usize {
        let m = &s.model;
        let transcript = m.transcript();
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
        push_bookends(m, has_pending_requests, has_status, &mut self.tail_rows);
        start_offset
    }

    fn build(&self, s: &Desktop, index: usize, t: &Theme) -> El {
        let transcript = s.model.transcript();
        let Some(spec) = self.get(index) else {
            return rune::el();
        };
        let kind = spec.kind;
        match kind {
            RowKind::ForkedFrom(source) => lane(dividers::forked_from_divider(s, source, t)),
            RowKind::Item(item_index, pos) => {
                let Some(item) = item_by_index(transcript, item_index) else {
                    return rune::el();
                };
                render_item(s, item, pos, t)
            }
            RowKind::LiveWorkingHeader(slot)
            | RowKind::LiveEarlierHeader(slot)
            | RowKind::WorkFoldHeader(slot)
            | RowKind::WorkGroupSummary(slot)
            | RowKind::Answer(slot) => {
                let Some((projected, is_latest)) = self.turn(slot) else {
                    return rune::el();
                };
                let turn = projected.to_view(transcript);
                match kind {
                    RowKind::LiveWorkingHeader(_) => fold::live_working_header(s, &turn, t),
                    RowKind::LiveEarlierHeader(_) => fold::live_earlier_header(s, &turn, t),
                    RowKind::WorkFoldHeader(_) => fold::completed_fold_header(s, &turn, t),
                    RowKind::WorkGroupSummary(_) => work_log::work_group_summary_row(&turn, t),
                    RowKind::Answer(_) => render_answer(s, &turn, is_latest, t),
                    _ => unreachable!(),
                }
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
            RowKind::WorkGroupEnd(slot) => self.turn(slot).map_or_else(rune::el, |(turn, _)| {
                work_log::work_group_end_row(&turn.spec.key)
            }),
            RowKind::BareWorking => lane(bare_working(t)),
            RowKind::PendingRequests => {
                let approvals: Vec<El> = crate::requests::approval_rows(s, t).collect();
                lane(
                    col().key("pending-requests").w_full().pt(S8).child(
                        col()
                            .key("approval-rows")
                            .w_full()
                            .gap(S8)
                            .children(approvals),
                    ),
                )
            }
            RowKind::StatusLines => status_line::timeline_status(s, t).map_or_else(
                || lane(rune::el().key("thread-status-lines").h(0.0).a11y_hidden()),
                lane,
            ),
        }
    }
}

fn push_bookends(
    m: &crate::model::Model,
    has_pending_requests: bool,
    has_status: bool,
    rows: &mut Vec<RowSpec>,
) {
    let transcript = m.transcript();
    if transcript.items.is_empty() && transcript.acp_partial.is_empty() && m.busy() {
        rows.push(RowSpec {
            key: RowKey::BareWorking,
            kind: RowKind::BareWorking,
        });
    }
    if has_pending_requests {
        rows.push(RowSpec {
            key: RowKey::PendingRequests,
            kind: RowKind::PendingRequests,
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
    transcript: &crate::model::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    rows: &mut Vec<RowSpec>,
) {
    let turn = &projected.spec;
    let user_count = turn_items(transcript, turn.start, turn.end)
        .filter(|(item, _)| matches!(item, TimelineItem::User(_)))
        .count();
    let mut users = 0;
    let mut cards = Vec::new();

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
        let row = || RowSpec {
            key: RowKey::for_item(item),
            kind: RowKind::Item(index, pos),
        };
        match item {
            TimelineItem::User(_)
            | TimelineItem::Continued { .. }
            | TimelineItem::TaskResult(_)
            | TimelineItem::Compaction(_) => {
                rows.push(row());
            }
            TimelineItem::Plan(_) => cards.push((false, row())),
            TimelineItem::Media(_) => cards.push((true, row())),
            TimelineItem::Thinking { .. }
            | TimelineItem::Tool(_)
            | TimelineItem::Text { .. }
            | TimelineItem::TurnStatus { .. }
            | TimelineItem::TurnEnd(_)
            | TimelineItem::Notice { .. } => {}
        }
    }

    push_turn_work_rows(s, transcript, projected, slot, rows);
    cards.sort_by_key(|(media, _)| *media);
    rows.extend(cards.into_iter().map(|(_, row)| row));
    rows.push(RowSpec {
        key: RowKey::Answer(turn.key.clone()),
        kind: RowKind::Answer(slot),
    });
}

fn push_turn_work_rows(
    s: &Desktop,
    transcript: &crate::model::Transcript,
    projected: &ProjectedTurn,
    slot: TurnSlot,
    rows: &mut Vec<RowSpec>,
) {
    let m = &s.model;
    let turn = &projected.spec;
    if projected.live {
        rows.push(RowSpec {
            key: RowKey::LiveWorking(turn.key.clone()),
            kind: RowKind::LiveWorkingHeader(slot),
        });
        if !projected.work.is_empty() {
            let mut active = Vec::new();
            let mut settled = Vec::new();
            for &(index, streaming) in &projected.work {
                if let Some(item) = item_by_index(transcript, index) {
                    if fold::is_live_work_item(item, streaming) {
                        active.push((index, item, streaming));
                    } else {
                        settled.push((index, item, streaming));
                    }
                }
            }
            if settled.len() > 3 {
                let fold_key = format!("{}-live-earlier", turn.key);
                let open = m.is_fold_open(&fold_key, false);
                rows.push(RowSpec {
                    key: RowKey::LiveEarlier(turn.key.clone()),
                    kind: RowKind::LiveEarlierHeader(slot),
                });
                if open {
                    for (index, item, streaming) in settled {
                        push_work_entry(s, rows, index, item, streaming, true);
                    }
                }
            } else {
                for (index, item, streaming) in settled {
                    push_work_entry(s, rows, index, item, streaming, false);
                }
            }
            for (index, item, streaming) in active {
                push_work_entry(s, rows, index, item, streaming, false);
            }
        }
    } else if !projected.work.is_empty() {
        let fold_key = format!("{}-fold", turn.key);
        let open = m.is_fold_open(&fold_key, projected.interrupted);
        rows.push(RowSpec {
            key: RowKey::WorkFold(turn.key.clone()),
            kind: RowKind::WorkFoldHeader(slot),
        });
        if open {
            rows.push(RowSpec {
                key: RowKey::WorkGroupSummary(turn.key.clone()),
                kind: RowKind::WorkGroupSummary(slot),
            });
            for &(index, streaming) in &projected.work {
                if let Some(item) = item_by_index(transcript, index) {
                    push_work_entry(s, rows, index, item, streaming, true);
                }
            }
            rows.push(RowSpec {
                key: RowKey::WorkGroupEnd(turn.key.clone()),
                kind: RowKind::WorkGroupEnd(slot),
            });
        }
    }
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

fn diff_signature(tool: &crate::model::ToolRow) -> ToolDiffKey {
    ToolDiffKey {
        status: tool.status,
        count: tool.record.diffs().count(),
        bytes: tool
            .record
            .diffs()
            .map(|d| {
                d.new_text.len() + d.old_text.as_ref().map_or(0, String::len) + d.skip as usize
            })
            .sum(),
    }
}

fn sync_tool_diffs_range(
    transcript: &crate::model::Transcript,
    start_offset: usize,
    diffs: &mut HashMap<String, (ToolDiffKey, Vec<FileDiff>)>,
) {
    let end = transcript.displayed_history().len() + transcript.acp_partial.len();
    for (item, _) in turn_items(transcript, start_offset, end) {
        if let TimelineItem::Tool(tool) = item
            && tool.record.diffs().next().is_some()
        {
            let sig = diff_signature(tool);
            let unchanged = diffs
                .get(&tool.key)
                .is_some_and(|(prev_sig, _)| *prev_sig == sig);
            if !unchanged {
                let files = tool.record.diffs().map(diff_card::projected_diff).collect();
                diffs.insert(tool.key.clone(), (sig, files));
            }
        }
    }
}

fn rebuild_tool_diffs_all(
    transcript: &crate::model::Transcript,
    prev: &mut HashMap<String, (ToolDiffKey, Vec<FileDiff>)>,
) -> HashMap<String, (ToolDiffKey, Vec<FileDiff>)> {
    let mut next = HashMap::new();
    for item in transcript.items.iter().chain(&transcript.acp_partial) {
        if let TimelineItem::Tool(tool) = item
            && tool.record.diffs().next().is_some()
        {
            let sig = diff_signature(tool);
            let entry = match prev.remove(&tool.key) {
                Some((prev_sig, files)) if prev_sig == sig => (prev_sig, files),
                _ => (
                    sig,
                    tool.record.diffs().map(diff_card::projected_diff).collect(),
                ),
            };
            next.insert(tool.key.clone(), entry);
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
    let has_pending_requests = crate::model::requests::pending(m)
        .any(|request| matches!(request.body, RequestBody::Permission { .. }));
    let forked_from = thread
        .before
        .is_none()
        .then(|| {
            m.selection
                .selected()
                .and_then(|id| m.summary(id))
                .and_then(|sum| sum.forked_from)
        })
        .flatten();
    let scope = TimelineScope {
        epoch: m.connection.epoch,
        page: m.timeline_page_key(),
        transcript_instance: thread.instance,
    };
    let committed_full_rev = thread.committed_full_rev;
    let committed_append_rev = thread.committed_append_rev;
    let live_rev = thread.live_rev;
    let fold_rev = m.timeline.fold_rev;
    let busy = m.busy();

    let rows = &s.widgets.timeline_rows;
    let same_scope = rows.scope.as_ref() == Some(&scope);
    let same_committed_full = same_scope
        && rows.committed_full_rev == committed_full_rev
        && rows.forked_from == forked_from;
    let same_committed = same_committed_full && rows.committed_append_rev == committed_append_rev;
    let same_live = rows.live_rev == live_rev
        && rows.busy == busy
        && rows.has_pending_requests == has_pending_requests
        && rows.has_status == has_status;
    let same_folds = rows.fold_rev == fold_rev;

    if same_committed && same_live && same_folds {
        return;
    }

    let mut index = std::mem::take(&mut s.widgets.timeline_rows.index);
    let mut tool_diffs = std::mem::take(&mut s.widgets.timeline_rows.tool_diffs);

    if !same_scope {
        tool_diffs.clear();
        index.rebuild_all(s, forked_from, has_pending_requests, has_status);
        tool_diffs = rebuild_tool_diffs_all(s.model.transcript(), &mut tool_diffs);
    } else if !same_committed_full || s.model.transcript().acp_start < index.prefix_item_end() {
        index.rebuild_all(s, forked_from, has_pending_requests, has_status);
        tool_diffs = rebuild_tool_diffs_all(s.model.transcript(), &mut tool_diffs);
    } else if same_committed && same_live && !same_folds {
        index.rebuild_rows_for_folds(s, forked_from, has_pending_requests, has_status);
    } else if !same_folds {
        index.rebuild_rows_for_folds(s, forked_from, has_pending_requests, has_status);
        let start = index.reindex_from_tail(s, has_pending_requests, has_status);
        sync_tool_diffs_range(s.model.transcript(), start, &mut tool_diffs);
    } else {
        let start = index.reindex_from_tail(s, has_pending_requests, has_status);
        sync_tool_diffs_range(s.model.transcript(), start, &mut tool_diffs);
    }

    let state = &mut s.widgets.timeline_rows;
    state.scope = Some(scope);
    state.committed_full_rev = committed_full_rev;
    state.committed_append_rev = committed_append_rev;
    state.live_rev = live_rev;
    state.fold_rev = fold_rev;
    state.busy = busy;
    state.forked_from = forked_from;
    state.has_pending_requests = has_pending_requests;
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
    t.k.dark.hash(&mut hasher);
    m.timeline.copied_key.hash(&mut hasher);
    m.timeline.open_plan_menu.hash(&mut hasher);
    m.timeline.wrapped_code.len().hash(&mut hasher);
    for key in &m.timeline.wrapped_code {
        key.hash(&mut hasher);
    }
    s.widgets.open_thread_media.len().hash(&mut hasher);
    for request in crate::model::requests::pending(m) {
        if matches!(request.body, RequestBody::Permission { .. }) {
            request.id.hash(&mut hasher);
        }
    }
    std::mem::discriminant(&m.connection.status).hash(&mut hasher);
    if let Some(selected) = m.selection.selected() {
        if let Some(summary) = m.summary(selected) {
            let shelf = crate::model::sidebar::effective_shelf(summary, m.clock_ms());
            std::mem::discriminant(&shelf).hash(&mut hasher);
            summary.lifecycle.snoozed_until.hash(&mut hasher);
            if shelf == viz_client::protocol::Shelf::Snoozed {
                (m.clock_ms() / 60_000).hash(&mut hasher);
            }
        }
        for task in m.tasks() {
            if task.parent == selected
                && matches!(
                    task.status,
                    viz_client::protocol::TaskStatus::Running
                        | viz_client::protocol::TaskStatus::Queued
                )
            {
                task.id.hash(&mut hasher);
                std::mem::discriminant(&task.status).hash(&mut hasher);
                task.thread.hash(&mut hasher);
            }
        }
        for thread in m.cache().threads() {
            if thread.parent == Some(selected)
                && matches!(
                    thread.attention,
                    Some(
                        viz_client::protocol::Attention::Approval
                            | viz_client::protocol::Attention::Question
                    )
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
        && s.model.transcript().before.is_some()
        && s.model.history_request().is_none();
    if paging {
        s.dispatch_local(Msg::Timeline(TimelineMsg::LoadEarlier));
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
            let item = item_by_index(s.model.transcript(), item_index)?;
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
        s.dispatch_local(Msg::Timeline(TimelineMsg::LoadImages(images)));
    }
    if requests.is_empty() {
        paging
    } else {
        s.dispatch_local(Msg::Timeline(TimelineMsg::HydrateEntries(requests)));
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
    let transcript = s.model.transcript();
    let media = &mut s.widgets.open_thread_media;
    media.sync(s.model.active_env_key(), Some(thread));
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
    let has_pending_requests = crate::model::requests::pending(m)
        .any(|request| matches!(request.body, RequestBody::Permission { .. }));
    let is_empty = thread.items.is_empty()
        && thread.before.is_none()
        && !m.busy()
        && !has_pending_requests
        && !has_status
        && crate::model::requests::pending(m).next().is_none();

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
            s.dispatch_local(Msg::Timeline(TimelineMsg::SetFarFromBottom(far)));
            true
        })
        .child(body)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.k));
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
        s.dispatch_local(Msg::Timeline(TimelineMsg::LoadLater));
        true
    } else if prior == Some(false) && !has_newer {
        s.dispatch_local(Msg::Timeline(TimelineMsg::ScrollToEnd));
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
        TimelineItem::Continued { resumed, .. } => {
            return lane(dividers::continued_divider(
                &item_row_key(item),
                *resumed,
                t,
            ));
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
            TimelineItem::TaskResult(_) => "Task result",
            _ => "Compaction summary",
        };
        let action = rune_kit::Button::new(format!("View full {}", title.to_lowercase()))
            .variant(rune_kit::ButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .disabled(!s.model.connected())
            .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
                s.dispatch(
                    Msg::Timeline(TimelineMsg::OpenEntryPreview {
                        key: key.clone(),
                        entry,
                        title: title.into(),
                    }),
                    tx,
                );
            })
            .build(&t.k)
            .key("view-entry");
        lane(col().child(card).child(action))
    } else {
        lane(card)
    }
}

fn render_answer(s: &Desktop, turn: &TurnView<'_>, is_latest: bool, t: &Theme) -> El {
    let footer = assistant_row::turn_footer(s, turn, is_latest, t);
    let streaming = turn.prose.iter().any(|(_, streaming)| *streaming);
    let mut answer = col().w_full().max_w(READING_WIDTH).pb(S16);
    if footer.is_some() || !streaming {
        answer = answer.hover_group();
    }
    for (item, streaming) in &turn.prose {
        if let TimelineItem::Text {
            key, text: source, ..
        } = item
        {
            answer = answer.child(assistant_row::prose(s, key, source, *streaming, t));
        }
    }
    if let Some(files) = changed_files::changed_files_card(s, turn, t) {
        answer = answer.child(files);
    }
    for (key, reason, words) in &turn.statuses {
        let redundant_cancel = **reason == viz_client::protocol::StopReason::Cancelled
            && (!turn.work.is_empty() || turn.end.is_some());
        if !redundant_cancel {
            answer = answer.child(dividers::status_divider(key, reason, words, t));
        }
    }
    for (key, kind, message) in &turn.notices {
        if let Some(banner) = dividers::error_banner(s, key, *kind, message, is_latest, t) {
            answer = answer.child(banner);
        }
    }
    let answer = answer.children(footer);
    if !streaming && !turn.changed_files.is_empty() {
        motion::fold_row(answer)
    } else {
        answer
    }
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
    let mut pill = row()
        .key("scroll-to-end")
        .role("button")
        .label("Jump to latest")
        .h(Size::Compact.height())
        .px(S12)
        .gap(S6)
        .center_y()
        .radius(RADIUS_PILL)
        .fill(t.surface_raised)
        .border(HAIRLINE, t.border_overlay)
        .hover(t.hover_wash)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
        .on_press_tx(|s: &mut Desktop, tx: &mut Tx| {
            s.dispatch(Msg::Timeline(TimelineMsg::ScrollToEnd), tx);
        });
    if unseen {
        pill = pill.child(ui::dot(t.accent));
    }
    pill = pill
        .child(
            icon(&ui::ARROW_DOWN, ICON_SMALL)
                .color(t.text_secondary)
                .a11y_hidden(),
        )
        .child(
            text(if unseen {
                "New activity"
            } else {
                "Jump to latest"
            })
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
