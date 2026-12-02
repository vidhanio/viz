//! Word wrapping of styled lines, with hanging indents under markers.

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

/// Prefixes that continuation rows hang under.
const MARKERS: &[&str] = &[
    "• ", "◦ ", "▪ ", "› ", "│ ", "> ", "- ", "☐ ", "☑ ", "◐ ", "∴ ",
];

/// Wraps every line to `width` columns.
pub fn lines(lines: &[Line<'_>], width: u16) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|line| self::line(line, width))
        .collect()
}

/// Wraps one line at word boundaries, breaking inside a word only when it
/// is longer than a row. A line whose style has a background fills every row
/// it wraps to, so blocks of such lines read as a solid panel.
pub fn line(line: &Line<'_>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let fill = line.style.bg.is_some();
    let graphemes: Vec<(&str, Style)> = line
        .spans
        .iter()
        .flat_map(|span| {
            let style = line.style.patch(span.style);
            span.content
                .graphemes(true)
                .map(move |grapheme| (grapheme, style))
        })
        .collect();
    let hang = hang(&graphemes).min(width / 2);
    let mut rows: Vec<Vec<(&str, Style)>> = Vec::new();
    let mut row: Vec<(&str, Style)> = Vec::new();
    let mut used = 0;
    // The index in `row` just after its last space.
    let mut space = None;
    for (grapheme, style) in graphemes {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width && !row.is_empty() {
            let carried = space.map_or_else(Vec::new, |at| row.split_off(at));
            rows.push(trim_end(std::mem::replace(&mut row, carried)));
            used = hang + row.iter().map(|(g, _)| g.width()).sum::<usize>();
            space = None;
            if grapheme == " " && row.is_empty() {
                continue;
            }
        }
        row.push((grapheme, style));
        used += grapheme_width;
        if grapheme == " " {
            space = Some(row.len());
        }
    }
    rows.push(row);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let mut out = to_line(row, if index > 0 { hang } else { 0 });
            if fill {
                fill_row(&mut out, line.style, width);
            }
            out
        })
        .collect()
}

/// Gives every cell of `row` the background of `style`, out to `width`.
fn fill_row(row: &mut Line<'static>, style: Style, width: usize) {
    for span in &mut row.spans {
        span.style = style.patch(span.style);
    }
    let used = row.width();
    if used < width {
        row.spans
            .push(Span::styled(" ".repeat(width - used), style));
    }
    row.style = style;
}

/// The width continuation rows are indented by: leading spaces and a marker.
fn hang(graphemes: &[(&str, Style)]) -> usize {
    let spaces = graphemes.iter().take_while(|(g, _)| *g == " ").count();
    let rest: String = graphemes[spaces..]
        .iter()
        .take(8)
        .map(|(g, _)| *g)
        .collect();
    let marker = MARKERS
        .iter()
        .find(|marker| rest.starts_with(**marker))
        .map(|marker| marker.width())
        .or_else(|| {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            (digits > 0 && rest[digits..].starts_with(". ")).then_some(digits + 2)
        })
        .unwrap_or(0);
    spaces + marker
}

fn trim_end(mut row: Vec<(&str, Style)>) -> Vec<(&str, Style)> {
    while row.last().is_some_and(|(g, _)| *g == " ") {
        row.pop();
    }
    row
}

fn to_line(row: Vec<(&str, Style)>, indent: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if indent > 0 {
        spans.push(Span::raw(" ".repeat(indent)));
    }
    for (grapheme, style) in row {
        let after_indent = indent > 0 && spans.len() == 1;
        match spans.last_mut() {
            Some(last) if last.style == style && !after_indent => {
                last.content.to_mut().push_str(grapheme);
            }
            _ => spans.push(Span::styled(grapheme.to_owned(), style)),
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn wraps_at_spaces() {
        let wrapped = line(&Line::from("the quick brown fox"), 10);
        assert_eq!(text(&wrapped), ["the quick", "brown fox"]);
    }

    #[test]
    fn breaks_long_words() {
        let wrapped = line(&Line::from("abcdefghij"), 4);
        assert_eq!(text(&wrapped), ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn hangs_under_markers() {
        let wrapped = line(&Line::from("  • one two three"), 10);
        assert_eq!(text(&wrapped), ["  • one", "    two", "    three"]);
    }

    #[test]
    fn fills_rows_of_lines_with_a_background() {
        let style = Style::new().bg(ratatui::style::Color::Rgb(1, 2, 3));
        let wrapped = line(&Line::styled("one two", style), 5);
        assert!(wrapped.iter().all(|row| row.width() == 5));
        assert!(
            wrapped
                .iter()
                .flat_map(|row| &row.spans)
                .all(|span| span.style.bg == style.bg)
        );
        let empty = line(&Line::default().style(style), 3);
        assert_eq!(empty[0].width(), 3);
    }

    #[test]
    fn keeps_wide_characters_whole() {
        let wrapped = line(&Line::from("日本語"), 4);
        assert_eq!(text(&wrapped), ["日本", "語"]);
    }
}
