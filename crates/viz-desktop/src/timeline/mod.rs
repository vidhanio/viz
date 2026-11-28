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
use viz_client::protocol::{ForkSource, RequestBody, ThreadId};

use self::{user_row::StackPos, work_log::EntryDetail};
use crate::{
    app::{Desktop, motion_switch},
    model::{
        TimelineItem, ToolBadge, TurnSpec, TurnView, answer_key, item_row_key, project_turn,
        turn_items, turn_specs,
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct RowRevision {
    epoch: u64,
    page: String,
    transcript_rev: u64,
    fold_rev: u64,
    busy: bool,
    forked_from: Option<ThreadId>,
    has_pending_requests: bool,
    has_status: bool,
}

/// Indexed timeline rows kept in sync after every dispatch so Rune can anchor
/// the viewport on prepend and glide disclosures directly inside the single
/// growth stack without view-time interior mutability.
#[derive(Default)]
pub struct TimelineRows {
    rev: Option<RowRevision>,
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

#[derive(Default)]
struct RowIndex {
    turns: Vec<TurnSpec>,
    rows: Vec<RowSpec>,
}

struct RowSpec {
    key: String,
    kind: RowKind,
}

#[derive(Clone, Copy)]
enum RowKind {
    ForkedFrom(ForkSource),
    Item(usize, StackPos),
    LiveWorkingHeader(usize),
    LiveEarlierHeader(usize),
    WorkFoldHeader(usize),
    WorkGroupSummary(usize),
    WorkEntry { item: usize, in_fold: bool },
    WorkInspector(usize),
    WorkThoughtPreview(usize),
    WorkGroupEnd(usize),
    Answer(usize),
    BareWorking,
    PendingRequests,
    StatusLines,
}

impl RowIndex {
    #[expect(
        clippy::too_many_lines,
        reason = "flattens all timeline items, work folds, inspectors, and bookends into one virtual growth stack"
    )]
    fn new(
        s: &Desktop,
        forked_from: Option<ForkSource>,
        has_pending_requests: bool,
        has_status: bool,
    ) -> Self {
        let m = &s.model;
        let transcript = m.transcript();
        let turns = turn_specs(transcript);
        let mut rows = Vec::new();
        if let Some(source) = forked_from {
            rows.push(RowSpec {
                key: "forked-from".to_owned(),
                kind: RowKind::ForkedFrom(source),
            });
        }
        for (turn_index, turn) in turns.iter().enumerate() {
            let last = turn_index + 1 == turns.len();
            let user_count = turn_items(transcript, turn.start, turn.end)
                .filter(|(item, _)| matches!(item, TimelineItem::User(_)))
                .count();
            let mut users = 0;
            let mut cards = Vec::new();
            let mut work = Vec::new();
            let mut has_end = false;
            let mut interrupted = false;
            let mut any_live_work = false;
            let mut any_streaming_prose = false;

            for (offset, (item, streaming)) in
                turn_items(transcript, turn.start, turn.end).enumerate()
            {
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
                    key: item_row_key(item),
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
                    TimelineItem::Thinking { .. } => {
                        any_live_work |= fold::is_live_work_item(item, streaming);
                        work.push((index, item, streaming));
                    }
                    TimelineItem::Tool(tool) => {
                        if tool.record.review.is_none() || tool.status == ToolBadge::Failed {
                            any_live_work |= fold::is_live_work_item(item, streaming);
                            work.push((index, item, streaming));
                        }
                    }
                    TimelineItem::Text { .. } => {
                        any_streaming_prose |= streaming;
                    }
                    TimelineItem::TurnStatus { stop_reason, .. } => {
                        if *stop_reason == viz_client::protocol::StopReason::Cancelled {
                            interrupted = true;
                        }
                    }
                    TimelineItem::TurnEnd(end) => {
                        has_end = true;
                        if end.end.stop_reason.as_ref()
                            == Some(&viz_client::protocol::StopReason::Cancelled)
                        {
                            interrupted = true;
                        }
                    }
                    TimelineItem::Notice { .. } => {}
                }
            }

            let live = last
                && !m.detached()
                && !has_end
                && (m.busy() || any_live_work || any_streaming_prose);
            if live {
                rows.push(RowSpec {
                    key: format!("{}-working", turn.key),
                    kind: RowKind::LiveWorkingHeader(turn_index),
                });
                if !work.is_empty() {
                    let mut active = Vec::new();
                    let mut settled = Vec::new();
                    for entry in work {
                        if fold::is_live_work_item(entry.1, entry.2) {
                            active.push(entry);
                        } else {
                            settled.push(entry);
                        }
                    }
                    if settled.len() > 3 {
                        let fold_key = format!("{}-live-earlier", turn.key);
                        let open = m.is_fold_open(&fold_key, false);
                        rows.push(RowSpec {
                            key: fold_key,
                            kind: RowKind::LiveEarlierHeader(turn_index),
                        });
                        if open {
                            for (index, item, streaming) in settled {
                                push_work_entry(s, &mut rows, index, item, streaming, true);
                            }
                        }
                    } else {
                        for (index, item, streaming) in settled {
                            push_work_entry(s, &mut rows, index, item, streaming, false);
                        }
                    }
                    for (index, item, streaming) in active {
                        push_work_entry(s, &mut rows, index, item, streaming, false);
                    }
                }
            } else if !work.is_empty() {
                let fold_key = format!("{}-fold", turn.key);
                let open = m.is_fold_open(&fold_key, interrupted);
                rows.push(RowSpec {
                    key: fold_key,
                    kind: RowKind::WorkFoldHeader(turn_index),
                });
                if open {
                    rows.push(RowSpec {
                        key: format!("{}-group-summary", turn.key),
                        kind: RowKind::WorkGroupSummary(turn_index),
                    });
                    for (index, item, streaming) in work {
                        push_work_entry(s, &mut rows, index, item, streaming, true);
                    }
                    rows.push(RowSpec {
                        key: format!("{}-workgroup-end", turn.key),
                        kind: RowKind::WorkGroupEnd(turn_index),
                    });
                }
            }

            cards.sort_by_key(|(media, _)| *media);
            rows.extend(cards.into_iter().map(|(_, row)| row));
            rows.push(RowSpec {
                key: answer_key(turn),
                kind: RowKind::Answer(turn_index),
            });
        }
        if transcript.items.is_empty() && transcript.acp_partial.is_empty() && m.busy() {
            rows.push(RowSpec {
                key: "working-bare".to_owned(),
                kind: RowKind::BareWorking,
            });
        }
        if has_pending_requests {
            rows.push(RowSpec {
                key: "pending-requests".to_owned(),
                kind: RowKind::PendingRequests,
            });
        }
        if has_status {
            rows.push(RowSpec {
                key: "thread-status-lines".to_owned(),
                kind: RowKind::StatusLines,
            });
        }
        Self { turns, rows }
    }

    fn build(&self, s: &Desktop, index: usize, t: &Theme) -> El {
        let transcript = s.model.transcript();
        let kind = self.rows[index].kind;
        match kind {
            RowKind::ForkedFrom(source) => lane(dividers::forked_from_divider(s, source, t)),
            RowKind::Item(item_index, pos) => {
                let (item, _) = turn_items(transcript, item_index, item_index + 1)
                    .next()
                    .expect("indexed item exists");
                render_item(s, item, pos, t)
            }
            RowKind::LiveWorkingHeader(turn_index)
            | RowKind::LiveEarlierHeader(turn_index)
            | RowKind::WorkFoldHeader(turn_index)
            | RowKind::WorkGroupSummary(turn_index)
            | RowKind::Answer(turn_index) => {
                let last = turn_index + 1 == self.turns.len();
                let turn = project_turn(
                    &s.model,
                    transcript,
                    &self.turns[turn_index],
                    last,
                    matches!(kind, RowKind::Answer(_)),
                );
                match kind {
                    RowKind::LiveWorkingHeader(_) => fold::live_working_header(s, &turn, t),
                    RowKind::LiveEarlierHeader(_) => fold::live_earlier_header(s, &turn, t),
                    RowKind::WorkFoldHeader(_) => fold::completed_fold_header(s, &turn, t),
                    RowKind::WorkGroupSummary(_) => work_log::work_group_summary_row(&turn, t),
                    RowKind::Answer(_) => render_answer(s, &turn, last, t),
                    _ => unreachable!(),
                }
            }
            RowKind::WorkEntry { item, in_fold } => {
                let (entry, streaming) = turn_items(transcript, item, item + 1)
                    .next()
                    .expect("indexed work item exists");
                work_log::entry_header_row(s, entry, streaming, in_fold, t)
            }
            RowKind::WorkInspector(item) => {
                let (entry, streaming) = turn_items(transcript, item, item + 1)
                    .next()
                    .expect("indexed work inspector exists");
                work_log::entry_inspector_row(s, entry, streaming, t)
            }
            RowKind::WorkThoughtPreview(item) => {
                let (entry, _) = turn_items(transcript, item, item + 1)
                    .next()
                    .expect("indexed thought preview exists");
                work_log::thought_live_preview_row(entry, t)
            }
            RowKind::WorkGroupEnd(turn_index) => {
                work_log::work_group_end_row(&self.turns[turn_index].key)
            }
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

fn push_work_entry(
    s: &Desktop,
    rows: &mut Vec<RowSpec>,
    index: usize,
    item: &TimelineItem,
    streaming: bool,
    in_fold: bool,
) {
    rows.push(RowSpec {
        key: item.key().to_owned(),
        kind: RowKind::WorkEntry {
            item: index,
            in_fold,
        },
    });
    if let Some(detail) = work_log::entry_detail(s, item, streaming) {
        match detail {
            EntryDetail::Inspector(key) => rows.push(RowSpec {
                key,
                kind: RowKind::WorkInspector(index),
            }),
            EntryDetail::ThoughtPreview(key) => rows.push(RowSpec {
                key,
                kind: RowKind::WorkThoughtPreview(index),
            }),
        }
    }
}

/// Recomputes [`TimelineRows`] after a state transition whenever the active
/// thread, transcript, fold state, or bookend visibility changed.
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
    let rev = RowRevision {
        epoch: m.connection.epoch,
        page: m.timeline_page_key(),
        transcript_rev: thread.rev,
        fold_rev: m.timeline.fold_rev,
        busy: m.busy(),
        forked_from: forked_from.map(|source| source.thread),
        has_pending_requests,
        has_status,
    };
    if s.widgets.timeline_rows.rev.as_ref() == Some(&rev) {
        return;
    }
    let index = RowIndex::new(s, forked_from, has_pending_requests, has_status);
    let thread = s.model.transcript();
    let mut next_diffs = HashMap::new();
    for item in thread.items.iter().chain(&thread.acp_partial) {
        if let TimelineItem::Tool(tool) = item
            && tool.record.diffs().next().is_some()
        {
            let sig = ToolDiffKey {
                status: tool.status,
                count: tool.record.diffs().count(),
                bytes: tool
                    .record
                    .diffs()
                    .map(|d| {
                        d.new_text.len()
                            + d.old_text.as_ref().map_or(0, String::len)
                            + d.skip as usize
                    })
                    .sum(),
            };
            let entry = match s.widgets.timeline_rows.tool_diffs.remove(&tool.key) {
                Some((prev_sig, files)) if prev_sig == sig => (prev_sig, files),
                _ => (
                    sig,
                    tool.record.diffs().map(diff_card::projected_diff).collect(),
                ),
            };
            next_diffs.insert(tool.key.clone(), entry);
        }
    }
    s.widgets.timeline_rows.tool_diffs = next_diffs;
    s.widgets.timeline_rows.rev = Some(rev);
    s.widgets.timeline_rows.version = s.widgets.timeline_rows.version.wrapping_add(1);
    s.widgets.timeline_rows.index = index;
}

fn build_rows(s: &Desktop, t: &'static Theme) -> El {
    let rows = &s.widgets.timeline_rows;
    let count = rows.index.rows.len();
    let version = rows.version;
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
                .rows
                .get(i)
                .map_or_else(|| format!("row-missing-{i}"), |row| row.key.clone())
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
    let mut seen = HashSet::new();
    let rows = &s.widgets.timeline_rows.index.rows;
    let clamped = range.start.min(rows.len())..range.end.min(rows.len());
    let requests: Vec<_> = rows[clamped]
        .iter()
        .filter_map(|spec| {
            let (RowKind::Item(item_index, _)
            | RowKind::WorkEntry {
                item: item_index, ..
            }
            | RowKind::WorkInspector(item_index)) = spec.kind
            else {
                return None;
            };
            let (item, _) = turn_items(s.model.transcript(), item_index, item_index + 1).next()?;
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
    if requests.is_empty() {
        paging
    } else {
        s.dispatch_local(Msg::Timeline(TimelineMsg::HydrateEntries(requests)));
        true
    }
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
