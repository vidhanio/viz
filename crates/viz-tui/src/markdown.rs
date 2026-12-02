//! Markdown to styled terminal lines via `tui-markdown`, including GFM
//! tables wrapped to the terminal width.

use std::ops::Range;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use tui_markdown::{AlertKind, Options, StyleSheet, from_str_with_options};
use viz_client::markdown::{Outline, SpanKind};

use super::theme;

/// Style sheet mapping `tui-markdown` elements onto `viz-tui`'s terminal theme.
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

/// Renders Markdown as styled lines, wrapping GFM tables to fit within `width`
/// terminal columns. Other blocks stay unwrapped for [`super::wrap::lines`].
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

/// Styles one wrapped visual row `row` of the live composer editor using the
/// shared [`Outline`] spans and recognized mention ranges.
///
/// Emits exact slices of `text[row]` without adding or removing characters so
/// editor wrapping and cursor column math remain untouched.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_gfm_table_with_box_borders_within_width() {
        let md = "\
| Feature | Status | Notes |
| :--- | :---: | :--- |
| Attachments | **Done** | Local clipboard and Kitty OSC 5522 |
| Tables | Done | Wrapped to terminal width |";
        let lines = render(md, Style::new(), 48);
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        let joined = text.join("\n");
        assert!(joined.contains('┌'), "expected top border: {joined}");
        assert!(joined.contains('┼'), "expected header divider: {joined}");
        assert!(joined.contains('└'), "expected bottom border: {joined}");
        assert!(joined.contains("Attachments"));
        assert!(joined.contains("Done"));
        for line in &lines {
            assert!(
                line.width() <= 48,
                "table row exceeded 48 cols (got {}): {}",
                line.width(),
                line
            );
        }
    }

    #[test]
    fn renders_headings_lists_and_code() {
        let md = "# Title\n\n- item one\n- `code`\n";
        let lines = render(md, Style::new(), 80);
        let joined: String = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Title"));
        assert!(joined.contains("item one"));
        assert!(joined.contains("code"));
    }

    #[test]
    fn styles_editor_markdown_without_altering_text() {
        let text = "# Title\n**bold** and `code` and @src/foo_bar.rs";
        let mention_start = text.find("@src").expect("mention present");
        let mention = mention_start..text.len();
        let mentions = std::slice::from_ref(&mention);
        let outline = Outline::parse(text, mentions);

        let first_end = text.find('\n').expect("newline");
        let row0 = style_editor_row(text, 0..first_end, &outline, mentions);
        let row0_text: String = row0.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(row0_text, "# Title");
        assert!(row0[0].style.add_modifier.contains(Modifier::DIM));
        assert!(row0[1].style.add_modifier.contains(Modifier::BOLD));

        let row1 = style_editor_row(text, (first_end + 1)..text.len(), &outline, mentions);
        let row1_text: String = row1.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(row1_text, "**bold** and `code` and @src/foo_bar.rs");
        assert!(
            row1.iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            row1.iter()
                .any(|s| s.content == "code" && s.style == theme::code())
        );
        assert!(
            row1.iter()
                .any(|s| s.content == "@src/foo_bar.rs" && s.style == theme::accent())
        );
    }
}
