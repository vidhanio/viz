//! Transcript layout: one wrapped pass over the timeline with clickable hit
//! targets. Reading, searching, and thinking stay on one line; commands,
//! edits, and prompts get a block.

use std::collections::BTreeSet;

use ratatui::{
    style::{Color, Style, Stylize as _},
    text::Span,
};
use viz_app::{
    FleetState, PlanCard, PromptItem, SubagentLink, ThoughtItem, ThreadKey, TimelineItem,
    TimelineModel, TimelineTurn, ToolView,
    presentation::DiffKind,
    protocol::{AttachmentRef, EntryId, ToolKind, ToolStatus, TurnOutcome},
    theme::Appearance,
};

mod render;

use super::{
    diff, markdown, plan,
    text::{Ink, clip_spans, wrap_spans},
};
use crate::{
    app::Hit,
    images::{AttachmentKey, Images},
};

const COLLAPSED_DIFF_LINES: usize = 12;
const COLLAPSED_OUTPUT_LINES: usize = 6;
const FAILED_OUTPUT_LINES: usize = 3;
/// Columns before transcript text, matching the text inside blocks.
const INDENT: usize = 3;
/// Stands in for the animation frame, which paint swaps in so the cached
/// document survives every tick.
const SPINNER: &str = "\u{e000}";

const fn item_entry_id(item: &TimelineItem) -> Option<&EntryId> {
    match item {
        TimelineItem::Prompt(prompt) => prompt.entry_id.as_ref(),
        TimelineItem::Text(text) => Some(&text.entry_id),
        TimelineItem::Thought(thought) => Some(&thought.entry_id),
        TimelineItem::Tool(tool) => Some(&tool.entry_id),
        TimelineItem::Error(error) => Some(&error.entry_id),
        TimelineItem::Compaction(compaction) => Some(&compaction.entry_id),
        TimelineItem::Plan(plan) => Some(&plan.entry_id),
        TimelineItem::Subagent(agent) => Some(&agent.entry_id),
        TimelineItem::EntrylessTurn(_) => None,
    }
}

#[derive(Debug)]
enum VisualRow {
    Text {
        spans: Vec<Span<'static>>,
        background: Option<Color>,
    },
    Image {
        key: AttachmentKey,
        name: String,
        height: u16,
    },
}

impl VisualRow {
    const fn height(&self) -> u16 {
        match self {
            Self::Text { .. } => 1,
            Self::Image { height, .. } => *height,
        }
    }

    const fn is_blank(&self) -> bool {
        match self {
            Self::Text { spans, background } => spans.is_empty() && background.is_none(),
            Self::Image { .. } => false,
        }
    }
}

#[derive(Debug)]
struct RowHit {
    start: usize,
    end: usize,
    hit: Hit,
}

#[derive(Debug)]
struct AttachmentRow {
    start: usize,
    end: usize,
    key: AttachmentKey,
}

#[derive(Debug, Default)]
struct Document {
    rows: Vec<VisualRow>,
    hits: Vec<RowHit>,
    attachments: Vec<AttachmentRow>,
    entry_rows: Vec<(EntryId, usize)>,
    total_height: usize,
}

struct Build<'a> {
    fleet: &'a FleetState,
    key: Option<&'a ThreadKey>,
    expanded: Option<&'a BTreeSet<EntryId>>,
    images: &'a Images,
    ink: &'a Ink,
    width: usize,
}

impl Build<'_> {
    fn is_expanded(&self, entry: &EntryId) -> bool {
        self.expanded.is_some_and(|set| set.contains(entry))
    }

    /// Columns available to indented text.
    fn text_width(&self) -> usize {
        self.width.saturating_sub(INDENT + 1).max(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentKey {
    key: Option<ThreadKey>,
    thread_rev: u64,
    width: usize,
    expanded: Option<Vec<EntryId>>,
    appearance: Appearance,
    has_overlay: bool,
    images_rev: u64,
}

/// One-entry transcript document cache keyed by every layout-visible input.
#[derive(Debug, Default)]
pub struct DocumentCache {
    key: Option<DocumentKey>,
    document: Option<Document>,
}

impl DocumentCache {
    fn get_or_build<'a>(&'a mut self, context: &Build<'_>, appearance: Appearance) -> &'a Document {
        let view = context.key.and_then(|key| context.fleet.thread(key));
        let key = DocumentKey {
            key: context.key.cloned(),
            thread_rev: view.map_or(0, viz_client::ThreadView::thread_rev),
            width: context.width,
            expanded: context
                .expanded
                .map(|set| set.iter().cloned().collect::<Vec<_>>()),
            appearance,
            has_overlay: view.is_some_and(|view| !view.overlay().is_empty()),
            images_rev: context.images.layout_rev(),
        };
        if self.key.as_ref() != Some(&key) || self.document.is_none() {
            self.document = Some(Document::build(context));
            self.key = Some(key);
        }
        self.document
            .as_ref()
            .expect("document cache is populated before use")
    }
}

/// How an item sits against its neighbours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// One line that stacks tightly with other one-line items.
    Inline,
    /// Set apart by blank rows.
    Block,
}

impl Document {
    fn build(context: &Build<'_>) -> Self {
        let mut document = Self::default();
        if context.width == 0 {
            return document;
        }
        let model = context
            .key
            .and_then(|key| TimelineModel::from_fleet(context.fleet, key))
            .unwrap_or_default();
        for turn in &model.items {
            document.push_turn(context, turn);
        }
        while document.rows.last().is_some_and(VisualRow::is_blank) {
            let _ = document.rows.pop();
            document.total_height = document.total_height.saturating_sub(1);
        }
        document
    }

    fn push_turn(&mut self, context: &Build<'_>, turn: &TimelineTurn) {
        let mut previous = Flow::Block;
        for item in &turn.items {
            let flow = item_flow(context, item);
            if previous == Flow::Inline && flow == Flow::Block {
                self.push_blank();
            }
            let start = self.total_height;
            self.push_item(context, item);
            if let Some(entry_id) = item_entry_id(item) {
                self.entry_rows.push((entry_id.clone(), start));
            }
            if flow == Flow::Block {
                self.push_blank();
            }
            previous = flow;
        }
        if previous == Flow::Inline {
            self.push_blank();
        }
        if let Some(error) = turn.error.as_deref().map(str::trim)
            && !error.is_empty()
        {
            self.push_error(context, error);
            self.push_blank();
        }
        self.push_turn_footer(context, turn);
    }

    /// How long the turn took, and how it ended when it did not just finish.
    fn push_turn_footer(&mut self, context: &Build<'_>, turn: &TimelineTurn) {
        let ink = context.ink;
        let Some((summary, ended)) = turn
            .summary
            .as_ref()
            .and_then(|summary| Some((summary, summary.ended_at?)))
        else {
            return;
        };
        let ending = match turn.outcome {
            Some(TurnOutcome::Completed) | None => None,
            Some(TurnOutcome::Failed) => Some(("failed", ink.danger)),
            Some(TurnOutcome::Cancelled) => Some(("cancelled", ink.muted)),
            Some(TurnOutcome::Interrupted) => Some(("interrupted", ink.muted)),
        };
        let color = ending.map_or(ink.accent, |(_, color)| color);
        let elapsed = duration(ended.saturating_sub(summary.created_at));
        let mut spans = vec!["▣ ".fg(color), elapsed.fg(ink.muted)];
        if let Some((label, color)) = ending {
            spans.push(" · ".fg(ink.faint));
            spans.push(label.fg(color));
        }
        self.push_indented(context, spans);
        self.push_blank();
    }

    fn push_row(&mut self, spans: Vec<Span<'static>>, background: Option<Color>) {
        self.total_height = self.total_height.saturating_add(1);
        self.rows.push(VisualRow::Text { spans, background });
    }

    fn push_blank(&mut self) {
        self.push_row(Vec::new(), None);
    }

    /// One clipped line at the transcript indent.
    fn push_indented(&mut self, context: &Build<'_>, mut spans: Vec<Span<'static>>) {
        spans.insert(0, Span::raw(" ".repeat(INDENT)));
        self.push_row(clip_spans(&spans, context.width), None);
    }

    /// One line inside a block, behind its `bar`.
    fn push_block_row(&mut self, context: &Build<'_>, bar: Color, mut spans: Vec<Span<'static>>) {
        spans.insert(0, "┃".fg(bar));
        spans.insert(1, Span::raw(" ".repeat(INDENT - 1)));
        self.push_row(clip_spans(&spans, context.width), Some(context.ink.surface));
    }

    fn push_block_text(&mut self, context: &Build<'_>, bar: Color, text: &str, color: Color) {
        let span = Span::styled(text.to_owned(), Style::new().fg(color));
        for line in wrap_spans(&[span], context.text_width()) {
            self.push_block_row(context, bar, line);
        }
    }

    fn push_hit(&mut self, start: usize, hit: Hit) {
        let end = self.total_height;
        if end > start {
            self.hits.push(RowHit { start, end, hit });
        }
    }

    fn push_item(&mut self, context: &Build<'_>, item: &TimelineItem) {
        match item {
            TimelineItem::Prompt(prompt) => self.push_prompt(context, prompt),
            TimelineItem::EntrylessTurn(turn) => self.push_prompt(context, &turn.prompt),
            TimelineItem::Text(text) => {
                for line in markdown::render(&text.text, context.text_width(), context.ink) {
                    self.push_indented(context, line.spans);
                }
            }
            TimelineItem::Thought(thought) => self.push_thought(context, thought),
            TimelineItem::Tool(tool) => self.push_tool(context, tool),
            TimelineItem::Error(error) => self.push_error(context, error.message.trim()),
            TimelineItem::Compaction(compaction) => {
                let ink = context.ink;
                let rule = context.width.saturating_sub(INDENT + 11);
                self.push_indented(
                    context,
                    vec![
                        "Compacted ".fg(ink.muted),
                        "─".repeat(rule).fg(ink.hairline),
                    ],
                );
                let summary = compaction.summary.clone().fg(ink.faint);
                for line in wrap_spans(&[summary], context.text_width()) {
                    self.push_indented(context, line);
                }
            }
            TimelineItem::Plan(card) => self.push_plan(context, card),
            TimelineItem::Subagent(agent) => self.push_subagent(context, agent),
        }
    }

    fn push_prompt(&mut self, context: &Build<'_>, prompt: &PromptItem) {
        let ink = context.ink;
        let bar = ink.accent;
        let (images, files): (Vec<_>, Vec<_>) = prompt
            .attachments
            .iter()
            .partition(|attachment| attachment.mime.starts_with("image/"));
        self.push_block_row(context, bar, Vec::new());
        if !prompt.text.trim().is_empty() {
            self.push_block_text(context, bar, &prompt.text, ink.text_strong);
        }
        for file in files {
            let chip = format!(" {} ", file.name)
                .bg(ink.chip_fill)
                .fg(ink.text_secondary);
            self.push_block_row(context, bar, vec![chip]);
        }
        self.push_block_row(context, bar, Vec::new());
        for image in images {
            self.push_image(context, image);
        }
    }

    fn push_image(&mut self, context: &Build<'_>, image: &AttachmentRef) {
        let Some(key) = context.key else {
            return;
        };
        let key = AttachmentKey::new(key, image.digest.clone());
        let height = context
            .images
            .attachment(&key)
            .and_then(|asset| {
                asset
                    .protocol()
                    .map(|protocol| protocol.size().height.max(1))
            })
            .unwrap_or(1);
        let start = self.total_height;
        self.total_height = start.saturating_add(usize::from(height));
        self.rows.push(VisualRow::Image {
            key: key.clone(),
            name: image.name.clone(),
            height,
        });
        self.attachments.push(AttachmentRow {
            start,
            end: self.total_height,
            key,
        });
    }

    fn push_thought(&mut self, context: &Build<'_>, thought: &ThoughtItem) {
        let ink = context.ink;
        let expanded = context.is_expanded(&thought.entry_id);
        let start = self.total_height;
        let text = thought.text.trim();
        let marker = match (thought.streaming, expanded) {
            (true, _) => SPINNER,
            (false, true) => "-",
            (false, false) => "+",
        };
        let mut heading = vec![marker.fg(ink.muted), " Thought".fg(ink.muted)];
        if !expanded {
            // While it streams the newest line says the most.
            let gist = if thought.streaming {
                text.lines().next_back()
            } else {
                text.lines().next()
            };
            let gist = gist.unwrap_or_default().replace("**", "");
            heading.push(format!(": {gist}").fg(ink.faint));
        }
        self.push_indented(context, heading);
        if expanded {
            let body = text.to_owned().fg(ink.muted);
            for line in wrap_spans(&[body], context.text_width().saturating_sub(2).max(1)) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(line);
                self.push_indented(context, spans);
            }
        }
        self.push_hit(start, Hit::Toggle(thought.entry_id.clone()));
    }

    fn push_error(&mut self, context: &Build<'_>, message: &str) {
        let ink = context.ink;
        self.push_block_row(context, ink.danger, Vec::new());
        self.push_block_text(context, ink.danger, message, ink.text_secondary);
        self.push_block_row(context, ink.danger, Vec::new());
    }

    fn push_plan(&mut self, context: &Build<'_>, card: &PlanCard) {
        for line in plan::render_entries(&card.entries, context.text_width(), context.ink) {
            self.push_indented(context, line.spans);
        }
    }

    fn push_subagent(&mut self, context: &Build<'_>, agent: &SubagentLink) {
        let ink = context.ink;
        let start = self.total_height;
        let mut heading = vec![
            "◉ ".fg(ink.delegated),
            agent.display_title().fg(ink.text_secondary),
        ];
        match agent.outcome {
            TurnOutcome::Completed => {}
            TurnOutcome::Failed => heading.push(" failed".fg(ink.danger)),
            TurnOutcome::Cancelled | TurnOutcome::Interrupted => {
                heading.push(format!(" {}", agent.outcome_label()).fg(ink.muted));
            }
        }
        self.push_indented(context, heading);
        if let Some(summary) = agent.summary_text().and_then(|text| text.lines().next()) {
            self.push_indented(context, vec![format!("  ↳ {summary}").fg(ink.muted)]);
        }
        let target = context
            .fleet
            .resolve_env(&agent.child.env)
            .cloned()
            .or_else(|| viz_app::EnvId::parse(&agent.child.env).ok())
            .map(|env| ThreadKey::new(env, agent.child.thread_id.clone()));
        if let Some(target) = target {
            self.push_hit(start, Hit::Open(target));
        }
    }

    fn push_tool(&mut self, context: &Build<'_>, tool: &ToolView) {
        let start = self.total_height;
        let expanded = context.is_expanded(&tool.entry_id);
        match ToolShape::of(tool) {
            ToolShape::Line => self.push_tool_line(context, tool, expanded),
            ToolShape::Command => self.push_command(context, tool, expanded),
            ToolShape::Diff => self.push_diff(context, tool, expanded),
        }
        self.push_hit(start, Hit::Toggle(tool.entry_id.clone()));
    }

    fn push_tool_line(&mut self, context: &Build<'_>, tool: &ToolView, expanded: bool) {
        let ink = context.ink;
        let (icon, color) = match tool.status {
            ToolStatus::Running => (SPINNER, ink.text_secondary),
            ToolStatus::Completed => (tool_icon(tool.kind), ink.muted),
            ToolStatus::Failed => (tool_icon(tool.kind), ink.danger),
        };
        self.push_indented(
            context,
            vec![icon.fg(color), " ".into(), tool_label(tool).fg(color)],
        );
        let limit = match (expanded, tool.status) {
            (true, _) => usize::MAX,
            (false, ToolStatus::Failed) => FAILED_OUTPUT_LINES,
            (false, ToolStatus::Running | ToolStatus::Completed) => 0,
        };
        for line in tool.output.lines.iter().take(limit) {
            let text = line.clone().fg(ink.faint);
            for wrapped in wrap_spans(&[text], context.text_width().saturating_sub(2).max(1)) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(wrapped);
                self.push_indented(context, spans);
            }
        }
        if expanded && let Some(more) = omitted_note(tool.output.omitted, tool.output.truncated) {
            self.push_indented(context, vec![format!("  {more}").fg(ink.faint)]);
        }
    }

    fn push_command(&mut self, context: &Build<'_>, tool: &ToolView, expanded: bool) {
        let ink = context.ink;
        let bar = match tool.status {
            ToolStatus::Failed => ink.danger,
            ToolStatus::Running | ToolStatus::Completed => ink.hairline,
        };
        self.push_block_row(context, bar, Vec::new());
        if let Some(title) = command_title(tool) {
            self.push_block_text(context, bar, &format!("# {title}"), ink.muted);
        }
        for (index, line) in tool.command_lines().enumerate() {
            let cue = if index == 0 { "$ " } else { "  " };
            self.push_block_text(context, bar, &format!("{cue}{line}"), ink.text);
        }
        let output = &tool.output;
        let shown = if expanded {
            output.lines.len()
        } else {
            output.lines.len().min(COLLAPSED_OUTPUT_LINES)
        };
        if shown > 0 {
            self.push_block_row(context, bar, Vec::new());
        }
        for line in &output.lines[..shown] {
            self.push_block_text(context, bar, line, ink.muted);
        }
        let hidden = output.omitted + output.lines.len() - shown;
        if let Some(more) = omitted_note(hidden, output.truncated) {
            self.push_block_text(context, bar, &more, ink.faint);
        }
        self.push_block_row(context, bar, Vec::new());
    }

    fn push_diff(&mut self, context: &Build<'_>, tool: &ToolView, expanded: bool) {
        let ink = context.ink;
        let bar = match tool.status {
            ToolStatus::Failed => ink.danger,
            ToolStatus::Running | ToolStatus::Completed => ink.hairline,
        };
        let count = |kind: DiffKind| {
            let hunks = tool.diff.hunks.iter().flat_map(|hunk| &hunk.lines);
            let loose = tool
                .diff
                .lines
                .iter()
                .filter(|_| tool.diff.hunks.is_empty());
            hunks.chain(loose).filter(|line| line.kind == kind).count()
        };
        self.push_block_row(context, bar, Vec::new());
        let heading = vec![
            format!("{} {}", tool_icon(tool.kind), tool_label(tool)).fg(ink.muted),
            format!("  +{}", count(DiffKind::Insert)).fg(ink.success),
            format!(" −{}", count(DiffKind::Delete)).fg(ink.danger),
        ];
        self.push_block_row(context, bar, heading);
        let limit = (!expanded).then_some(COLLAPSED_DIFF_LINES);
        let rendered = diff::render(&tool.diff, context.text_width(), limit, ink);
        for line in rendered.lines {
            self.push_block_row(context, bar, line.spans);
        }
        if let Some(more) = omitted_note(rendered.hidden + tool.diff.omitted, false) {
            self.push_block_text(context, bar, &more, ink.faint);
        }
        if tool.status == ToolStatus::Failed {
            for line in tool.output.lines.iter().take(FAILED_OUTPUT_LINES) {
                self.push_block_text(context, bar, line, ink.danger);
            }
        }
        self.push_block_row(context, bar, Vec::new());
    }
}

/// How much room a tool call deserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolShape {
    Line,
    Command,
    Diff,
}

impl ToolShape {
    const fn of(tool: &ToolView) -> Self {
        if !tool.diff.hunks.is_empty() || !tool.diff.lines.is_empty() {
            Self::Diff
        } else if tool.command.is_some() && !tool.output.lines.is_empty() {
            Self::Command
        } else {
            Self::Line
        }
    }
}

fn item_flow(context: &Build<'_>, item: &TimelineItem) -> Flow {
    match item {
        TimelineItem::Tool(tool) if ToolShape::of(tool) == ToolShape::Line => {
            if context.is_expanded(&tool.entry_id) {
                Flow::Block
            } else {
                Flow::Inline
            }
        }
        TimelineItem::Thought(thought) if !context.is_expanded(&thought.entry_id) => Flow::Inline,
        TimelineItem::Subagent(_) => Flow::Inline,
        TimelineItem::Tool(_)
        | TimelineItem::Thought(_)
        | TimelineItem::Prompt(_)
        | TimelineItem::Text(_)
        | TimelineItem::Error(_)
        | TimelineItem::Compaction(_)
        | TimelineItem::Plan(_)
        | TimelineItem::EntrylessTurn(_) => Flow::Block,
    }
}

const fn tool_icon(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "→",
        ToolKind::Edit | ToolKind::Write => "←",
        ToolKind::Bash => "$",
        ToolKind::Search => "✱",
        ToolKind::Fetch => "%",
        ToolKind::Plan | ToolKind::Other => "⚙",
    }
}

const fn tool_verb(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "Read",
        ToolKind::Edit => "Edit",
        ToolKind::Write => "Write",
        ToolKind::Bash => "Run",
        ToolKind::Search => "Search",
        ToolKind::Fetch => "Fetch",
        ToolKind::Plan => "Plan",
        ToolKind::Other => "Tool",
    }
}

/// One line naming what a tool did and to what.
fn tool_label(tool: &ToolView) -> String {
    if let Some(command) = tool.command_lines().next() {
        return command.to_owned();
    }
    let path = tool
        .path
        .as_deref()
        .or(tool.diff.path.as_deref())
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let verb = tool_verb(tool.kind);
    let title = tool.title_text().map(|title| title.replace('`', ""));
    let label = match title {
        None => verb.to_owned(),
        // A bare path or name needs a verb; a phrase already reads on its own.
        Some(title) if !title.contains(char::is_whitespace) => format!("{verb} {title}"),
        Some(title) => title,
    };
    let label = label.lines().next().unwrap_or_default();
    match path {
        Some(path) if !label.contains(path) && !names_file(label, path) => {
            format!("{label} {path}")
        }
        _ => label.to_owned(),
    }
}

/// Whether `label` already ends in a shorter form of `path`.
fn names_file(label: &str, path: &str) -> bool {
    label.split_whitespace().any(|word| {
        path.strip_suffix(word)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
    })
}

/// What a command was for, unless that is just the command again.
fn command_title(tool: &ToolView) -> Option<String> {
    let title = tool.title_text()?.replace('`', "");
    let command = tool.command.as_deref().unwrap_or_default().trim();
    let title = title.trim();
    let repeats =
        command.starts_with(title.trim_end_matches(['…', '.']).trim()) || title.contains(command);
    (!repeats).then(|| title.to_owned())
}

fn omitted_note(hidden: usize, truncated: bool) -> Option<String> {
    match (hidden, truncated) {
        (0, false) => None,
        (0, true) => Some("…".into()),
        (hidden, _) => Some(format!("… +{hidden} lines")),
    }
}

/// `850ms`, `12s`, `3m 4s`, or `1h 2m`.
fn duration(milliseconds: i64) -> String {
    let milliseconds = milliseconds.max(0);
    let seconds = milliseconds / 1_000;
    match seconds {
        0 => format!("{milliseconds}ms"),
        1..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3_600, seconds % 3_600 / 60),
    }
}

#[cfg(test)]
mod tests;
