use ratatui::{
    Frame,
    layout::Rect,
    style::Stylize as _,
    text::Line,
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
            lines.push(
                Line::from(format!(
                    "── {}  ·  {} ──",
                    turn.origin_label().unwrap_or("Session"),
                    turn.status_label().unwrap_or("History")
                ))
                .fg(ink.muted),
            );
            lines.push(Line::default());
            for item in turn.items {
                if let TimelineItem::Subagent(agent) = &item
                    && let Some(env) = fleet.resolve_env(&agent.child.env)
                {
                    targets.push((
                        lines.len(),
                        viz_app::ThreadKey::new(env.clone(), agent.child.thread_id.clone()),
                    ));
                }
                append(&mut lines, item, ink);
                lines.push(Line::default());
            }
            if let Some(error) = turn.error {
                lines.push(Line::from(error).fg(ink.danger));
            }
        }
        if lines.is_empty() {
            lines.push(
                Line::from("Start a conversation   ·   Ctrl+P to open a thread").fg(ink.muted),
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
fn append(lines: &mut Vec<Line<'static>>, item: TimelineItem, ink: &Ink) {
    let (text, color) = match item {
        TimelineItem::Prompt(prompt) => (format!("▌ You   {}", prompt.text), ink.accent_text),
        TimelineItem::Text(text) => (text.text, ink.text_strong),
        TimelineItem::Thought(thought) => (format!("Thinking  ·  {}", thought.text), ink.muted),
        TimelineItem::Tool(tool) => (
            format!(
                "◇ {}   {}   ·   {}",
                tool.kind_label(),
                tool.title,
                tool.status_label()
            ),
            ink.info,
        ),
        TimelineItem::Error(error) => (error.message, ink.danger),
        TimelineItem::Compaction(summary) => (summary.summary, ink.muted),
        TimelineItem::Plan(card) => {
            lines.push(
                Line::from(format!("Plan  ·  {}", card.progress_label())).fg(ink.text_strong),
            );
            lines.extend(card.entries.iter().map(|entry| plan(entry, ink)));
            return;
        }
        TimelineItem::Subagent(agent) => (
            format!(
                "↳ {}  ·  {}  {}\n{}",
                agent.display_title(),
                agent.identity(),
                agent.outcome_label(),
                agent.summary
            ),
            ink.delegated,
        ),
        TimelineItem::EntrylessTurn(turn) => (
            format!("▌ {}  ·  {}", turn.prompt.text, turn.outcome_label()),
            ink.danger,
        ),
    };
    lines.extend(
        text.lines()
            .map(|line| Line::from(line.to_owned()).fg(color)),
    );
}
