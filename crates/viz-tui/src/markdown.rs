//! Markdown to styled terminal lines via `tui-markdown`, including GFM
//! tables wrapped to the terminal width.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use tui_markdown::{AlertKind, Options, StyleSheet, from_str_with_options};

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
}
