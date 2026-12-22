//! Fenced code blocks: a quiet surface well with `rune-highlights` syntax
//! colors mapped through `Roles::syntax`.

use ratatui::{
    style::Style,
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

/// Renders a fenced code block as an indented, highlighted well.
pub(super) fn render(lang: &str, code: &str, width: usize, ink: &Ink) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let pad = usize::from(width >= 4) * 2;
    let blank = || {
        Line::from(Span::styled(
            " ".repeat(width),
            Style::new().bg(ink.surface),
        ))
    };
    let highlighted = highlight_lines(lang, code);
    let mut lines = vec![blank()];
    for (index, text) in code.split('\n').enumerate().take(highlighted.len().max(1)) {
        let ranges = highlighted.get(index).map_or(&[][..], Vec::as_slice);
        let content = highlight_spans(text.trim_end_matches('\r'), ranges, ink);
        let clipped = clip_spans(&content, width - pad);
        let fill = width - pad - width_of(&clipped);
        let style = Style::new().bg(ink.surface);
        let mut spans = Vec::new();
        push_text(&mut spans, &" ".repeat(pad), style);
        spans.extend(clipped);
        push_text(&mut spans, &" ".repeat(fill), style);
        lines.push(Line::from(spans));
    }
    lines.push(blank());
    lines
}
