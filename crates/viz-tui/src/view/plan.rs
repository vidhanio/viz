//! Shared plan checklist glyph and priority rendering for the transcript
//! `PlanCard` and the right Context Panel.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use viz_app::protocol::{PlanEntry, PlanPriority, PlanStatus};

use crate::view::text::{Ink, clip_spans, push_text, width_of, wrap_spans};

/// Short priority badge label.
pub(super) const fn priority_label(priority: PlanPriority) -> &'static str {
    match priority {
        PlanPriority::High => "H",
        PlanPriority::Medium => "M",
        PlanPriority::Low => "L",
    }
}

const fn priority_color(priority: PlanPriority, ink: &Ink) -> ratatui::style::Color {
    match priority {
        PlanPriority::High => ink.warning,
        PlanPriority::Medium => ink.accent_text,
        PlanPriority::Low => ink.muted,
    }
}

/// Styled status glyph for a plan entry.
pub(super) fn status_glyph(status: PlanStatus, ink: &Ink) -> Span<'static> {
    let (glyph, color) = match status {
        PlanStatus::Completed => ("✓", ink.success),
        PlanStatus::InProgress => ("●", ink.accent),
        PlanStatus::Pending => ("○", ink.muted),
    };
    Span::styled(glyph, Style::new().fg(color).add_modifier(Modifier::BOLD))
}

fn marker(entry: &PlanEntry, ink: &Ink) -> Vec<Span<'static>> {
    let mut spans = vec![status_glyph(entry.status, ink)];
    push_text(&mut spans, " ", Style::default());
    let badge = format!("[{}]", priority_label(entry.priority));
    let badge_style = Style::new()
        .fg(priority_color(entry.priority, ink))
        .bg(ink.chip_fill)
        .add_modifier(Modifier::BOLD);
    push_text(&mut spans, &badge, badge_style);
    push_text(&mut spans, " ", Style::default());
    spans
}

/// Renders a plan checklist into width-bounded lines.
pub(super) fn render_entries(entries: &[PlanEntry], width: usize, ink: &Ink) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for entry in entries {
        let marker = marker(entry, ink);
        let marker_width = width_of(&marker).max(1);
        let content_width = width.saturating_sub(marker_width).max(1);
        let content = vec![Span::styled(
            entry.content.clone(),
            Style::new().fg(ink.text_strong),
        )];
        let wrapped = wrap_spans(&content, content_width);
        for (line_index, content_line) in wrapped.into_iter().enumerate() {
            let mut spans = Vec::new();
            if line_index == 0 {
                spans.extend(marker.clone());
            } else {
                push_text(&mut spans, &" ".repeat(marker_width), Style::default());
            }
            spans.extend(content_line);
            lines.push(Line::from(clip_spans(&spans, width)));
        }
    }
    lines
}
