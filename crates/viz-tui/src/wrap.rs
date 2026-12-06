use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

const MARKERS: &[&str] = &[
    "• ", "◦ ", "▪ ", "› ", "│ ", "> ", "- ", "☐ ", "☑ ", "◐ ", "∴ ",
];

pub fn lines(lines: &[Line<'_>], width: u16) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|line| self::line(line, width))
        .collect()
}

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
    let mut space = None;
    for (grapheme, style) in graphemes {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width && !row.is_empty() {
            let carried = space.map_or_else(Vec::new, |at| row.split_off(at));
            rows.push(trim_end(std::mem::replace(&mut row, carried)));
            used = hang + row.iter().map(|(cell, _)| cell.width()).sum::<usize>();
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

fn hang(graphemes: &[(&str, Style)]) -> usize {
    let spaces = graphemes
        .iter()
        .take_while(|(cell, _)| *cell == " ")
        .count();
    let rest: String = graphemes[spaces..]
        .iter()
        .take(8)
        .map(|(cell, _)| *cell)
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
    while row.last().is_some_and(|(cell, _)| *cell == " ") {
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
