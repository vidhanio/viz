//! Fenced code block rendering with a language header bar, quiet surface
//! well, and `rune-highlights` syntax colors mapped through `Roles::syntax`.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use viz_app::highlight::{HighlightSpan, highlight_lines};

use crate::view::text::{Ink, clip_spans, push_text, width_of};

fn highlight_spans(text: &str, spans: &[HighlightSpan], ink: &Ink) -> Vec<Span<'static>> {
    let style = Style::new().bg(ink.surface);
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    if spans.is_empty() {
        push_text(&mut out, text, style.fg(ink.syntax.plain));
        return out;
    }
    for span in spans {
        let Some(piece) = text.get(span.range.clone()) else {
            continue;
        };
        let color = *span.role.ink(&ink.syntax);
        push_text(&mut out, piece, style.fg(color));
    }
    out
}

fn header_line(label: &str, width: usize, ink: &Ink) -> Vec<Span<'static>> {
    let border = Style::new().fg(ink.hairline).bg(ink.surface);
    let label_style = border.fg(ink.accent_text).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    if width >= 4 {
        push_text(&mut spans, "╭─", border);
        push_text(&mut spans, &format!(" {label} "), label_style);
        let used = width_of(&spans);
        let fill = width.saturating_sub(1).saturating_sub(used);
        push_text(&mut spans, &"─".repeat(fill), border);
        push_text(&mut spans, "╮", border);
    } else {
        push_text(&mut spans, label, label_style);
    }
    clip_spans(&spans, width)
}

fn bottom_line(width: usize, ink: &Ink) -> Vec<Span<'static>> {
    let border = Style::new().fg(ink.hairline).bg(ink.surface);
    let mut spans = Vec::new();
    push_text(&mut spans, "╰", border);
    push_text(&mut spans, &"─".repeat(width.saturating_sub(2)), border);
    push_text(&mut spans, "╯", border);
    clip_spans(&spans, width)
}

/// Renders a fenced code block into width-bounded lines.
pub(super) fn render(lang: &str, code: &str, width: usize, ink: &Ink) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let label = {
        let trimmed = lang.trim();
        if trimmed.is_empty() { "text" } else { trimmed }
    };
    let highlighted = highlight_lines(lang, code);
    let source_lines: Vec<&str> = code.split('\n').collect();
    let line_count = highlighted.len().max(1);
    let mut lines = Vec::with_capacity(line_count + 2);
    lines.push(Line::from(header_line(label, width, ink)));
    let boxed = width >= 4;
    let content_width = width.saturating_sub(4);
    let border = Style::new().fg(ink.hairline).bg(ink.surface);
    for index in 0..line_count {
        let text = source_lines
            .get(index)
            .copied()
            .unwrap_or_default()
            .trim_end_matches('\r');
        let ranges = highlighted.get(index).map_or(&[][..], Vec::as_slice);
        let content = highlight_spans(text, ranges, ink);
        let mut spans = Vec::new();
        if boxed {
            push_text(&mut spans, "│ ", border);
            let clipped = clip_spans(&content, content_width);
            let used = width_of(&clipped);
            spans.extend(clipped);
            push_text(
                &mut spans,
                &" ".repeat(content_width.saturating_sub(used)),
                Style::new().bg(ink.surface),
            );
            push_text(&mut spans, " │", border);
        } else {
            spans.extend(clip_spans(&content, width));
        }
        lines.push(Line::from(clip_spans(&spans, width)));
    }
    if boxed {
        lines.push(Line::from(bottom_line(width, ink)));
    }
    lines
}
