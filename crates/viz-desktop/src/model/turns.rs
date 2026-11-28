//! Pure turn grouping and changed-files aggregation for T3-style timeline
//! rendering.

use std::collections::BTreeMap;

use viz_client::protocol::CompactionStatus;

use super::{ErrorKind, Model, RunSummaryRow, TimelineItem, ToolBadge, Transcript, relative_path};

/// One projected conversation turn ready for the timeline renderer.
#[derive(Debug)]
pub struct TurnView<'a> {
    /// Stable element key for the turn container.
    pub key: String,
    /// True when the turn began via `Continued` rather than a user prompt.
    pub continued: bool,
    /// Intermediate work-log entries (reasoning, tools, subagent messages).
    pub work: Vec<(&'a TimelineItem, bool)>,
    /// Whether compaction is currently in progress in this turn.
    pub compaction: Option<CompactionStatus>,
    /// Assistant prose blocks (item, streaming flag).
    pub prose: Vec<(&'a TimelineItem, bool)>,
    /// Non-default stop-reason dividers inside this turn.
    pub statuses: Vec<(&'a str, &'a viz_client::protocol::StopReason, &'a str)>,
    /// Inline error banners produced by this turn.
    pub notices: Vec<(&'a str, ErrorKind, &'a str)>,
    /// Settled turn boundary carrying answer text, stop reason, and usage.
    pub end: Option<&'a RunSummaryRow>,
    /// Files modified by tool calls in this turn, aggregated with line stats.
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
#[derive(Debug)]
pub struct TurnSpec {
    pub key: String,
    pub start: usize,
    pub end: usize,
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

/// Indexes turn boundaries without inspecting the contents of tools or prose.
pub fn turn_specs(transcript: &Transcript) -> Vec<TurnSpec> {
    let count = transcript.displayed_history().len() + transcript.acp_partial.len();
    let mut specs: Vec<TurnSpec> = Vec::new();
    let mut stack_users = false;
    for (index, (item, _)) in turn_items(transcript, 0, count).enumerate() {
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

/// Projects a mounted turn, including its file statistics and live state.
pub fn project_turn<'a>(
    model: &Model,
    transcript: &'a Transcript,
    spec: &TurnSpec,
    last: bool,
    with_files: bool,
) -> TurnView<'a> {
    let mut turn: TurnView<'a> = new_turn(spec.key.clone());
    for (item, streaming) in turn_items(transcript, spec.start, spec.end) {
        match item {
            TimelineItem::Continued { .. } => turn.continued = true,
            other => push_turn_item(&mut turn, other, streaming),
        }
    }

    if with_files {
        turn.changed_files = changed_files(model, &turn.work);
    }
    turn.interrupted = turn
        .end
        .and_then(|end| end.end.stop_reason.as_ref())
        .is_some_and(|r| *r == viz_client::protocol::StopReason::Cancelled)
        || turn
            .statuses
            .iter()
            .any(|(_, reason, _)| **reason == viz_client::protocol::StopReason::Cancelled);
    turn.live = last && !model.detached() && turn.end.is_none() && (model.busy()
        || turn.work.iter().any(|(item, streaming)| {
            *streaming
                || matches!(
                    item,
                    TimelineItem::Tool(tool) if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running)
                )
        }) || turn.prose.iter().any(|(_, streaming)| *streaming));
    turn
}

fn changed_files(model: &Model, work: &[(&TimelineItem, bool)]) -> Vec<ChangedFile> {
    let mut files: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    for (item, _) in work {
        if let TimelineItem::Tool(tool) = item {
            for diff in tool.record.diffs() {
                let rel = relative_path(model, &diff.path).to_owned();
                let entry = files.entry(rel).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(diff.added);
                entry.1 = entry.1.saturating_add(diff.removed);
            }
        }
    }
    files
        .into_iter()
        .map(|(path, (added, removed))| ChangedFile {
            path,
            added,
            removed,
        })
        .collect()
}

const fn new_turn(key: String) -> TurnView<'static> {
    TurnView {
        key,
        continued: false,
        work: Vec::new(),
        compaction: None,
        prose: Vec::new(),
        statuses: Vec::new(),
        notices: Vec::new(),
        end: None,
        changed_files: Vec::new(),
        live: false,
        interrupted: false,
        started_at: None,
        ended_at: None,
    }
}

fn push_turn_item<'a>(turn: &mut TurnView<'a>, item: &'a TimelineItem, streaming: bool) {
    match item {
        TimelineItem::Text {
            started_at,
            ended_at,
            ..
        } => {
            record_span(turn, *started_at, *ended_at);
            turn.prose.push((item, streaming));
        }
        TimelineItem::Thinking {
            started_at,
            ended_at,
            ..
        } => {
            record_span(turn, *started_at, *ended_at);
            turn.work.push((item, streaming));
        }
        TimelineItem::Tool(tool) => {
            if tool.record.review.is_some() && tool.status != ToolBadge::Failed {
                return;
            }
            record_span(turn, tool.record.started_at, tool.record.ended_at);
            turn.work.push((item, streaming));
        }
        TimelineItem::Plan(plan) => {
            record_span(turn, plan.at, plan.at);
        }
        TimelineItem::Compaction(notice) => {
            let s = (notice.started_at > 0).then_some(notice.started_at);
            let e = (notice.ended_at > 0).then_some(notice.ended_at);
            record_span(turn, s, e);
            if turn.compaction != Some(CompactionStatus::InProgress) {
                turn.compaction = Some(notice.status);
            }
        }
        TimelineItem::TurnStatus {
            key,
            stop_reason,
            text,
        } => turn
            .statuses
            .push((key.as_str(), stop_reason, text.as_str())),
        TimelineItem::Notice { key, kind, text } => {
            turn.notices.push((key.as_str(), *kind, text.as_str()));
        }
        TimelineItem::TurnEnd(end) => {
            record_span(turn, end.started_at, end.ended_at);
            turn.end = Some(end);
        }
        TimelineItem::User(_)
        | TimelineItem::Continued { .. }
        | TimelineItem::TaskResult(_)
        | TimelineItem::Media(_) => {}
    }
}

fn record_span(turn: &mut TurnView<'_>, start: Option<i64>, end: Option<i64>) {
    if let Some(s) = start.filter(|&v| v > 0) {
        turn.started_at = Some(turn.started_at.map_or(s, |prev| prev.min(s)));
    }
    if let Some(e) = end.or(start).filter(|&v| v > 0) {
        turn.ended_at = Some(turn.ended_at.map_or(e, |prev| prev.max(e)));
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

/// Stable virtual-row key for a turn's assistant answer row.
#[must_use]
pub fn answer_key(turn: &TurnSpec) -> String {
    format!("{}-answer", turn.key)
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
        turn_items(transcript, turn.start, turn.end).find_map(|(item, _)| {
            if key != item.key() && key.strip_suffix("-row") != Some(item.key()) {
                return None;
            }
            let mut folds = [None, None, None];
            let selector = match item {
                TimelineItem::User(_) | TimelineItem::TaskResult(_) => item_row_key(item),
                TimelineItem::Compaction(_) => {
                    folds[0] = Some(format!("{key}-summary"));
                    key.to_owned()
                }
                TimelineItem::Text { .. } => format!("{}/{key}", answer_key(&turn)),
                TimelineItem::Thinking { .. } | TimelineItem::Tool(_) => {
                    folds[0] = Some(format!("{}-fold", turn.key));
                    folds[1] = Some(format!("{}-live-earlier", turn.key));
                    if matches!(item, TimelineItem::Thinking { .. }) {
                        folds[2] = Some(key.to_owned());
                    }
                    key.to_owned()
                }
                _ => return None,
            };
            Some(MessageTarget { selector, folds })
        })
    })
}
