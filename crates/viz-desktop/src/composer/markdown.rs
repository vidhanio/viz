//! Markdown structure and keyboard behavior for the live composer draft.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use rune::{Color, Key, KeyEvent, Span, TextEdit};
use rune_kit::syntax::highlight;

use crate::theme::Theme;

#[derive(Default)]
pub struct Decorations {
    pub spans: Vec<Span>,
    pub strikes: Vec<(usize, usize, Option<Color>)>,
}

/// Structure derived from the editor text and atomic reference marks.
#[derive(Default)]
pub struct DraftOutline {
    pub pills: Vec<viz_client::core::DraftPill>,
    pub char_count: usize,
    marks: Vec<(Range<usize>, String)>,
    dark: bool,
    decorations: Decorations,
    fences: Vec<Fence>,
    /// Inline code spans (backticks included) in source order.
    code_spans: Vec<Range<usize>>,
    continuations: std::collections::BTreeMap<usize, LineContinuation>,
}

impl DraftOutline {
    pub fn parse(edit: &mut TextEdit, dark: bool) -> Self {
        let mut out = Self {
            char_count: edit.text.chars().count(),
            marks: edit
                .pills()
                .map(|(range, mark)| (range, mark.to_owned()))
                .collect(),
            dark,
            ..Self::default()
        };
        out.pills = out
            .marks
            .iter()
            .filter_map(|(range, mark)| {
                Some(viz_client::core::DraftPill {
                    range: range.clone(),
                    reference: viz_client::core::PillRef::from_mark(mark)?,
                })
            })
            .collect();
        out.pills.sort_by_key(|pill| pill.range.start);

        let mut masks: Vec<_> = out.marks.iter().map(|(range, _)| range.clone()).collect();
        masks.sort_by_key(|range| range.start);
        let masked = PillMask::new(&mut edit.text, &masks);
        let text = masked.text.as_str();
        let parser = Parser::new_ext(
            text,
            Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
        );
        let theme = Theme::get(dark);
        for (_, def) in parser.reference_definitions().iter() {
            if let Some(slice) = text.get(def.span.clone())
                && let Some(close) = slice.find("]:")
            {
                let start = def.span.start;
                let end = start + close + 2;
                out.decorations.spans.push(
                    Span::new(start, end)
                        .mono()
                        .color(theme.accent_text.alpha(0.75)),
                );
                if end < def.span.end {
                    out.decorations
                        .spans
                        .push(Span::new(end, def.span.end).mono().color(theme.faint));
                }
            }
        }
        let mut fence = None;
        let mut body_end = 0;
        for (event, range) in parser.into_offset_iter() {
            if range.is_empty() || text.get(range.clone()).is_none() {
                continue;
            }
            match &event {
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                    fence = Some((range.start, info.clone()));
                    continue;
                }
                Event::Text(_) if fence.is_some() => {
                    body_end = range.end;
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some((start, info)) = fence.take() {
                        let parsed = Fence::new(text, start..range.end, body_end);
                        parsed.decorate(text, &info, &mut out.decorations, theme);
                        out.fences.push(parsed);
                        body_end = 0;
                    }
                }
                Event::Start(Tag::BlockQuote(_)) => {
                    let (mut offset, _) = line_bounds(text, range.start);
                    for line in text[offset..range.end].split('\n') {
                        if let Some(cont) = continuation_for_line(line) {
                            out.continuations.insert(offset, cont);
                        }
                        offset += line.len() + 1;
                    }
                }
                Event::Code(_) => out.code_spans.push(range.clone()),
                Event::Start(Tag::Item) => {
                    let (start, end) = line_bounds(text, range.start);
                    if let Some(cont) = continuation_for_line(&text[start..end]) {
                        out.continuations.insert(start, cont);
                    }
                }
                _ => {}
            }
            if overlaps_pill(range.start, range.end, &masks) && is_inline_event(&event) {
                continue;
            }
            decorate_event(text, &event, range.clone(), theme, &mut out.decorations);
        }
        out
    }

    pub fn marks_match(&self, edit: &TextEdit) -> bool {
        edit.pills().eq(self
            .marks
            .iter()
            .map(|(range, mark)| (range.clone(), mark.as_str())))
    }

    /// Whether [`Self::decorations`] was built for the given `dark` mode.
    #[must_use]
    pub const fn matches_theme(&self, dark: bool) -> bool {
        self.dark == dark
    }

    pub const fn decorations(&self) -> &Decorations {
        &self.decorations
    }

    pub fn in_fence(&self, caret: usize) -> bool {
        self.fence_at(caret).is_some()
    }

    /// Whether `caret` sits inside code: a fenced block, a closed inline code
    /// span, or after an unmatched backtick earlier on its line.
    ///
    /// `CommonMark` treats an unmatched backtick as literal text, but while the
    /// closing backtick is still untyped the user is writing code; completion
    /// there would turn `` `@types/node` `` or `` `$HOME` `` into a pill.
    pub fn in_code(&self, text: &str, caret: usize) -> bool {
        if self.in_fence(caret) {
            return true;
        }
        let covering = self.code_spans.partition_point(|span| span.end <= caret);
        if self
            .code_spans
            .get(covering)
            .is_some_and(|span| span.start < caret)
        {
            return true;
        }
        let Some(before) = text.get(..caret) else {
            return false;
        };
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        before[line_start..]
            .match_indices('`')
            .map(|(offset, _)| line_start + offset)
            .any(|tick| {
                !before[..tick].ends_with('\\')
                    && !self.code_spans.iter().any(|span| span.contains(&tick))
            })
    }

    fn fence_at(&self, caret: usize) -> Option<&Fence> {
        let next = self
            .fences
            .partition_point(|fence| fence.editable.end <= caret);
        self.fences
            .get(next)
            .filter(|fence| fence.editable.contains(&caret))
    }
}

fn decorate_event(
    text: &str,
    event: &Event<'_>,
    range: Range<usize>,
    t: &Theme,
    out: &mut Decorations,
) {
    match event {
        Event::Start(Tag::Heading { level, .. }) => style_heading(text, range, *level, t, out),
        Event::Start(Tag::BlockQuote(_)) => style_blockquote(text, range, t, out),
        Event::Start(Tag::Item) => style_list_item(text, range, t, out),
        Event::TaskListMarker(checked) => style_task_marker(text, range, *checked, t, out),
        Event::Rule => out
            .spans
            .push(Span::new(range.start, range.end).color(t.faint)),
        Event::Start(Tag::Emphasis) => {
            style_delimited_inline(text, range, 1, t, out, |s, e| Span::new(s, e).italic());
        }
        Event::Start(Tag::Strong) => {
            style_delimited_inline(text, range, 2, t, out, |s, e| Span::new(s, e).weight(680.0));
        }
        Event::Start(Tag::Strikethrough) => style_strikethrough(text, range, t, out),
        Event::Code(_) => style_inline_code(text, range, t, out),
        Event::Start(Tag::Link { dest_url, .. }) => style_link(text, range, dest_url, t, out),
        Event::Start(Tag::Image { .. }) => style_image(text, range, t, out),
        Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => out.spans.push(
            Span::new(range.start, range.end)
                .mono()
                .color(t.text_secondary),
        ),
        _ => {}
    }
}

/// Masks pill labels in place while preserving their source offsets. Only
/// the labels are copied, and the guard restores them before returning.
struct PillMask<'a> {
    text: &'a mut String,
    labels: Vec<(Range<usize>, String)>,
}

impl<'a> PillMask<'a> {
    fn new(text: &'a mut String, ranges: &[Range<usize>]) -> Self {
        let mut masked = Self {
            text,
            labels: Vec::with_capacity(ranges.len()),
        };
        let mut placeholder = String::new();
        for range in ranges {
            let Some(label) = masked.text.get(range.clone()) else {
                continue;
            };
            placeholder.clear();
            placeholder.extend(label.bytes().map(|byte| match byte {
                b'\n' | b'\r' => char::from(byte),
                _ => 'x',
            }));
            masked.labels.push((range.clone(), label.to_owned()));
            masked.text.replace_range(range.clone(), &placeholder);
        }
        masked
    }
}

impl Drop for PillMask<'_> {
    fn drop(&mut self) {
        for (range, label) in self.labels.drain(..).rev() {
            self.text.replace_range(range, &label);
        }
    }
}

const fn is_inline_event(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. }
        ) | Event::Code(_)
    )
}

fn overlaps_pill(start: usize, end: usize, pills: &[Range<usize>]) -> bool {
    let next = pills.partition_point(|pill| pill.end <= start);
    pills.get(next).is_some_and(|pill| pill.start < end)
}

fn style_heading(
    text: &str,
    range: Range<usize>,
    level: HeadingLevel,
    t: &Theme,
    out: &mut Decorations,
) {
    let slice = &text[range.clone()];
    let bytes = slice.as_bytes();
    let indent = bytes.iter().take(3).take_while(|&&b| b == b' ').count();
    let hashes = bytes[indent..].iter().take_while(|&&b| b == b'#').count();
    if hashes == 0 {
        return;
    }
    let prefix_end =
        (indent + hashes + usize::from(matches!(bytes.get(indent + hashes), Some(b' ' | b'\t'))))
            .min(slice.len());
    out.spans
        .push(Span::new(range.start, range.start + prefix_end).color(t.faint));
    let body_start = range.start + prefix_end;
    let body_end = range.start + slice.trim_end_matches(['\r', '\n']).len();
    if body_start < body_end {
        let bump = match level {
            HeadingLevel::H1 => 3.0,
            HeadingLevel::H2 => 1.5,
            HeadingLevel::H3 => 0.5,
            HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => 0.0,
        };
        let mut span = Span::new(body_start, body_end).weight(680.0);
        if bump > 0.0 {
            span = span.size(t.body.size + bump);
        }
        out.spans.push(span);
    }
}

fn style_blockquote(text: &str, range: Range<usize>, t: &Theme, out: &mut Decorations) {
    let mut pos = range.start;
    let accent = t.accent_text.alpha(0.8);
    for raw_line in text[range.clone()].split('\n') {
        let line_start = pos;
        let line_end = pos + raw_line.len();
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let content_end = line_start + line.len();
        pos = (line_end + 1).min(range.end);

        if let Some(qlen) = parse_quote_prefix(line) {
            for (off, byte) in line[..qlen].bytes().enumerate() {
                if byte == b'>' {
                    let at = line_start + off;
                    out.spans.push(Span::new(at, at + 1).bold().color(accent));
                }
            }
            if line_start + qlen < content_end {
                out.spans
                    .push(Span::new(line_start + qlen, content_end).color(t.muted));
            }
        }
    }
}

fn style_list_item(text: &str, range: Range<usize>, t: &Theme, out: &mut Decorations) {
    let first_line_end = text[range.clone()]
        .find('\n')
        .map_or(range.end, |off| range.start + off);
    let first_line = text[range.start..first_line_end].trim_end_matches('\r');
    let line_start = text[..range.start].rfind('\n').map_or(0, |idx| idx + 1);
    let full_first = &text[line_start..first_line_end];
    let stripped_offset = parse_quote_prefix(full_first).unwrap_or(0);
    let probe = &full_first[stripped_offset..];
    if let Some(list) = parse_list_prefix(probe) {
        let base = line_start + stripped_offset;
        out.spans.push(
            Span::new(base + list.marker_start, base + list.marker_end)
                .bold()
                .color(t.accent_text.alpha(0.85)),
        );
    } else if let Some(list) = parse_list_prefix(first_line) {
        out.spans.push(
            Span::new(
                range.start + list.marker_start,
                range.start + list.marker_end,
            )
            .bold()
            .color(t.accent_text.alpha(0.85)),
        );
    }
}

fn style_task_marker(
    text: &str,
    range: Range<usize>,
    checked: bool,
    t: &Theme,
    out: &mut Decorations,
) {
    let color = if checked { t.accent_text } else { t.muted };
    out.spans
        .push(Span::new(range.start, range.end).mono().color(color));
    if checked {
        let line_end = text[range.end..]
            .find('\n')
            .map_or(text.len(), |off| range.end + off);
        let body_start = range.end
            + text[range.end..line_end]
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
        let body_end = text[body_start..line_end].trim_end_matches('\r').len() + body_start;
        if body_start < body_end {
            out.spans
                .push(Span::new(body_start, body_end).color(t.muted));
            out.strikes.push((body_start, body_end, Some(t.muted)));
        }
    }
}

fn style_delimited_inline(
    text: &str,
    range: Range<usize>,
    delim_len: usize,
    t: &Theme,
    out: &mut Decorations,
    make_inner: impl FnOnce(usize, usize) -> Span,
) {
    if range.len() <= delim_len * 2 {
        return;
    }
    let slice = &text[range.clone()];
    let bytes = slice.as_bytes();
    let ch = bytes[0];
    if !matches!(ch, b'*' | b'_') {
        return;
    }
    let open_ok = bytes
        .get(..delim_len)
        .is_some_and(|s| s.iter().all(|&b| b == ch));
    let close_ok = bytes
        .get(bytes.len() - delim_len..)
        .is_some_and(|s| s.iter().all(|&b| b == ch));
    if !open_ok || !close_ok {
        return;
    }
    let inner_start = range.start + delim_len;
    let inner_end = range.end - delim_len;
    out.spans
        .push(Span::new(range.start, inner_start).color(t.faint));
    out.spans.push(make_inner(inner_start, inner_end));
    out.spans
        .push(Span::new(inner_end, range.end).color(t.faint));
}

fn style_strikethrough(text: &str, range: Range<usize>, t: &Theme, out: &mut Decorations) {
    let bytes = text[range.clone()].as_bytes();
    let open_tildes = bytes.iter().take_while(|&&b| b == b'~').count().min(2);
    let close_tildes = bytes
        .iter()
        .rev()
        .take_while(|&&b| b == b'~')
        .count()
        .min(2);
    if open_tildes == 0 || close_tildes == 0 || range.len() <= open_tildes + close_tildes {
        return;
    }
    let inner_start = range.start + open_tildes;
    let inner_end = range.end - close_tildes;
    out.spans
        .push(Span::new(range.start, inner_start).color(t.faint));
    out.spans
        .push(Span::new(inner_start, inner_end).color(t.muted));
    out.strikes.push((inner_start, inner_end, Some(t.muted)));
    out.spans
        .push(Span::new(inner_end, range.end).color(t.faint));
}

fn style_inline_code(text: &str, range: Range<usize>, t: &Theme, out: &mut Decorations) {
    let bytes = text[range.clone()].as_bytes();
    let open_ticks = bytes.iter().take_while(|&&b| b == b'`').count();
    let close_ticks = bytes.iter().rev().take_while(|&&b| b == b'`').count();
    out.spans.push(
        Span::new(range.start, range.end)
            .mono()
            .bg(t.chip_fill, 2.0),
    );
    if open_ticks > 0 && close_ticks > 0 && range.len() > open_ticks + close_ticks {
        out.spans
            .push(Span::new(range.start, range.start + open_ticks).color(t.faint));
        out.spans
            .push(Span::new(range.end - close_ticks, range.end).color(t.faint));
    }
}

fn style_link(text: &str, range: Range<usize>, dest_url: &str, t: &Theme, out: &mut Decorations) {
    let slice = &text[range.clone()];
    let is_file = dest_url.starts_with("file://");
    let syntax_ink = t.faint;
    if slice.starts_with('[')
        && let Some(close_bracket) = find_closing_bracket(slice)
    {
        let label_start = range.start + 1;
        let label_end = range.start + close_bracket;
        if is_file {
            let pill_bg = flat_pill_bg(t);
            out.spans
                .push(Span::new(range.start, range.end).bg(pill_bg, 2.0));
        }
        out.spans
            .push(Span::new(range.start, label_start).color(syntax_ink));
        if label_start < label_end {
            let span = if is_file {
                Span::new(label_start, label_end)
                    .weight(500.0)
                    .color(t.text_strong)
            } else {
                Span::new(label_start, label_end)
                    .color(t.accent_text)
                    .underline(t.accent_text.alpha(0.55))
            };
            out.spans.push(span);
        }
        out.spans
            .push(Span::new(label_end, range.end).color(syntax_ink));
        return;
    }
    out.spans.push(
        Span::new(range.start, range.end)
            .color(if is_file {
                t.text_strong
            } else {
                t.accent_text
            })
            .underline(if is_file {
                t.text.alpha(0.35)
            } else {
                t.accent_text.alpha(0.55)
            }),
    );
}

fn style_image(text: &str, range: Range<usize>, t: &Theme, out: &mut Decorations) {
    let slice = &text[range.clone()];
    let syntax_ink = t.faint;
    let chip_bg = flat_pill_bg(t);
    out.spans
        .push(Span::new(range.start, range.end).bg(chip_bg, 2.0));
    if slice.starts_with("![")
        && let Some(close_bracket) = find_closing_bracket(&slice[1..])
    {
        let close_pos = close_bracket + 1;
        let alt_start = range.start + 2;
        let alt_end = range.start + close_pos;
        out.spans
            .push(Span::new(range.start, alt_start).color(syntax_ink));
        if alt_start < alt_end {
            out.spans.push(
                Span::new(alt_start, alt_end)
                    .weight(500.0)
                    .color(t.text_strong),
            );
        }
        out.spans
            .push(Span::new(alt_end, range.end).mono().color(syntax_ink));
    } else {
        out.spans
            .push(Span::new(range.start, range.end).color(t.text_strong));
    }
}

/// Resting background of neutral (file and image) markdown pills.
fn flat_pill_bg(t: &Theme) -> Color {
    crate::ui::EntityInk::neutral(t).rest
}

struct Fence {
    editable: Range<usize>,
    opening: Range<usize>,
    body: Range<usize>,
    closing: Range<usize>,
    prefix: String,
}

impl Fence {
    fn new(text: &str, block: Range<usize>, body_end: usize) -> Self {
        let block_start = text.floor_char_boundary(block.start.min(text.len()));
        let block_end = text.floor_char_boundary(block.end.clamp(block_start, text.len()));
        let (line_start, opening_end) = line_bounds(text, block_start);
        let opening_slice = text
            .get(block_start..opening_end.min(block_end))
            .unwrap_or("");
        let (marker, open_len) = opening_fence_marker(opening_slice);
        let body_start = (opening_end + 1).min(block_end);

        let trimmed_end = text
            .get(..block_end)
            .map_or(block_end, |s| s.trim_end_matches(['\r', '\n']).len());
        let (closing_line, closing_line_end) =
            line_bounds(text, trimmed_end.saturating_sub(1).max(block_start));
        let closing_range = (closing_line > opening_end && body_end <= closing_line)
            .then(|| {
                let line = text.get(closing_line..closing_line_end.min(block_end))?;
                let marker_offset = closing_fence_offset(line, marker, open_len)?;
                Some((closing_line + marker_offset)..block_end)
            })
            .flatten();

        let closed = closing_range.is_some();
        let end = if closed {
            closing_line
        } else {
            block_end + usize::from(block_end == text.len())
        };
        let prefix = text
            .get(line_start..block_start)
            .unwrap_or("")
            .chars()
            .map(|ch| if ch == '>' || ch == '\t' { ch } else { ' ' })
            .collect();
        Self {
            editable: line_start..end,
            opening: block_start..opening_end.min(block_end),
            body: body_start..if closed { closing_line } else { block_end },
            closing: closing_range.unwrap_or(block_end..block_end),
            prefix,
        }
    }

    fn decorate(&self, text: &str, info: &str, style: &mut Decorations, theme: &Theme) {
        let opening = text.get(self.opening.clone()).unwrap_or("");
        let indent = opening
            .as_bytes()
            .iter()
            .take(3)
            .take_while(|&&byte| byte == b' ')
            .count();
        let after_indent = opening.get(indent..).unwrap_or("");
        let first = after_indent.as_bytes().first().copied().unwrap_or(b'`');
        let ticks = after_indent
            .bytes()
            .take_while(|&byte| byte == first)
            .count();
        let label = after_indent.get(ticks..).unwrap_or("").trim_start();
        let label_start = self.opening.end.saturating_sub(label.len());
        let label_end = label_start + label.split_whitespace().next().map_or(0, str::len);
        let body_slice = text.get(self.body.clone()).unwrap_or("");
        let syntax = highlight(info.split_whitespace().next(), body_slice);
        for range in [
            self.opening.start..label_start,
            label_end..self.opening.end,
            self.closing.clone(),
        ] {
            if !range.is_empty() {
                style
                    .spans
                    .push(Span::new(range.start, range.end).mono().color(theme.faint));
            }
        }
        if label_start < label_end {
            style.spans.push(
                Span::new(label_start, label_end)
                    .mono()
                    .color(theme.accent_text.alpha(0.85)),
            );
        }
        if !self.body.is_empty() {
            style
                .spans
                .push(Span::new(self.body.start, self.body.end).mono());
            style.spans.extend(
                theme
                    .syntax
                    .spans(&syntax, self.body.start)
                    .into_iter()
                    .map(Span::mono),
            );
        }
    }
}

/// Extracts the opening fence marker character (`` ` `` or `~`) and its count
/// from the opening fence line.
fn opening_fence_marker(opening: &str) -> (u8, usize) {
    let bytes = opening.as_bytes();
    let indent = bytes.iter().take(3).take_while(|&&b| b == b' ').count();
    let rest = bytes.get(indent..).unwrap_or(&[]);
    let marker = rest
        .first()
        .copied()
        .filter(|&b| matches!(b, b'`' | b'~'))
        .unwrap_or(b'`');
    let len = rest.iter().take_while(|&&b| b == marker).count().max(3);
    (marker, len)
}

/// Validates a `CommonMark` closing code fence line: optional blockquote
/// prefix, up to 3 leading spaces, at least `open_len` repetitions of `marker`,
/// and only trailing spaces/tabs/`\r`. Returns the byte offset of the fence
/// run.
fn closing_fence_offset(line: &str, marker: u8, open_len: usize) -> Option<usize> {
    let trimmed = line.trim_end_matches([' ', '\t', '\r']);
    let quote = parse_quote_prefix(trimmed).unwrap_or(0);
    let after_quote = trimmed.get(quote..)?.as_bytes();
    let spaces = after_quote
        .iter()
        .take(3)
        .take_while(|&&b| b == b' ')
        .count();
    let fence = after_quote.get(spaces..)?;
    if fence.len() < open_len || !fence.iter().all(|&b| b == marker) {
        return None;
    }
    Some(quote + spaces)
}

const fn find_closing_bracket(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut i = 1usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Handles Markdown keyboard ergonomics on the composer [`TextEdit`]:
/// fence-aware Enter (so Return inside a ```` ```lang ```` block inserts a
/// newline instead of submitting), list/blockquote continuation on Shift+Enter,
/// Tab/Shift+Tab indentation in lists and code fences, selection wrapping with
/// `*`/`~`/`` ` ``, and Markdown delimiter shortcuts (`Cmd/Ctrl+I`,
/// `Shift+Cmd/Ctrl+B`, `Shift+Cmd/Ctrl+X`, `Cmd/Ctrl+E`).
pub fn handle_key(edit: &mut TextEdit, outline: &DraftOutline, ev: &KeyEvent) -> bool {
    if edit.preedit().is_some() {
        return false;
    }
    let primary = ev.mods.cmd || ev.mods.ctrl;

    if ev.key == Key::Tab && !primary && !ev.mods.alt {
        return handle_tab(edit, outline, ev.mods.shift);
    }

    if ev.key == Key::Enter && !primary {
        return handle_enter(edit, outline, ev.mods.shift || ev.mods.alt);
    }

    if let Key::Command(ch) = ev.key
        && !ev.mods.alt
    {
        let mut buf = [0u8; 4];
        return handle_shortcut(edit, ch.encode_utf8(&mut buf), ev.mods.shift);
    }

    if let Key::Text(ch) = &ev.key {
        if primary && !ev.mods.alt {
            return handle_shortcut(edit, ch, ev.mods.shift);
        }
        if !primary && !ev.mods.alt && edit.anchor != edit.focus {
            let wrap = match ch.as_str() {
                "`" => Some("`"),
                "*" => Some("*"),
                "~" => Some("~~"),
                _ => None,
            };
            if let Some(delim) = wrap {
                wrap_selection(edit, delim);
                return true;
            }
        }
    }

    false
}

fn handle_shortcut(edit: &mut TextEdit, ch: &str, shift: bool) -> bool {
    let lower = ch.to_ascii_lowercase();
    let delim = if shift {
        match lower.as_str() {
            "b" => Some("**"),
            "x" => Some("~~"),
            _ => None,
        }
    } else {
        match lower.as_str() {
            "i" => Some("*"),
            "e" | "`" => Some("`"),
            "b" if edit.anchor != edit.focus => Some("**"),
            _ => None,
        }
    };
    let Some(delim) = delim else {
        return false;
    };
    toggle_wrap(edit, delim);
    true
}

fn handle_enter(edit: &mut TextEdit, outline: &DraftOutline, newline_mod: bool) -> bool {
    let caret = edit
        .text
        .floor_char_boundary(edit.focus.min(edit.text.len()));
    if let Some(fence) = outline.fence_at(caret) {
        let (start, end) = line_bounds(&edit.text, caret);
        let line = edit.text.get(start..end).unwrap_or("");
        let marker_prefix = parse_quote_prefix(line).unwrap_or(0);
        let whitespace = line
            .get(marker_prefix..)
            .unwrap_or("")
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let prefix = line.get(..marker_prefix + whitespace).unwrap_or("");
        let indent = if prefix.len() >= fence.prefix.len() {
            prefix
        } else {
            &fence.prefix
        };
        let mut insertion = String::with_capacity(1 + indent.len());
        insertion.push('\n');
        insertion.push_str(indent);
        edit.insert(&insertion);
        return true;
    }
    if !newline_mod || edit.anchor != edit.focus {
        return false;
    }
    let (line_start, line_end) = line_bounds(&edit.text, caret);
    let line = edit.text.get(line_start..line_end).unwrap_or("");

    if let Some(cont) = outline.continuations.get(&line_start)
        && let Some(rest) = line.get(cont.prefix_len..)
    {
        let rest_trimmed = rest.trim();
        if rest_trimmed.is_empty() && caret >= line_start + cont.prefix_len {
            edit.undo_group(|e| {
                e.set_selection(line_start, line_end);
                e.insert("");
            });
            return true;
        }
        if caret >= line_start + cont.prefix_len {
            let mut insertion = String::with_capacity(1 + cont.next_prefix.len());
            insertion.push('\n');
            insertion.push_str(&cont.next_prefix);
            edit.insert(&insertion);
            return true;
        }
    }
    false
}

fn handle_tab(edit: &mut TextEdit, outline: &DraftOutline, outdent: bool) -> bool {
    let caret = edit
        .text
        .floor_char_boundary(edit.focus.min(edit.text.len()));
    let in_fence = outline.in_fence(caret);
    let (line_start, line_end) = line_bounds(&edit.text, caret);
    let line = edit.text.get(line_start..line_end).unwrap_or("");
    let is_list = outline
        .continuations
        .get(&line_start)
        .is_some_and(|cont| cont.list);

    if !in_fence && !is_list {
        return false;
    }
    if in_fence && !outdent && edit.anchor == edit.focus {
        edit.insert("  ");
        return true;
    }

    if outdent {
        let removable = line
            .bytes()
            .take(2)
            .take_while(|&b| b == b' ')
            .count()
            .max(usize::from(line.starts_with('\t')));
        if removable == 0 {
            return true;
        }
        let new_focus = caret.saturating_sub(removable).max(line_start);
        edit.undo_group(|e| {
            e.set_selection(line_start, line_start + removable);
            e.insert("");
            e.set_caret(new_focus);
        });
        return true;
    }

    let new_focus = caret + 2;
    edit.undo_group(|e| {
        e.set_selection(line_start, line_start);
        e.insert("  ");
        e.set_caret(new_focus);
    });
    true
}

fn selection_bounds(edit: &TextEdit) -> (usize, usize) {
    let raw_a = edit.anchor.min(edit.focus).min(edit.text.len());
    let raw_b = edit.anchor.max(edit.focus).min(edit.text.len());
    let a = edit.text.floor_char_boundary(raw_a);
    let b = edit.text.floor_char_boundary(raw_b).max(a);
    (a, b)
}

fn wrap_selection(edit: &mut TextEdit, delim: &str) {
    let (a, b) = selection_bounds(edit);
    let Some(selected) = edit.text.get(a..b).map(str::to_owned) else {
        return;
    };
    let dlen = delim.len();
    let mut wrapped = String::with_capacity(selected.len() + dlen * 2);
    wrapped.push_str(delim);
    wrapped.push_str(&selected);
    wrapped.push_str(delim);
    edit.undo_group(|e| {
        e.set_selection(a, b);
        e.insert(&wrapped);
        e.set_selection(a + dlen, a + dlen + selected.len());
    });
}

fn toggle_wrap(edit: &mut TextEdit, delim: &str) {
    let (a, b) = selection_bounds(edit);
    let dlen = delim.len();
    if a == b {
        let mut pair = String::with_capacity(dlen * 2);
        pair.push_str(delim);
        pair.push_str(delim);
        edit.undo_group(|e| {
            e.insert(&pair);
            e.set_caret(a + dlen);
        });
        return;
    }

    let wrapped_outside = a >= dlen
        && b + dlen <= edit.text.len()
        && edit.text.get(a - dlen..a) == Some(delim)
        && edit.text.get(b..b + dlen) == Some(delim);
    if wrapped_outside {
        let Some(inner) = edit.text.get(a..b).map(str::to_owned) else {
            return;
        };
        edit.undo_group(|e| {
            e.set_selection(a - dlen, b + dlen);
            e.insert(&inner);
            e.set_selection(a - dlen, a - dlen + inner.len());
        });
        return;
    }

    if let Some(selected) = edit.text.get(a..b)
        && selected.len() >= dlen * 2
        && selected.starts_with(delim)
        && selected.ends_with(delim)
        && let Some(inner) = selected.get(dlen..selected.len() - dlen).map(str::to_owned)
    {
        edit.undo_group(|e| {
            e.set_selection(a, b);
            e.insert(&inner);
            e.set_selection(a, a + inner.len());
        });
        return;
    }

    wrap_selection(edit, delim);
}

struct LineContinuation {
    list: bool,
    prefix_len: usize,
    next_prefix: String,
}

fn continuation_for_line(line: &str) -> Option<LineContinuation> {
    if let Some(quote_len) = parse_quote_prefix(line) {
        let after = &line[quote_len..];
        if let Some(list) = parse_list_prefix(after) {
            let mut next = line[..quote_len].to_owned();
            let (extra_len, list_next) = list_continuation(after, &list);
            next.push_str(&list_next);
            return Some(LineContinuation {
                list: true,
                prefix_len: quote_len + extra_len,
                next_prefix: next,
            });
        }
        return Some(LineContinuation {
            list: false,
            prefix_len: quote_len,
            next_prefix: line[..quote_len].to_owned(),
        });
    }
    let list = parse_list_prefix(line)?;
    let (prefix_len, next_prefix) = list_continuation(line, &list);
    Some(LineContinuation {
        list: true,
        prefix_len,
        next_prefix,
    })
}

fn list_continuation(line: &str, list: &ListPrefix) -> (usize, String) {
    let indent = &line[..list.marker_start];
    let after = &line[list.content_start..];
    if let Some((_, box_end)) = parse_task_box(after) {
        let marker = &line[list.marker_start..list.marker_end];
        return (
            list.content_start + box_end,
            format!("{indent}{marker} [ ] "),
        );
    }
    if let Some((num, delim)) = list.numbered {
        return (
            list.content_start,
            format!("{indent}{}{delim} ", num.saturating_add(1)),
        );
    }
    let marker = &line[list.marker_start..list.marker_end];
    (list.content_start, format!("{indent}{marker} "))
}

fn line_bounds(text: &str, caret: usize) -> (usize, usize) {
    let caret = text.floor_char_boundary(caret.min(text.len()));
    let start = text[..caret].rfind('\n').map_or(0, |i| i + 1);
    let end = text[caret..]
        .find('\n')
        .map_or(text.len(), |off| caret + off);
    (start, end)
}

fn parse_quote_prefix(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut saw_gt = false;
    while i < bytes.len() {
        let mut spaces = 0usize;
        while i + spaces < bytes.len() && bytes[i + spaces] == b' ' && spaces < 3 {
            spaces += 1;
        }
        if bytes.get(i + spaces) == Some(&b'>') {
            saw_gt = true;
            i += spaces + 1;
            if bytes.get(i) == Some(&b' ') {
                i += 1;
            }
        } else {
            break;
        }
    }
    saw_gt.then_some(i)
}

struct ListPrefix {
    marker_start: usize,
    marker_end: usize,
    content_start: usize,
    numbered: Option<(u64, char)>,
}

fn parse_list_prefix(line: &str) -> Option<ListPrefix> {
    let bytes = line.as_bytes();
    let indent = bytes
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    let rest = bytes.get(indent..)?;
    if rest.len() >= 2 && matches!(rest[0], b'-' | b'*' | b'+') && matches!(rest[1], b' ' | b'\t') {
        return Some(ListPrefix {
            marker_start: indent,
            marker_end: indent + 1,
            content_start: indent + 2,
            numbered: None,
        });
    }
    let digits = rest
        .iter()
        .take(9)
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits > 0
        && rest.len() >= digits + 2
        && matches!(rest[digits], b'.' | b')')
        && matches!(rest[digits + 1], b' ' | b'\t')
    {
        let num = line[indent..indent + digits].parse::<u64>().ok()?;
        let delim = rest[digits] as char;
        return Some(ListPrefix {
            marker_start: indent,
            marker_end: indent + digits + 1,
            content_start: indent + digits + 2,
            numbered: Some((num, delim)),
        });
    }
    None
}

const fn parse_task_box(rest: &str) -> Option<(bool, usize)> {
    let bytes = rest.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
        && matches!(bytes[3], b' ' | b'\t')
    {
        return Some((bytes[1] != b' ', 4));
    }
    None
}
