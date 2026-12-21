use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style, Stylize as _},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use viz_app::{FleetState, TimelineItem, TimelineModel};

use super::{Ink, plan};
use crate::{App, app::Hit};

impl App {
    pub(super) fn timeline(
        &self,
        frame: &mut Frame,
        area: Rect,
        fleet: &FleetState,
        geometry: &mut super::Geometry,
    ) {
        let ink = &self.roles;
        let mut lines = Vec::new();
        let mut targets = Vec::new();
        let model = self
            .active()
            .and_then(|key| TimelineModel::from_fleet(fleet, key))
            .unwrap_or_default();
        for turn in model.items {
            for item in turn.items {
                if let TimelineItem::Subagent(agent) = &item
                    && let Some(env) = fleet.resolve_env(&agent.child.env)
                {
                    targets.push((
                        lines.len(),
                        viz_app::ThreadKey::new(env.clone(), agent.child.thread_id.clone()),
                    ));
                }
                append(&mut lines, &item, ink);
                lines.push(Line::default());
            }
            if let Some(error) = turn.error
                && !error.trim().is_empty()
            {
                lines.push(Line::from(error).fg(ink.danger));
                lines.push(Line::default());
            }
        }
        while lines.last().is_some_and(|line| line.width() == 0) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push(
                Line::from("No messages yet — type a prompt below and press Enter.").fg(ink.muted),
            );
        }
        let wrap = Wrap { trim: false };
        let paragraph = Paragraph::new(lines.clone()).wrap(wrap);
        geometry.max_scroll = paragraph
            .line_count(area.width)
            .saturating_sub(usize::from(area.height));
        let offset = geometry.max_scroll.saturating_sub(self.scroll);
        for (index, key) in targets {
            let top = Paragraph::new(lines[..index].to_vec())
                .wrap(wrap)
                .line_count(area.width);
            if let Some(relative) = top.checked_sub(offset)
                && let Ok(position) = u16::try_from(relative)
            {
                geometry
                    .hits
                    .push((super::row(area, position), Hit::Open(key)));
            }
        }
        frame.render_widget(
            paragraph.scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0)),
            area,
        );
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one item projector covers every timeline variant without extra layers"
)]
fn append(lines: &mut Vec<Line<'static>>, item: &TimelineItem, ink: &Ink) {
    match item {
        TimelineItem::Prompt(prompt) => {
            let mut spans = vec![Span::styled(
                "▌ ",
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD),
            )];
            spans.push(Span::styled(
                prompt.text.clone(),
                Style::new().fg(ink.text_strong),
            ));
            if !prompt.attachments.is_empty() {
                let names = prompt
                    .attachments
                    .iter()
                    .map(|attachment| attachment.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                spans.push(Span::styled(
                    format!("  [{names}]"),
                    Style::new().fg(ink.info),
                ));
            }
            lines.push(Line::from(spans));
        }
        TimelineItem::Text(text) => push_text(
            lines,
            None,
            &text.text,
            Style::new().fg(ink.text_strong),
            text.streaming,
            ink,
        ),
        TimelineItem::Thought(thought) => push_text(
            lines,
            Some("· "),
            &thought.text,
            Style::new().fg(ink.muted).add_modifier(Modifier::ITALIC),
            thought.streaming,
            ink,
        ),
        TimelineItem::Tool(tool) => {
            lines.push(
                Line::from(format!(
                    "◇ {}   {}   ·   {}",
                    tool.kind_label(),
                    tool.title,
                    tool.status_label()
                ))
                .fg(ink.info),
            );
            let preview_lines = tool.output.lines.iter().take(2);
            for output_line in preview_lines {
                lines.push(Line::from(format!("  {output_line}")).fg(ink.muted));
            }
            let omitted = tool
                .output
                .omitted
                .saturating_add(tool.output.lines.len().saturating_sub(2));
            if omitted > 0 || tool.output.truncated {
                let note = if omitted > 0 {
                    format!("  … {omitted} more lines")
                } else {
                    "  … output truncated".to_owned()
                };
                lines.push(Line::from(note).fg(ink.faint));
            }
        }
        TimelineItem::Error(error) => {
            lines.push(Line::from(format!("! {}", error.message)).fg(ink.danger));
        }
        TimelineItem::Compaction(summary) => {
            lines.push(Line::from(format!("[compacted] {}", summary.summary)).fg(ink.muted));
        }
        TimelineItem::Plan(card) => {
            lines.push(
                Line::from(format!("Plan  ·  {}", card.progress_label())).fg(ink.text_strong),
            );
            lines.extend(card.entries.iter().map(|entry| plan(entry, ink)));
        }
        TimelineItem::Subagent(agent) => {
            lines.push(
                Line::from(format!(
                    "↳ {}  ·  {}  {}",
                    agent.display_title(),
                    agent.identity(),
                    agent.outcome_label()
                ))
                .fg(ink.delegated),
            );
            if !agent.summary.is_empty() {
                lines.push(Line::from(format!("  {}", agent.summary)).fg(ink.muted));
            }
        }
        TimelineItem::EntrylessTurn(turn) => {
            lines.push(
                Line::from(format!(
                    "▌ {}  ·  {}",
                    turn.prompt.text,
                    turn.outcome_label()
                ))
                .fg(ink.danger),
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "text line projection takes prefix, style, cursor, and palette"
)]
fn push_text(
    lines: &mut Vec<Line<'static>>,
    prefix: Option<&'static str>,
    text: &str,
    style: Style,
    streaming: bool,
    ink: &Ink,
) {
    let parts: Vec<&str> = text.split('\n').collect();
    let last_index = parts.len().saturating_sub(1);
    for (index, part) in parts.into_iter().enumerate() {
        let mut spans = Vec::new();
        if let Some(prefix) = prefix {
            spans.push(Span::styled(
                if index == 0 { prefix } else { "  " },
                Style::new().fg(ink.faint),
            ));
        }
        if !part.is_empty() {
            spans.push(Span::styled(part.to_owned(), style));
        }
        if streaming && index == last_index {
            spans.push(Span::styled("▌", Style::new().fg(ink.accent)));
        }
        lines.push(Line::from(spans));
    }
}
