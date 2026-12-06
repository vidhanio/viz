use std::ops::Range;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use tui_markdown::{AlertKind, Options, StyleSheet, from_str_with_options};
use viz_draft_markdown::{Outline, SpanKind};

use super::theme;

#[derive(Debug, Clone, Copy, Default)]
struct VizStyleSheet;

impl StyleSheet for VizStyleSheet {
    fn heading(&self, level: u8) -> Style {
        match level {
            1 | 2 => theme::accent().add_modifier(Modifier::BOLD),
            _ => theme::accent().add_modifier(Modifier::BOLD | Modifier::ITALIC),
        }
    }

    fn code(&self) -> Style {
        theme::code()
    }

    fn link(&self) -> Style {
        theme::accent().add_modifier(Modifier::UNDERLINED)
    }

    fn blockquote(&self) -> Style {
        theme::dim().add_modifier(Modifier::ITALIC)
    }

    fn heading_meta(&self) -> Style {
        theme::dim()
    }

    fn html(&self) -> Style {
        theme::dim()
    }

    fn footnote_ref(&self) -> Style {
        theme::dim().add_modifier(Modifier::ITALIC)
    }

    fn footnote_def(&self) -> Style {
        theme::dim()
    }

    fn definition_term(&self) -> Style {
        theme::bold()
    }

    fn alert(&self, kind: AlertKind) -> Style {
        match kind {
            AlertKind::Note | AlertKind::Important => theme::accent(),
            AlertKind::Tip => theme::success(),
            AlertKind::Warning => theme::warning(),
            AlertKind::Caution => theme::error(),
        }
    }

    fn table_header(&self) -> Style {
        theme::accent().add_modifier(Modifier::BOLD)
    }

    fn table_border(&self) -> Style {
        theme::dim()
    }

    fn list_marker(&self) -> Style {
        theme::accent()
    }

    fn image_alt(&self) -> Style {
        theme::dim().add_modifier(Modifier::ITALIC)
    }
}

pub fn render(text: &str, base: Style, width: u16) -> Vec<Line<'static>> {
    let options = Options::new(VizStyleSheet).table_width(width.max(1));
    let rendered = from_str_with_options(text, &options);
    let patch_base = base != Style::default();
    rendered
        .lines
        .into_iter()
        .map(|line| {
            let line_style = if patch_base {
                base.patch(line.style)
            } else {
                line.style
            };
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| {
                    let style = if patch_base {
                        base.patch(span.style)
                    } else {
                        span.style
                    };
                    Span::styled(span.content.into_owned(), style)
                })
                .collect();
            Line::from(spans).style(line_style)
        })
        .collect()
}

pub fn style_editor_row(
    text: &str,
    row: Range<usize>,
    outline: &Outline,
    mentions: &[Range<usize>],
) -> Vec<Span<'static>> {
    if row.is_empty() {
        return Vec::new();
    }
    let Some(slice) = text.get(row.clone()) else {
        return Vec::new();
    };
    let mut cuts = Vec::with_capacity(8);
    cuts.push(row.start);
    cuts.push(row.end);
    for span in outline.spans() {
        if span.range.end > row.start && span.range.start < row.end {
            cuts.push(span.range.start.max(row.start));
            cuts.push(span.range.end.min(row.end));
        }
    }
    for mention in mentions {
        if mention.end > row.start && mention.start < row.end {
            cuts.push(mention.start.max(row.start));
            cuts.push(mention.end.min(row.end));
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    if cuts.len() <= 2 && outline.spans().is_empty() && mentions.is_empty() {
        return vec![Span::raw(slice.to_owned())];
    }

    let mut out: Vec<Span<'static>> = Vec::with_capacity(cuts.len());
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let Some(chunk) = text.get(start..end) else {
            continue;
        };
        let mut style = Style::new();
        for span in outline.spans() {
            if span.range.start <= start && span.range.end >= end {
                style = style.patch(editor_span_style(span.kind));
            }
        }
        if mentions
            .iter()
            .any(|mention| mention.start <= start && mention.end >= end)
        {
            style = style.patch(theme::accent());
        }
        if let Some(last) = out.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(chunk);
        } else {
            out.push(Span::styled(chunk.to_owned(), style));
        }
    }
    out
}

fn editor_span_style(kind: SpanKind) -> Style {
    match kind {
        SpanKind::Syntax | SpanKind::FenceSyntax | SpanKind::ImageSyntax | SpanKind::RefUrl => {
            theme::dim()
        }
        SpanKind::Heading(1 | 2) => theme::accent().add_modifier(Modifier::BOLD),
        SpanKind::Heading(_) => theme::accent().add_modifier(Modifier::BOLD | Modifier::ITALIC),
        SpanKind::QuoteMarker | SpanKind::ListMarker => {
            theme::accent().add_modifier(Modifier::BOLD)
        }
        SpanKind::QuoteText => theme::dim().add_modifier(Modifier::ITALIC),
        SpanKind::TaskMarker { checked: true } | SpanKind::FenceInfo | SpanKind::RefLabel => {
            theme::accent()
        }
        SpanKind::TaskMarker { checked: false } => theme::dim(),
        SpanKind::TaskDone | SpanKind::Strikethrough => {
            theme::dim().add_modifier(Modifier::CROSSED_OUT)
        }
        SpanKind::Emphasis => Style::new().add_modifier(Modifier::ITALIC),
        SpanKind::Strong | SpanKind::LinkLabel { is_file: true, .. } | SpanKind::ImageAlt => {
            theme::bold()
        }
        SpanKind::InlineCode | SpanKind::IndentedCode | SpanKind::FenceBody => theme::code(),
        SpanKind::LinkLabel { is_file: false, .. } => {
            theme::accent().add_modifier(Modifier::UNDERLINED)
        }
        SpanKind::FileLinkPill | SpanKind::ImageChip => Style::new(),
    }
}
