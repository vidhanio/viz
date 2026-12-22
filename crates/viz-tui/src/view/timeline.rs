//! Rich transcript rendering: single-pass wrapped layout with clickable hit
//! targets, per-kind tool cards, expandable thought/tool details, Markdown
//! assistant prose, diff previews, plan cards, and subagent links.

use std::collections::BTreeSet;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use viz_app::{
    EntrylessTurnItem, ErrorItem, FleetState, PlanCard, PromptItem, SubagentLink, TextItem,
    ThoughtItem, ThreadKey, TimelineItem, TimelineModel, ToolView, protocol::EntryId,
    theme::Appearance,
};

mod render;
mod style;

use self::style::{align_header, bar, kind_look, outcome_status, tool_status};
use super::{
    diff, markdown, plan,
    text::{Ink, clip_spans, push_text, wrap_spans},
};
use crate::{
    app::Hit,
    images::{AttachmentKey, Images},
};

const COLLAPSED_DIFF_LINES: usize = 6;
const COLLAPSED_OUTPUT_LINES: usize = 2;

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
            Self::Text { spans, .. } => spans.is_empty(),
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
    selected: Option<&'a EntryId>,
    images: &'a Images,
    ink: &'a Ink,
    width: usize,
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
    selected: Option<EntryId>,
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
            selected: context.selected.cloned(),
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

impl Document {
    fn build(context: &Build<'_>) -> Self {
        let mut document = Self::default();
        if context.width == 0 {
            return document;
        }
        let Some(key) = context.key else {
            let placeholder = vec![Span::styled(
                "No messages yet — type a prompt below and press Enter.",
                Style::new().fg(context.ink.muted),
            )];
            document.push_wrapped(&placeholder, context.width, None);
            return document;
        };
        let model = TimelineModel::from_fleet(context.fleet, key).unwrap_or_default();
        if model.is_empty() {
            let placeholder = vec![Span::styled(
                "No messages yet — type a prompt below and press Enter.",
                Style::new().fg(context.ink.muted),
            )];
            document.push_wrapped(&placeholder, context.width, None);
            return document;
        }
        for turn in model.items {
            for item in &turn.items {
                let start = document.total_height;
                document.push_item(context, item);
                if let Some(entry_id) = item_entry_id(item) {
                    document.entry_rows.push((entry_id.clone(), start));
                }
                document.push_blank();
            }
            if let Some(error) = turn.error
                && !error.trim().is_empty()
            {
                let mut spans = vec![Span::styled(
                    "! ",
                    Style::new()
                        .fg(context.ink.danger)
                        .add_modifier(Modifier::BOLD),
                )];
                push_text(
                    &mut spans,
                    error.trim(),
                    Style::new().fg(context.ink.danger),
                );
                document.push_wrapped(&spans, context.width, None);
                document.push_blank();
            }
        }
        while document.rows.last().is_some_and(VisualRow::is_blank) {
            let _ = document.rows.pop();
            document.total_height = document.total_height.saturating_sub(1);
        }
        if document.rows.is_empty() {
            let placeholder = vec![Span::styled(
                "No messages yet — type a prompt below and press Enter.",
                Style::new().fg(context.ink.muted),
            )];
            document.push_wrapped(&placeholder, context.width, None);
        }
        document
    }

    fn push_row(&mut self, spans: Vec<Span<'static>>, background: Option<Color>) {
        self.total_height = self.total_height.saturating_add(1);
        self.rows.push(VisualRow::Text { spans, background });
    }

    fn push_blank(&mut self) {
        self.push_row(Vec::new(), None);
    }

    fn push_wrapped(&mut self, spans: &[Span<'static>], width: usize, background: Option<Color>) {
        for line in wrap_spans(spans, width) {
            self.push_row(clip_spans(&line, width), background);
        }
    }

    fn push_hit(&mut self, start: usize, end: usize, hit: Hit) {
        if end > start {
            self.hits.push(RowHit { start, end, hit });
        }
    }

    fn push_attachment_range(&mut self, key: AttachmentKey, start: usize, end: usize) {
        if end > start {
            self.attachments.push(AttachmentRow { start, end, key });
        }
    }

    fn push_item(&mut self, context: &Build<'_>, item: &TimelineItem) {
        let ink = context.ink;
        match item {
            TimelineItem::Prompt(prompt) => self.push_prompt(context, prompt),
            TimelineItem::Text(text) => self.push_markdown_text(context, text),
            TimelineItem::Thought(thought) => self.push_thought(context, thought),
            TimelineItem::Tool(tool) => self.push_tool(context, tool),
            TimelineItem::Error(error) => self.push_error(context, error),
            TimelineItem::Compaction(compaction) => {
                let mut spans = vec![Span::styled(
                    "[compacted] ",
                    Style::new().fg(ink.muted).add_modifier(Modifier::BOLD),
                )];
                push_text(&mut spans, &compaction.summary, Style::new().fg(ink.muted));
                self.push_wrapped(&spans, context.width, None);
            }
            TimelineItem::Plan(card) => self.push_plan(context, card),
            TimelineItem::Subagent(agent) => self.push_subagent(context, agent),
            TimelineItem::EntrylessTurn(turn) => self.push_entryless(context, turn),
        }
    }

    fn push_markdown_text(&mut self, context: &Build<'_>, text: &TextItem) {
        let mut lines = markdown::render(&text.text, context.width, context.ink);
        if text.streaming {
            if let Some(last) = lines.last_mut() {
                push_text(&mut last.spans, "▌", Style::new().fg(context.ink.accent));
            } else {
                lines.push(Line::from(Span::styled(
                    "▌",
                    Style::new().fg(context.ink.accent),
                )));
            }
        }
        for line in lines {
            self.push_row(clip_spans(&line.spans, context.width), None);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "prompt rendering composes inline attachment chips, image rows, and demand spans in one pass"
    )]
    fn push_prompt(&mut self, context: &Build<'_>, prompt: &PromptItem) {
        let ink = context.ink;
        let mut prompt_spans = vec![Span::styled(
            prompt.text.clone(),
            Style::new().fg(ink.text_strong),
        )];
        let mut image_rows = Vec::new();
        for attachment in &prompt.attachments {
            let is_image = attachment.mime.starts_with("image/");
            if is_image && let Some(key) = context.key {
                let attachment_key = AttachmentKey::new(key, attachment.digest.clone());
                let height = context
                    .images
                    .attachment(&attachment_key)
                    .and_then(|asset| {
                        asset
                            .protocol()
                            .map(|protocol| protocol.size().height.max(1))
                    });
                image_rows.push((attachment_key, attachment.name.clone(), height));
                continue;
            }
            let label = if is_image {
                format!("[image: {}]", attachment.name)
            } else {
                format!("[file: {}]", attachment.name)
            };
            push_text(&mut prompt_spans, " ", Style::default());
            push_text(
                &mut prompt_spans,
                &label,
                Style::new()
                    .fg(ink.info)
                    .bg(ink.chip_fill)
                    .add_modifier(Modifier::BOLD),
            );
        }
        let prefix_width = 2_usize;
        let content_width = context.width.saturating_sub(prefix_width).max(1);
        let wrapped = wrap_spans(&prompt_spans, content_width);
        for (index, line) in wrapped.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                push_text(
                    &mut spans,
                    "▌ ",
                    Style::new()
                        .fg(ink.accent_text)
                        .add_modifier(Modifier::BOLD),
                );
            } else {
                push_text(&mut spans, "  ", Style::default());
            }
            spans.extend(line);
            self.push_row(clip_spans(&spans, context.width), None);
        }
        for (key, name, height) in image_rows {
            let height = height.unwrap_or(1);
            let start = self.total_height;
            self.total_height = self.total_height.saturating_add(usize::from(height));
            let end = self.total_height;
            self.rows.push(VisualRow::Image {
                key: key.clone(),
                name,
                height,
            });
            self.push_attachment_range(key, start, end);
        }
    }

    fn push_thought(&mut self, context: &Build<'_>, thought: &ThoughtItem) {
        let ink = context.ink;
        let expanded = context
            .expanded
            .is_some_and(|set| set.contains(&thought.entry_id));
        let text_style = Style::new().fg(ink.muted).add_modifier(Modifier::ITALIC);
        let content_width = context.width.saturating_sub(4).max(1);
        let wrapped = wrap_spans(
            &[Span::styled(thought.text.clone(), text_style)],
            content_width,
        );
        let hidden = wrapped.len().saturating_sub(1);
        let start = self.total_height;
        let mut lines = wrapped;
        if !expanded && hidden > 0 {
            lines.truncate(1);
            if let Some(line) = lines.first_mut() {
                let suffix = format!(
                    "  … +{hidden} {}",
                    if hidden == 1 { "line" } else { "lines" }
                );
                push_text(line, &suffix, Style::new().fg(ink.faint));
            }
        }
        let arrow = if expanded {
            Span::styled("▾ ", Style::new().fg(ink.accent_text))
        } else {
            Span::styled("▸ ", Style::new().fg(ink.muted))
        };
        for (index, line) in lines.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                spans.push(arrow.clone());
                push_text(&mut spans, "· ", Style::new().fg(ink.faint));
            } else {
                push_text(&mut spans, "    ", Style::default());
            }
            spans.extend(line);
            if thought.streaming && index == 0 && !expanded {
                push_text(&mut spans, "▌", Style::new().fg(ink.accent));
            }
            self.push_row(clip_spans(&spans, context.width), None);
        }
        if thought.streaming
            && expanded
            && let Some(row) = self.rows.last_mut()
            && let VisualRow::Text { spans, .. } = row
        {
            push_text(spans, "▌", Style::new().fg(ink.accent));
            *spans = clip_spans(spans, context.width);
        }
        self.push_hit(
            start,
            start.saturating_add(1),
            Hit::Toggle(thought.entry_id.clone()),
        );
    }

    fn push_error(&mut self, context: &Build<'_>, error: &ErrorItem) {
        let ink = context.ink;
        let mut spans = vec![Span::styled(
            "! ",
            Style::new().fg(ink.danger).add_modifier(Modifier::BOLD),
        )];
        push_text(&mut spans, &error.message, Style::new().fg(ink.danger));
        self.push_wrapped(&spans, context.width, None);
    }

    fn push_plan(&mut self, context: &Build<'_>, card: &PlanCard) {
        let ink = context.ink;
        let bar_style = Style::new().fg(ink.accent_text);
        let header = vec![
            Span::styled(
                "◈ ",
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Plan",
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {}/{}", card.completed, card.total),
                Style::new().fg(ink.text_secondary),
            ),
        ];
        let content_width = context.width.saturating_sub(2).max(1);
        let header = align_header(&header, Vec::new(), content_width, Some(ink.surface));
        let mut spans = vec![bar(bar_style.bg(ink.surface))];
        spans.extend(header);
        self.push_row(clip_spans(&spans, context.width), Some(ink.surface));
        for line in plan::render_entries(&card.entries, content_width, ink) {
            let mut spans = vec![bar(bar_style)];
            spans.extend(line.spans);
            self.push_row(clip_spans(&spans, context.width), None);
        }
    }

    fn push_subagent(&mut self, context: &Build<'_>, agent: &SubagentLink) {
        let ink = context.ink;
        let color = ink.delegated;
        let bar_style = Style::new().fg(color);
        let content_width = context.width.saturating_sub(2).max(1);
        let start = self.total_height;
        let (outcome_glyph, outcome_label, outcome_color) = outcome_status(agent.outcome, ink);
        let left = vec![
            Span::styled("↳ ", Style::new().fg(color).add_modifier(Modifier::BOLD)),
            Span::styled(
                agent.display_title(),
                Style::new()
                    .fg(ink.text_strong)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {}", agent.identity()),
                Style::new().fg(ink.muted),
            ),
        ];
        let right = vec![Span::styled(
            format!("{outcome_glyph} {outcome_label}"),
            Style::new().fg(outcome_color).add_modifier(Modifier::BOLD),
        )];
        let header = align_header(&left, right, content_width, Some(ink.surface));
        let mut header_spans = vec![bar(bar_style.bg(ink.surface))];
        header_spans.extend(header);
        self.push_row(clip_spans(&header_spans, context.width), Some(ink.surface));
        if let Some(summary) = agent.summary_text() {
            let wrapped = wrap_spans(
                &[Span::styled(summary.to_owned(), Style::new().fg(ink.muted))],
                content_width,
            );
            for line in wrapped {
                let mut spans = vec![bar(bar_style)];
                spans.extend(line);
                self.push_row(clip_spans(&spans, context.width), None);
            }
        }
        let target = context
            .fleet
            .resolve_env(&agent.child.env)
            .cloned()
            .or_else(|| viz_app::EnvId::parse(&agent.child.env).ok())
            .map(|env| ThreadKey::new(env, agent.child.thread_id.clone()));
        if let Some(target) = target {
            self.push_hit(start, self.total_height, Hit::Open(target));
        }
    }

    fn push_entryless(&mut self, context: &Build<'_>, turn: &EntrylessTurnItem) {
        let ink = context.ink;
        let spans = vec![
            Span::styled(
                "▌ ",
                Style::new().fg(ink.danger).add_modifier(Modifier::BOLD),
            ),
            Span::styled(turn.prompt.text.clone(), Style::new().fg(ink.text_strong)),
            Span::styled(
                format!("  ·  {}", turn.outcome_label()),
                Style::new().fg(ink.danger),
            ),
        ];
        self.push_wrapped(&spans, context.width, None);
    }

    fn push_card_wrapped(
        &mut self,
        bar_style: Style,
        spans: &[Span<'static>],
        content_width: usize,
        total_width: usize,
    ) {
        let wrapped = wrap_spans(spans, content_width);
        for line in wrapped {
            let mut row = vec![bar(bar_style)];
            row.extend(line);
            let clipped = clip_spans(&row, total_width);
            self.push_row(clipped, None);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one tool card renderer composes header, command/path, diff, and output previews"
    )]
    fn push_tool(&mut self, context: &Build<'_>, tool: &ToolView) {
        let ink = context.ink;
        let look = kind_look(tool.kind, ink);
        let expanded = context
            .expanded
            .is_some_and(|set| set.contains(&tool.entry_id));
        let selected = context.selected == Some(&tool.entry_id);
        let bar_style = Style::new().fg(look.color);
        let content_width = context.width.saturating_sub(2).max(1);
        let header_start = self.total_height;
        let arrow_style = if selected {
            Style::new().fg(ink.accent_text)
        } else {
            Style::new().fg(ink.muted)
        };
        let title = tool.title_text();
        let title_has_verb = title.is_some_and(|title| starts_with_kind_verb(title, look.label));
        let mut left = vec![
            Span::styled(if expanded { "▾ " } else { "▸ " }, arrow_style),
            Span::styled(
                format!("{} ", look.glyph),
                Style::new().fg(look.color).add_modifier(Modifier::BOLD),
            ),
        ];
        if !title_has_verb {
            left.push(Span::styled(
                format!("{}  ", look.label),
                Style::new().fg(look.color).add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(title) = title {
            push_text(&mut left, title, Style::new().fg(ink.text_strong));
        }
        let (status_glyph, status_label, status_color) = tool_status(tool.status, ink);
        let right = vec![Span::styled(
            format!("{status_glyph} {status_label}"),
            Style::new().fg(status_color).add_modifier(Modifier::BOLD),
        )];
        let header = align_header(&left, right, content_width, Some(ink.surface));
        let mut header_spans = vec![bar(bar_style.bg(ink.surface))];
        header_spans.extend(header);
        self.push_row(clip_spans(&header_spans, context.width), Some(ink.surface));
        self.push_hit(
            header_start,
            header_start.saturating_add(1),
            Hit::Toggle(tool.entry_id.clone()),
        );

        if tool.command.is_some() {
            for (index, line) in tool.command_lines().enumerate() {
                let cue = if index == 0 { "$ " } else { "  " };
                let spans = vec![
                    Span::styled(
                        cue,
                        Style::new().fg(look.color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(line.to_owned(), Style::new().fg(ink.info)),
                ];
                self.push_card_wrapped(bar_style, &spans, content_width, context.width);
            }
        }
        if let Some(path) = &tool.path
            && !path.trim().is_empty()
        {
            let spans = vec![Span::styled(
                path.clone(),
                Style::new().fg(ink.text_secondary),
            )];
            self.push_card_wrapped(bar_style, &spans, content_width, context.width);
        }
        if let Some(diff_path) = tool
            .diff
            .path
            .as_deref()
            .filter(|path| !path.trim().is_empty() && Some(*path) != tool.path.as_deref())
        {
            let spans = vec![
                Span::styled("diff: ", Style::new().fg(ink.muted)),
                Span::styled(diff_path.to_owned(), Style::new().fg(ink.text_secondary)),
            ];
            self.push_card_wrapped(bar_style, &spans, content_width, context.width);
        }

        if !tool.diff.hunks.is_empty() || !tool.diff.lines.is_empty() {
            let limit = if expanded {
                None
            } else {
                Some(COLLAPSED_DIFF_LINES)
            };
            let rendered = diff::render(&tool.diff, content_width, limit, ink);
            for line in rendered.lines {
                let mut spans = vec![bar(bar_style)];
                spans.extend(line.spans);
                let clipped = clip_spans(&spans, context.width);
                self.push_row(clipped, None);
            }
            let hidden = rendered.hidden.saturating_add(tool.diff.omitted);
            if hidden > 0 {
                let mut spans = vec![bar(bar_style)];
                push_text(
                    &mut spans,
                    &format!("… {hidden} more diff lines"),
                    Style::new().fg(ink.faint),
                );
                self.push_row(clip_spans(&spans, context.width), None);
            }
        }

        if !tool.output.lines.is_empty() {
            let limit = if expanded {
                tool.output.lines.len()
            } else {
                COLLAPSED_OUTPUT_LINES
            };
            let shown = tool.output.lines.len().min(limit);
            for line in &tool.output.lines[..shown] {
                let spans = vec![Span::styled(
                    line.clone(),
                    Style::new().fg(ink.text_secondary),
                )];
                self.push_card_wrapped(bar_style, &spans, content_width, context.width);
            }
            let hidden = tool
                .output
                .omitted
                .saturating_add(tool.output.lines.len().saturating_sub(shown));
            if hidden > 0 {
                let mut spans = vec![bar(bar_style)];
                push_text(
                    &mut spans,
                    &format!("… {hidden} more lines"),
                    Style::new().fg(ink.faint),
                );
                self.push_row(clip_spans(&spans, context.width), None);
            } else if tool.output.truncated {
                let mut spans = vec![bar(bar_style)];
                push_text(&mut spans, "… output truncated", Style::new().fg(ink.faint));
                self.push_row(clip_spans(&spans, context.width), None);
            }
        }
    }
}

fn starts_with_kind_verb(title: &str, label: &str) -> bool {
    title.len() >= label.len()
        && title.is_char_boundary(label.len())
        && title[..label.len()].eq_ignore_ascii_case(label)
        && title[label.len()..]
            .chars()
            .next()
            .is_none_or(|character| character.is_whitespace() || character == ':')
}

#[cfg(test)]
mod tests;
