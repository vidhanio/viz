//! Ordered timeline model for a thread transcript, replacing raw turn
//! grouping and presentation projections.
//!
//! [`TimelineModel`] merges committed entries, turn summaries (including
//! entryless terminal turns), and the live streaming overlay into structured,
//! UI-neutral item views.

use std::collections::{HashMap, HashSet};

use viz_client::{FleetState, ThreadKey, ThreadView, short_thread_id};
use viz_protocol::{
    AttachmentRef, DeltaKind, Entry, EntryData, EntryId, PlanEntry, PlanStatus, ThreadRef,
    ToolCall, ToolKind, ToolStatus, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary,
};

use crate::presentation::{
    DIFF_PREVIEW_LINES, DiffPreview, ToolOutputPreview, diff_preview, outcome_label,
    tool_output_preview,
};

/// A prompt submitted to the thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptItem {
    /// Committed prompt entry, or `None` for an entryless terminal turn's
    /// prompt from its summary.
    pub entry_id: Option<EntryId>,
    pub text: String,
    pub attachments: Vec<AttachmentRef>,
    pub origin: TurnOrigin,
}

/// Assistant prose output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextItem {
    pub entry_id: EntryId,
    pub text: String,
    /// Whether streamed overlay text contributed or the item is overlay-only.
    pub streaming: bool,
}

/// Assistant reasoning/thinking output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThoughtItem {
    pub entry_id: EntryId,
    pub text: String,
    /// Whether streamed overlay text contributed or the item is overlay-only.
    pub streaming: bool,
}

/// Error entry surfaced during execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorItem {
    pub entry_id: EntryId,
    pub message: String,
}

/// Context compaction summary entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionItem {
    pub entry_id: EntryId,
    pub summary: String,
}

/// Owned tool-call view with bounded output and structured diff previews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolView {
    pub entry_id: EntryId,
    pub title: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub command: Option<String>,
    pub path: Option<String>,
    /// Truncated output preview including streamed tool output.
    pub output: ToolOutputPreview,
    /// Structured line and word diff preview.
    pub diff: DiffPreview,
}

impl ToolView {
    /// Short human-readable kind label.
    #[must_use]
    pub const fn kind_label(&self) -> &'static str {
        match self.kind {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Write => "write",
            ToolKind::Bash => "bash",
            ToolKind::Search => "search",
            ToolKind::Fetch => "fetch",
            ToolKind::Plan => "plan",
            ToolKind::Other => "tool",
        }
    }

    /// Short human-readable status label.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        match self.status {
            ToolStatus::Running => "running",
            ToolStatus::Completed => "done",
            ToolStatus::Failed => "failed",
        }
    }

    /// Trimmed title, when non-empty.
    #[must_use]
    pub fn title_text(&self) -> Option<&str> {
        let title = self.title.trim();
        (!title.is_empty()).then_some(title)
    }

    /// Command lines, when this call ran a shell command.
    pub fn command_lines(&self) -> impl Iterator<Item = &str> {
        self.command
            .as_deref()
            .into_iter()
            .flat_map(|command| command.split('\n'))
    }
}

/// Plan checklist with progress counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanCard {
    pub entry_id: EntryId,
    pub entries: Vec<PlanEntry>,
    pub completed: usize,
    pub total: usize,
    pub in_progress: usize,
}

impl PlanCard {
    /// Number of pending steps.
    #[must_use]
    pub const fn pending(&self) -> usize {
        self.total
            .saturating_sub(self.completed)
            .saturating_sub(self.in_progress)
    }

    /// `completed/total` progress label.
    #[must_use]
    pub fn progress_label(&self) -> String {
        format!("{}/{}", self.completed, self.total)
    }
}

/// Subagent task result linked into the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentLink {
    pub entry_id: EntryId,
    pub child: ThreadRef,
    pub title: String,
    pub outcome: TurnOutcome,
    pub summary: String,
}

impl SubagentLink {
    /// Trimmed title, falling back to the short child thread identifier.
    #[must_use]
    pub fn display_title(&self) -> String {
        let title = self.title.trim();
        if title.is_empty() {
            short_thread_id(&self.child.thread_id)
        } else {
            title.to_owned()
        }
    }

    /// Terminal outcome label.
    #[must_use]
    pub const fn outcome_label(&self) -> &'static str {
        outcome_label(self.outcome)
    }

    /// Short child identity label, such as `@thr_…`.
    #[must_use]
    pub fn identity(&self) -> String {
        format!("@{}", short_thread_id(&self.child.thread_id))
    }

    /// Trimmed result summary, when present.
    #[must_use]
    pub fn summary_text(&self) -> Option<&str> {
        let summary = self.summary.trim();
        (!summary.is_empty()).then_some(summary)
    }
}

/// Entryless failed/interrupted/cancelled turn rendered with its prompt and
/// outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrylessTurnItem {
    pub turn_id: TurnId,
    pub prompt: PromptItem,
    pub outcome: TurnOutcome,
    pub error: Option<String>,
}

impl EntrylessTurnItem {
    /// Terminal outcome label.
    #[must_use]
    pub const fn outcome_label(&self) -> &'static str {
        outcome_label(self.outcome)
    }
}

/// One structured timeline item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineItem {
    Prompt(PromptItem),
    Text(TextItem),
    Thought(ThoughtItem),
    Tool(ToolView),
    Error(ErrorItem),
    Compaction(CompactionItem),
    Plan(PlanCard),
    Subagent(SubagentLink),
    EntrylessTurn(EntrylessTurnItem),
}

/// One turn's timeline items, optionally paired with its summary.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineTurn {
    pub turn_id: Option<TurnId>,
    pub summary: Option<TurnSummary>,
    pub outcome: Option<TurnOutcome>,
    pub error: Option<String>,
    pub items: Vec<TimelineItem>,
}

impl TimelineTurn {
    /// Whether this turn has no rendered items.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Origin label of this turn's summary.
    #[must_use]
    pub fn origin_label(&self) -> Option<&'static str> {
        self.summary
            .as_ref()
            .map(|summary| origin_label(summary.origin))
    }

    /// Status label of this turn's summary.
    #[must_use]
    pub fn status_label(&self) -> Option<&'static str> {
        self.summary
            .as_ref()
            .map(|summary| status_label(summary.status))
    }
}

/// Ordered timeline for one loaded thread.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimelineModel {
    pub items: Vec<TimelineTurn>,
}

impl TimelineModel {
    /// Empty timeline.
    #[must_use]
    pub const fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Projects `view`'s committed entries, turns, and streaming overlay.
    #[expect(
        clippy::too_many_lines,
        reason = "one projection pass builds every turn, item, and streamed entry in order"
    )]
    #[must_use]
    pub fn from_view(view: &ThreadView) -> Self {
        let mut items: Vec<TimelineTurn> = Vec::new();
        for group in turn_groups(view) {
            let summary = group.summary;
            let outcome = summary.and_then(|summary| summary.status.outcome());
            let mut turn = TimelineTurn {
                turn_id: group.turn_id.cloned(),
                summary: summary.cloned(),
                outcome,
                error: summary.and_then(|summary| summary.error.clone()),
                items: Vec::new(),
            };
            for entry in &group.entries {
                turn.items.push(item_from_entry(view, entry));
            }
            if group.entries.is_empty()
                && let (Some(summary), Some(outcome)) = (summary, outcome)
                && outcome != TurnOutcome::Completed
            {
                turn.items
                    .push(TimelineItem::EntrylessTurn(EntrylessTurnItem {
                        turn_id: summary.id.clone(),
                        prompt: PromptItem {
                            entry_id: None,
                            text: summary.prompt.text.clone(),
                            attachments: summary.prompt.attachments.clone(),
                            origin: summary.origin,
                        },
                        outcome,
                        error: summary.error.clone(),
                    }));
            }
            if turn.items.is_empty() && turn.outcome == Some(TurnOutcome::Completed) {
                continue;
            }
            items.push(turn);
        }
        let mut streaming: Vec<TimelineItem> = Vec::new();
        for (entry_id, overlay) in view.streamed_entries() {
            let text = overlay.text(DeltaKind::Text);
            if !text.is_empty() {
                streaming.push(TimelineItem::Text(TextItem {
                    entry_id: entry_id.clone(),
                    text: text.to_owned(),
                    streaming: true,
                }));
            }
            let thought = overlay.text(DeltaKind::Thought);
            if !thought.is_empty() {
                streaming.push(TimelineItem::Thought(ThoughtItem {
                    entry_id: entry_id.clone(),
                    text: thought.to_owned(),
                    streaming: true,
                }));
            }
        }
        if !streaming.is_empty() {
            let running_id = view.detail().running_turn.as_ref().map(|turn| &turn.id);
            let running_index = items.iter().rposition(|turn| {
                turn.summary
                    .as_ref()
                    .is_some_and(|summary| summary.status == TurnStatus::Running)
                    || turn
                        .turn_id
                        .as_ref()
                        .is_some_and(|id| running_id == Some(id))
            });
            if let Some(index) = running_index {
                items[index].items.extend(streaming);
            } else {
                items.push(TimelineTurn {
                    turn_id: None,
                    summary: None,
                    outcome: None,
                    error: None,
                    items: streaming,
                });
            }
        }
        Self { items }
    }

    /// Projects `key`'s loaded thread from `fleet`, if present.
    #[must_use]
    pub fn from_fleet(fleet: &FleetState, key: &ThreadKey) -> Option<Self> {
        fleet.thread(key).map(Self::from_view)
    }

    /// Whether the timeline has no turns.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// All timeline items in turn/order sequence.
    pub fn iter_items(&self) -> impl Iterator<Item = &TimelineItem> {
        self.items.iter().flat_map(|turn| &turn.items)
    }
}

fn item_from_entry(view: &ThreadView, entry: &Entry) -> TimelineItem {
    let entry_id = entry.id.clone();
    match &entry.data {
        EntryData::Prompt {
            text,
            attachments,
            origin,
        } => TimelineItem::Prompt(PromptItem {
            entry_id: Some(entry_id),
            text: text.clone(),
            attachments: attachments.clone(),
            origin: *origin,
        }),
        EntryData::Text { .. } => {
            let text = view.composed_text(entry);
            let streaming = view
                .overlay()
                .get(&entry_id)
                .is_some_and(|overlay| !overlay.text(DeltaKind::Text).is_empty());
            TimelineItem::Text(TextItem {
                entry_id,
                text,
                streaming,
            })
        }
        EntryData::Thought { .. } => {
            let text = view.composed_text(entry);
            let streaming = view
                .overlay()
                .get(&entry_id)
                .is_some_and(|overlay| !overlay.text(DeltaKind::Thought).is_empty());
            TimelineItem::Thought(ThoughtItem {
                entry_id,
                text,
                streaming,
            })
        }
        EntryData::Tool(call) => TimelineItem::Tool(tool_view(&entry_id, call)),
        EntryData::Error { message } => TimelineItem::Error(ErrorItem {
            entry_id,
            message: message.clone(),
        }),
        EntryData::Compaction { summary } => TimelineItem::Compaction(CompactionItem {
            entry_id,
            summary: summary.clone(),
        }),
        EntryData::Plan { entries } => TimelineItem::Plan(plan_card(entry_id, entries)),
        EntryData::TaskResult {
            child,
            title,
            status,
            summary,
        } => TimelineItem::Subagent(SubagentLink {
            entry_id,
            child: child.clone(),
            title: title.clone(),
            outcome: *status,
            summary: summary.clone(),
        }),
    }
}

fn tool_view(entry_id: &EntryId, call: &ToolCall) -> ToolView {
    let output = tool_output_preview(call);
    let diff = call
        .diff
        .as_ref()
        .map_or_else(DiffPreview::default, |diff| {
            diff_preview(diff, call.path.as_deref(), DIFF_PREVIEW_LINES)
        });
    ToolView {
        entry_id: entry_id.clone(),
        title: call.title.trim().to_owned(),
        kind: call.kind,
        status: call.status,
        command: call.command.clone(),
        path: call.path.clone(),
        output,
        diff,
    }
}

fn plan_card(entry_id: EntryId, entries: &[PlanEntry]) -> PlanCard {
    PlanCard {
        entry_id,
        entries: entries.to_vec(),
        completed: entries
            .iter()
            .filter(|entry| entry.status == PlanStatus::Completed)
            .count(),
        total: entries.len(),
        in_progress: entries
            .iter()
            .filter(|entry| entry.status == PlanStatus::InProgress)
            .count(),
    }
}

/// One turn's entries paired with its summary, when available.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnGroup<'a> {
    pub turn_id: Option<&'a TurnId>,
    pub summary: Option<&'a TurnSummary>,
    pub entries: Vec<&'a Entry>,
}

impl TurnGroup<'_> {
    /// Whether this group carries entries or summary for `turn_id`.
    #[must_use]
    pub fn contains(&self, turn_id: &TurnId) -> bool {
        self.turn_id == Some(turn_id) || self.summary.is_some_and(|summary| &summary.id == turn_id)
    }

    /// Origin label of this group's turn summary.
    #[must_use]
    pub fn origin_label(&self) -> Option<&'static str> {
        self.summary.map(|summary| origin_label(summary.origin))
    }

    /// Status label of this group's turn summary.
    #[must_use]
    pub fn status_label(&self) -> Option<&'static str> {
        self.summary.map(|summary| status_label(summary.status))
    }
}

const fn origin_label(origin: TurnOrigin) -> &'static str {
    match origin {
        TurnOrigin::User => "user",
        TurnOrigin::Agent => "agent",
        TurnOrigin::Discord => "discord",
        TurnOrigin::Timer => "timer",
    }
}

const fn status_label(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Interrupted => "interrupted",
    }
}

/// Groups ordered `entries` by turn and pairs each group with its summary.
#[must_use]
pub fn group_turns<'a>(entries: &'a [Entry], turns: &'a [TurnSummary]) -> Vec<TurnGroup<'a>> {
    let summaries: HashMap<&TurnId, &TurnSummary> =
        turns.iter().map(|summary| (&summary.id, summary)).collect();
    let mut groups: Vec<TurnGroup<'a>> = Vec::new();
    let mut seen_turns: HashSet<&TurnId> = HashSet::new();
    for entry in entries {
        let turn_id = entry.turn_id.as_ref();
        if let Some(id) = turn_id {
            let _inserted = seen_turns.insert(id);
        }
        let extends_last = groups.last().is_some_and(|group| group.turn_id == turn_id);
        if !extends_last {
            groups.push(TurnGroup {
                turn_id,
                summary: turn_id.and_then(|id| summaries.get(id).copied()),
                entries: Vec::new(),
            });
        }
        if let Some(group) = groups.last_mut() {
            group.entries.push(entry);
        }
    }
    let mut missing: Vec<&TurnSummary> = turns
        .iter()
        .filter(|summary| summary.status.outcome().is_some() && !seen_turns.contains(&summary.id))
        .collect();
    missing.sort_by_key(|summary| summary.seq);
    let mut merged: Vec<TurnGroup<'a>> = Vec::with_capacity(groups.len() + missing.len());
    let mut missing_iter = missing.into_iter().peekable();
    for group in groups {
        if let Some(known) = group.summary {
            while missing_iter
                .peek()
                .is_some_and(|summary| summary.seq < known.seq)
            {
                let Some(summary) = missing_iter.next() else {
                    break;
                };
                merged.push(TurnGroup {
                    turn_id: Some(&summary.id),
                    summary: Some(summary),
                    entries: Vec::new(),
                });
            }
        }
        merged.push(group);
    }
    for summary in missing_iter {
        merged.push(TurnGroup {
            turn_id: Some(&summary.id),
            summary: Some(summary),
            entries: Vec::new(),
        });
    }
    merged
}

/// Groups a loaded thread's entries, turns, and running turn for rendering.
#[must_use]
pub fn turn_groups(view: &ThreadView) -> Vec<TurnGroup<'_>> {
    let mut groups = group_turns(view.entries(), view.turns());
    if let Some(running) = &view.detail().running_turn
        && !contains_turn(&groups, &running.id)
    {
        let summary = find_turn(view.turns(), &running.id).unwrap_or(running);
        groups.push(TurnGroup {
            turn_id: Some(&summary.id),
            summary: Some(summary),
            entries: Vec::new(),
        });
    }
    groups
}

fn contains_turn(groups: &[TurnGroup<'_>], turn: &TurnId) -> bool {
    groups.iter().any(|group| {
        group.turn_id == Some(turn) || group.summary.is_some_and(|summary| &summary.id == turn)
    })
}

fn find_turn<'a>(turns: &'a [TurnSummary], id: &TurnId) -> Option<&'a TurnSummary> {
    turns.iter().find(|summary| &summary.id == id)
}
