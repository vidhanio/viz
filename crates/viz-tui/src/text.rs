//! Sanitized styled text, grapheme-aware wrapping with logical source
//! offsets, OSC 8 links, and cell painting helpers.

use std::{num::NonZeroU16, ops::Range};

use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block as FrameBlock, Clear, Widget},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;

#[derive(Debug, Clone)]
pub struct Span {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

impl Span {
    #[must_use]
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            link: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Line {
    pub spans: Vec<Span>,
    pub source: Range<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct Block {
    pub source: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    Prose,
    Preserve,
}

#[derive(Debug, Clone)]
struct Atom {
    text: String,
    width: usize,
    style: Style,
    link: Option<String>,
    source: Range<usize>,
}

impl Atom {
    fn is_break(&self) -> bool {
        self.text == "\n"
    }

    fn is_space(&self) -> bool {
        self.text.chars().all(char::is_whitespace)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHit {
    pub area: Rect,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub enum Highlight {
    None,
    Bg(Color),
    Selection { range: Range<usize>, color: Color },
}

fn clean(text: &str, keep_breaks: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\t') {
                out.push(if keep_breaks { ch } else { ' ' });
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[must_use]
pub fn sanitize_line(text: &str) -> String {
    clean(text, false)
}

#[must_use]
pub fn sanitize_content(text: &str) -> String {
    clean(text, true)
}

#[must_use]
pub fn sanitize_uri(uri: &str) -> String {
    uri.chars().filter(|ch| !ch.is_control()).collect()
}

fn normalize(spans: &[Span]) -> (String, Vec<Atom>) {
    let mut source = String::new();
    let mut atoms = Vec::new();
    let mut push = |text: String, width: usize, style: Style, link: Option<String>| {
        let start = source.len();
        source.push_str(&text);
        atoms.push(Atom {
            text,
            width,
            style,
            link,
            source: start..source.len(),
        });
    };
    for span in spans {
        let link = span
            .link
            .as_deref()
            .map(sanitize_uri)
            .filter(|uri| !uri.is_empty());
        for grapheme in span.text.graphemes(true) {
            if grapheme.contains('\n') {
                push("\n".to_owned(), 0, span.style, None);
            } else if grapheme == "\t" {
                for _ in 0..4 {
                    push(" ".to_owned(), 1, span.style, link.clone());
                }
            } else {
                let text: String = grapheme.chars().filter(|ch| !ch.is_control()).collect();
                if !text.is_empty() {
                    let width = UnicodeWidthStr::width(text.as_str());
                    push(text, width, span.style, link.clone());
                }
            }
        }
    }
    (source, atoms)
}

impl Block {
    #[must_use]
    pub fn wrap(spans: &[Span], width: u16, mode: WrapMode) -> Self {
        let max_width = usize::from(width.max(1));
        let (source, atoms) = normalize(spans);
        let mut block = Self {
            source,
            lines: Vec::new(),
        };
        let mut segment = Vec::new();
        let mut start = 0usize;
        for atom in atoms {
            if atom.is_break() {
                push_segment(&mut block, &segment, start, max_width, mode);
                start = atom.source.end;
                segment.clear();
            } else {
                segment.push(atom);
            }
        }
        if !segment.is_empty() || block.lines.is_empty() {
            push_segment(&mut block, &segment, start, max_width, mode);
        }
        if block.lines.is_empty() {
            block.lines.push(Line {
                spans: Vec::new(),
                source: 0..0,
            });
        }
        block
    }

    #[must_use]
    pub fn blank() -> Self {
        Self {
            source: String::new(),
            lines: vec![Line {
                spans: Vec::new(),
                source: 0..0,
            }],
        }
    }

    pub fn append(&mut self, mut other: Self, separator: &str) {
        if other.lines.is_empty() && other.source.is_empty() {
            return;
        }
        if !self.lines.is_empty() && !separator.is_empty() {
            self.source.push_str(separator);
        }
        let base = self.source.len();
        self.source.push_str(&other.source);
        for line in &mut other.lines {
            line.source.start += base;
            line.source.end += base;
        }
        self.lines.extend(other.lines);
    }
}

fn push_segment(block: &mut Block, atoms: &[Atom], start: usize, max_width: usize, mode: WrapMode) {
    if atoms.is_empty() {
        block.lines.push(Line {
            spans: Vec::new(),
            source: start..start,
        });
        return;
    }
    let rows = match mode {
        WrapMode::Prose => wrap_prose(atoms, max_width),
        WrapMode::Preserve => wrap_preserve(atoms, max_width),
    };
    for indices in rows {
        let mut spans: Vec<Span> = Vec::new();
        for &index in &indices {
            let atom = &atoms[index];
            if let Some(last) = spans.last_mut()
                && last.style == atom.style
                && last.link == atom.link
            {
                last.text.push_str(&atom.text);
            } else {
                spans.push(Span {
                    text: atom.text.clone(),
                    style: atom.style,
                    link: atom.link.clone(),
                });
            }
        }
        let source = match (indices.first(), indices.last()) {
            (Some(&first), Some(&last)) => atoms[first].source.start..atoms[last].source.end,
            _ => start..start,
        };
        block.lines.push(Line { spans, source });
    }
}

fn wrap_preserve(atoms: &[Atom], max_width: usize) -> Vec<Vec<usize>> {
    let mut rows = Vec::new();
    let mut current = Vec::new();
    let mut width = 0usize;
    for (index, atom) in atoms.iter().enumerate() {
        if atom.width > 0 && width > 0 && width + atom.width > max_width {
            rows.push(std::mem::take(&mut current));
            width = 0;
        }
        current.push(index);
        width += atom.width;
        if atom.width > max_width {
            rows.push(std::mem::take(&mut current));
            width = 0;
        }
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

#[expect(
    clippy::needless_range_loop,
    reason = "indices are word positions pushed into wrapped rows"
)]
fn wrap_prose(atoms: &[Atom], max_width: usize) -> Vec<Vec<usize>> {
    let mut rows = Vec::new();
    let mut current = Vec::new();
    let mut width = 0usize;
    let mut space = Vec::new();
    let mut index = 0usize;
    while index < atoms.len() {
        if atoms[index].is_space() {
            while index < atoms.len() && atoms[index].is_space() {
                space.push(index);
                index += 1;
            }
            continue;
        }
        let start = index;
        while index < atoms.len() && !atoms[index].is_space() {
            index += 1;
        }
        let word_width: usize = atoms[start..index].iter().map(|atom| atom.width).sum();
        let space_width: usize = space.iter().map(|&pos| atoms[pos].width).sum();
        if width > 0 && width + space_width + word_width > max_width {
            rows.push(std::mem::take(&mut current));
            width = 0;
        } else if width > 0 && width + space_width <= max_width {
            for &pos in &space {
                width += atoms[pos].width;
                current.push(pos);
            }
        }
        space.clear();
        if word_width <= max_width {
            for pos in start..index {
                width += atoms[pos].width;
                current.push(pos);
            }
        } else {
            for pos in start..index {
                let atom_width = atoms[pos].width;
                if atom_width > 0 && width > 0 && width + atom_width > max_width {
                    rows.push(std::mem::take(&mut current));
                    width = 0;
                }
                current.push(pos);
                width += atom_width;
                if atom_width > max_width {
                    rows.push(std::mem::take(&mut current));
                    width = 0;
                }
            }
        }
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

#[must_use]
pub fn truncate(text: &str, width: u16) -> String {
    let text = sanitize_line(text);
    let max_width = usize::from(width);
    if UnicodeWidthStr::width(text.as_str()) <= max_width {
        return text;
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if used + grapheme_width + 1 > max_width {
            break;
        }
        out.push_str(grapheme);
        used += grapheme_width;
    }
    out.push('…');
    out
}

pub fn fill_bg(buf: &mut Buffer, area: Rect, color: Color) {
    let area = area.intersection(buf.area);
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(color);
            }
        }
    }
}

pub fn draw_box(buf: &mut Buffer, area: Rect, title: &str, theme: &Theme) -> Rect {
    Clear.render(area, buf);
    fill_bg(buf, area, theme.roles.surface_raised);
    let block = FrameBlock::bordered()
        .border_style(theme.fg(theme.roles.border_control))
        .style(Style::default().bg(theme.roles.surface_raised))
        .title(ratatui::text::Line::from(ratatui::text::Span::styled(
            format!(" {} ", sanitize_line(title)),
            theme
                .fg(theme.roles.text_strong)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(area);
    block.render(area, buf);
    inner
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::excessive_nesting,
    reason = "cell painting takes a line, origin, clip, highlight, and link collector"
)]
pub fn render_line(
    line: &Line,
    origin: (u16, u16),
    clip: Rect,
    buf: &mut Buffer,
    highlight: Highlight,
    links: &mut Vec<LinkHit>,
) {
    let (origin_x, y) = origin;
    if y < clip.y || y >= clip.bottom() {
        return;
    }
    let mut x = origin_x;
    let mut offset = 0usize;
    for span in &line.spans {
        let uri = span
            .link
            .as_deref()
            .map(sanitize_uri)
            .filter(|uri| !uri.is_empty());
        let start_x = x;
        for (local, grapheme) in span.text.grapheme_indices(true) {
            let width = UnicodeWidthStr::width(grapheme);
            let Ok(cell_width) = u16::try_from(width) else {
                continue;
            };
            if cell_width == 0 {
                continue;
            }
            let start = line.source.start + offset + local;
            let end = start + grapheme.len();
            let mut style = span.style;
            let background = match &highlight {
                Highlight::Bg(color) => Some(*color),
                Highlight::Selection { range, color } if start < range.end && end > range.start => {
                    Some(*color)
                }
                Highlight::None | Highlight::Selection { .. } => None,
            };
            if let Some(color) = background {
                style = style.bg(color);
            }
            let symbol = uri.as_ref().map_or_else(
                || grapheme.to_owned(),
                |uri| format!("\x1b]8;;{uri}\x1b\\{grapheme}\x1b]8;;\x1b\\"),
            );
            for delta in 0..cell_width {
                let Some(cell) = buf
                    .cell_mut((x + delta, y))
                    .filter(|_| x + delta >= clip.x && x + delta < clip.right())
                else {
                    continue;
                };
                cell.set_style(style);
                if delta == 0 {
                    cell.set_symbol(&symbol);
                    if uri.is_some() {
                        cell.set_diff_option(CellDiffOption::ForcedWidth(
                            NonZeroU16::new(cell_width).unwrap_or(NonZeroU16::MIN),
                        ));
                    }
                } else {
                    cell.set_symbol(" ");
                }
            }
            x = x.saturating_add(cell_width);
            if x >= clip.right() {
                break;
            }
        }
        offset += span.text.len();
        if let Some(uri) = uri
            && x > start_x
        {
            let left = start_x.max(clip.x);
            let right = x.min(clip.right());
            if right > left {
                links.push(LinkHit {
                    area: Rect::new(left, y, right - left, 1),
                    uri,
                });
            }
        }
        if x >= clip.right() {
            break;
        }
    }
}
