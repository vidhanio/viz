//! Markdown decorations and keyboard edits for live prompt composers. Desktop
//! and TUI apply the [`TextReplacement`] edits returned by [`Outline`] and the
//! wrap helpers.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Semantic Markdown highlight span over byte offsets of the source draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub kind: SpanKind,
}

/// Visual role of a [`Span`] inside a Markdown draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Syntax,
    Heading(u8),
    QuoteMarker,
    QuoteText,
    ListMarker,
    TaskMarker { checked: bool },
    TaskDone,
    Emphasis,
    Strong,
    Strikethrough,
    InlineCode,
    LinkLabel { is_file: bool, bare: bool },
    FileLinkPill,
    ImageChip,
    ImageAlt,
    ImageSyntax,
    RefLabel,
    RefUrl,
    IndentedCode,
    FenceSyntax,
    FenceInfo,
    FenceBody,
}

/// A parsed fenced code block within a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fence {
    pub editable: Range<usize>,
    pub opening: Range<usize>,
    pub body: Range<usize>,
    pub closing: Range<usize>,
    pub info: String,
    pub prefix: String,
}

/// How an Enter keypress should be interpreted by [`Outline::enter_edit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterMode {
    /// Plain Enter: submits except inside fenced code blocks.
    Plain,
    /// Modified Enter: newline that continues or exits lists and blockquotes.
    Newline,
}

/// Direction for [`Outline::tab_edit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndentDirection {
    Indent,
    Outdent,
}

/// Result of [`Outline::tab_edit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabOutcome {
    /// Caret is outside lists and fences; the caller handles Tab.
    Unhandled,
    /// Caret is in a list/fence and nothing needed changing.
    Consumed,
    Replace(TextReplacement),
}

/// A self-contained text edit and resulting selection range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextReplacement {
    pub range: Range<usize>,
    pub text: String,
    pub selection: Range<usize>,
}

/// Parsed Markdown structure of a live composer draft.
#[derive(Debug, Clone, Default)]
pub struct Outline {
    spans: Vec<Span>,
    fences: Vec<Fence>,
}

impl Outline {
    /// Parses `text`; `masked_ranges` are valid, single-line pills or mentions.
    #[must_use]
    pub fn parse(text: &str, masked_ranges: &[Range<usize>]) -> Self {
        let mut out = Self::default();
        let masked = mask_ranges(text, masked_ranges);
        let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let parser = Parser::new_ext(&masked, options);
        for (_, definition) in parser.reference_definitions().iter() {
            reference(&masked, definition.span.clone(), &mut out.spans);
        }
        let mut block = None;
        for (event, range) in parser.into_offset_iter() {
            if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = &event {
                block = Some((range.start, info.to_string()));
                continue;
            }
            if matches!(&event, Event::End(TagEnd::CodeBlock))
                && let Some((start, info)) = block.take()
            {
                let fence = Fence::new(&masked, start..range.end, info);
                fence_spans(&fence, &masked, &mut out.spans);
                out.fences.push(fence);
                continue;
            }
            decorate(&masked, &event, range, &mut out.spans);
        }
        out
    }

    /// Semantic highlight spans in emission order.
    #[must_use]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Parsed fenced code blocks in source order.
    #[must_use]
    pub fn fences(&self) -> &[Fence] {
        &self.fences
    }

    /// Whether `caret` sits inside an editable fenced code block.
    #[must_use]
    pub fn in_fence(&self, caret: usize) -> bool {
        self.fences
            .iter()
            .any(|fence| fence.editable.contains(&caret))
    }

    /// Whether `caret` sits inside code: a fence, closed code span, or an
    /// unmatched backtick on its line (still being typed, so completion is
    /// off).
    #[must_use]
    pub fn in_code(&self, text: &str, caret: usize) -> bool {
        let caret = text.floor_char_boundary(caret.min(text.len()));
        if self.in_fence(caret) || self.in_inline_code(caret) {
            return true;
        }
        let before = &text[..caret];
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        before[line_start..]
            .match_indices('`')
            .map(|(offset, _)| line_start + offset)
            .any(|tick| !before[..tick].ends_with('\\') && !self.in_inline_code(tick))
    }

    /// Computes a Markdown-aware Enter edit.
    #[must_use]
    pub fn enter_edit(
        &self,
        text: &str,
        selection: Range<usize>,
        mode: EnterMode,
    ) -> Option<TextReplacement> {
        let (start, end) = clamp_selection(text, selection);
        if let Some(fence) = self
            .fences
            .iter()
            .find(|fence| fence.editable.contains(&end))
        {
            let (line_start, line_end) = line_bounds(text, end);
            let indent = line_indent(&text[line_start..line_end]);
            let indent = if indent.len() >= fence.prefix.len() {
                indent
            } else {
                &fence.prefix
            };
            return Some(replace(start..end, format!("\n{indent}"), start));
        }
        if mode != EnterMode::Newline || start != end {
            return None;
        }
        let (line_start, line_end) = line_bounds(text, end);
        let prefix = line_prefix(&text[line_start..line_end])?;
        let rest = &text[line_start + prefix.content..line_end];
        if rest.trim().is_empty() {
            return Some(replace(line_start..line_end, String::new(), line_start));
        }
        Some(replace(end..end, format!("\n{}", prefix.next), end))
    }

    /// Computes a Markdown-aware Tab or Shift+Tab edit.
    #[must_use]
    pub fn tab_edit(
        &self,
        text: &str,
        selection: Range<usize>,
        direction: IndentDirection,
    ) -> TabOutcome {
        let (start, end) = clamp_selection(text, selection);
        let (line_start, line_end) = line_bounds(text, end);
        let line = &text[line_start..line_end];
        let in_fence = self.in_fence(end);
        let is_list = line_prefix(line).is_some_and(|prefix| !prefix.marker.is_empty());
        if !in_fence && !is_list {
            return TabOutcome::Unhandled;
        }
        if in_fence && direction == IndentDirection::Indent && start == end {
            return TabOutcome::Replace(replace(end..end, "  ".to_owned(), end));
        }
        if direction == IndentDirection::Outdent {
            let removable = outdent(line);
            if removable == 0 {
                return TabOutcome::Consumed;
            }
            let focus = end.saturating_sub(removable).max(line_start);
            return TabOutcome::Replace(edit(
                line_start..line_start + removable,
                String::new(),
                focus..focus,
            ));
        }
        TabOutcome::Replace(replace(line_start..line_start, "  ".to_owned(), end))
    }

    fn in_inline_code(&self, caret: usize) -> bool {
        self.spans
            .iter()
            .any(|span| span.kind == SpanKind::InlineCode && span.range.contains(&caret))
    }
}

/// Wraps `selection` in `delim`, keeping the inner text selected.
#[must_use]
pub fn wrap_selection(text: &str, selection: Range<usize>, delim: &str) -> Option<TextReplacement> {
    let (start, end) = clamp_selection(text, selection);
    let selected = text.get(start..end)?;
    let width = delim.len();
    Some(edit(
        start..end,
        format!("{delim}{selected}{delim}"),
        start + width..start + width + selected.len(),
    ))
}

/// Toggles `delim` around `selection`, or inserts an empty delimiter pair with
/// the caret inside when the selection is collapsed.
#[must_use]
pub fn toggle_wrap(text: &str, selection: Range<usize>, delim: &str) -> Option<TextReplacement> {
    let (start, end) = clamp_selection(text, selection);
    let width = delim.len();
    if start == end {
        return Some(edit(
            start..start,
            format!("{delim}{delim}"),
            start + width..start + width,
        ));
    }
    if start >= width
        && end + width <= text.len()
        && text.get(start - width..start) == Some(delim)
        && text.get(end..end + width) == Some(delim)
    {
        let inner = text.get(start..end)?.to_owned();
        return Some(edit(
            start - width..end + width,
            inner,
            start - width..start - width + end - start,
        ));
    }
    if let Some(inner) = text
        .get(start..end)?
        .strip_prefix(delim)
        .and_then(|selected| selected.strip_suffix(delim))
    {
        return Some(edit(
            start..end,
            inner.to_owned(),
            start..start + inner.len(),
        ));
    }
    wrap_selection(text, start..end, delim)
}

const fn edit(range: Range<usize>, text: String, selection: Range<usize>) -> TextReplacement {
    TextReplacement {
        range,
        text,
        selection,
    }
}

const fn replace(range: Range<usize>, text: String, focus: usize) -> TextReplacement {
    let caret = focus + text.len();
    edit(range, text, caret..caret)
}

fn clamp_selection(text: &str, selection: Range<usize>) -> (usize, usize) {
    let start = text.floor_char_boundary(selection.start.min(selection.end).min(text.len()));
    let end = text.floor_char_boundary(selection.start.max(selection.end).min(text.len()));
    (start, end.max(start))
}

fn mask_ranges(text: &str, ranges: &[Range<usize>]) -> String {
    let mut masked = text.to_owned();
    for range in ranges {
        masked.replace_range(range.clone(), &"x".repeat(range.len()));
    }
    masked
}

fn add(out: &mut Vec<Span>, range: Range<usize>, kind: SpanKind) {
    if !range.is_empty() {
        out.push(Span { range, kind });
    }
}

fn syntax(out: &mut Vec<Span>, range: Range<usize>) {
    add(out, range, SpanKind::Syntax);
}

fn reference(text: &str, span: Range<usize>, out: &mut Vec<Span>) {
    let Some(close) = text[span.clone()].find("]:") else {
        return;
    };
    let end = span.start + close + 2;
    add(out, span.start..end, SpanKind::RefLabel);
    add(out, end..span.end, SpanKind::RefUrl);
}

fn decorate(text: &str, event: &Event<'_>, range: Range<usize>, out: &mut Vec<Span>) {
    match event {
        Event::Start(Tag::Heading { level, .. }) => heading(text, range, *level, out),
        Event::Start(Tag::BlockQuote(_)) => blockquote(text, range, out),
        Event::Start(Tag::Item) => list_marker(text, range, out),
        Event::TaskListMarker(checked) => task_marker(text, range, *checked, out),
        Event::Rule => syntax(out, range),
        Event::Start(Tag::Emphasis) => delimited(text, range, 1, SpanKind::Emphasis, out),
        Event::Start(Tag::Strong) => delimited(text, range, 2, SpanKind::Strong, out),
        Event::Start(Tag::Strikethrough) => delimited(text, range, 2, SpanKind::Strikethrough, out),
        Event::Code(_) => inline_code(text, range, out),
        Event::Start(Tag::Link { dest_url, .. }) => link(text, range, dest_url, out),
        Event::Start(Tag::Image { .. }) => image(text, range, out),
        Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
            add(out, range, SpanKind::IndentedCode);
        }
        Event::Start(_)
        | Event::End(_)
        | Event::Text(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_)
        | Event::Html(_)
        | Event::InlineHtml(_)
        | Event::FootnoteReference(_)
        | Event::SoftBreak
        | Event::HardBreak => {}
    }
}

fn heading(text: &str, range: Range<usize>, level: HeadingLevel, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    let indent = (slice.len() - slice.trim_start_matches(' ').len()).min(3);
    let hashes = slice[indent..]
        .bytes()
        .take_while(|&byte| byte == b'#')
        .count();
    if hashes == 0 {
        return;
    }
    let prefix = indent + hashes + usize::from(slice.len() > indent + hashes);
    syntax(out, range.start..range.start + prefix);
    let text = range.start + prefix..range.start + slice.trim_end_matches(['\r', '\n']).len();
    add(out, text, SpanKind::Heading(level as u8));
}

fn blockquote(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let mut position = range.start;
    for line in text[range].split('\n') {
        if let Some(quote) = quote_prefix(line) {
            let quoted = position + quote;
            add(out, position..quoted, SpanKind::QuoteMarker);
            add(out, quoted..quoted + line.len(), SpanKind::QuoteText);
        }
        position += line.len() + 1;
    }
}

fn list_marker(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let start = text[..range.start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    if let Some(prefix) = line_prefix(&text[start..line_end(text, start)]) {
        let marker = start + prefix.marker.start..start + prefix.marker.end;
        add(out, marker, SpanKind::ListMarker);
    }
}

fn task_marker(text: &str, range: Range<usize>, checked: bool, out: &mut Vec<Span>) {
    add(out, range.clone(), SpanKind::TaskMarker { checked });
    if checked {
        let end = line_end(text, range.end);
        add(out, range.end..end, SpanKind::TaskDone);
    }
}

fn delimited(text: &str, range: Range<usize>, max: usize, kind: SpanKind, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    let marker = slice.as_bytes().first().copied().unwrap_or(0);
    if !matches!(marker, b'*' | b'_' | b'~') {
        return;
    }
    let (open, close) = runs(slice.as_bytes(), marker);
    let (open, close) = (open.min(max), close.min(max));
    if open == 0 || slice.len() <= open + close {
        return;
    }
    syntax(out, range.start..range.start + open);
    add(out, range.start + open..range.end - close, kind);
    syntax(out, range.end - close..range.end);
}

fn runs(bytes: &[u8], marker: u8) -> (usize, usize) {
    (
        bytes.iter().take_while(|&&byte| byte == marker).count(),
        bytes
            .iter()
            .rev()
            .take_while(|&&byte| byte == marker)
            .count(),
    )
}

fn inline_code(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    let (open, close) = runs(slice.as_bytes(), b'`');
    add(out, range.clone(), SpanKind::InlineCode);
    if open == 0 || close == 0 || slice.len() <= open + close {
        return;
    }
    syntax(out, range.start..range.start + open);
    syntax(out, range.end - close..range.end);
}

fn link(text: &str, range: Range<usize>, dest_url: &str, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    let is_file = dest_url.starts_with("file://");
    let prefix = usize::from(slice.starts_with('['));
    if is_file && prefix > 0 {
        add(out, range.clone(), SpanKind::FileLinkPill);
    }
    let kind = SpanKind::LinkLabel {
        is_file,
        bare: prefix == 0,
    };
    let Some(close) = slice.rfind("](").or_else(|| slice.find(']')) else {
        add(out, range, kind);
        return;
    };
    syntax(out, range.start..range.start + prefix);
    add(out, range.start + prefix..range.start + close, kind);
    syntax(out, range.start + close..range.end);
}

fn image(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    add(out, range.clone(), SpanKind::ImageChip);
    let slice = &text[range.clone()];
    let Some(close) = slice.rfind("](").or_else(|| slice.find(']')) else {
        add(out, range, SpanKind::ImageAlt);
        return;
    };
    syntax(out, range.start..range.start + 2);
    add(
        out,
        range.start + 2..range.start + close,
        SpanKind::ImageAlt,
    );
    add(out, range.start + close..range.end, SpanKind::ImageSyntax);
}

fn fence_spans(fence: &Fence, text: &str, out: &mut Vec<Span>) {
    let opening = &text[fence.opening.clone()];
    let run = opening
        .bytes()
        .take_while(|&byte| matches!(byte, b'`' | b'~'))
        .count();
    let rest = &opening[run..];
    let label = rest.trim_start();
    let label_start = fence.opening.start + run + rest.len() - label.len();
    let label_end = label_start + label.split_whitespace().next().map_or(0, str::len);
    syntax(out, fence.opening.start..label_start);
    syntax(out, label_end..fence.opening.end);
    syntax(out, fence.closing.clone());
    add(out, label_start..label_end, SpanKind::FenceInfo);
    add(out, fence.body.clone(), SpanKind::FenceBody);
}

impl Fence {
    fn new(text: &str, block: Range<usize>, info: String) -> Self {
        let line_start = text[..block.start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let opening_end = line_end(text, block.start);
        let opening = &text[block.start..opening_end];
        let marker = opening.as_bytes().first().copied().unwrap_or(b'`');
        let open_len = opening.bytes().take_while(|&byte| byte == marker).count();
        let body_start = (opening_end + 1).min(block.end);
        let last_start = line_bounds(text, block.end.saturating_sub(1)).0;
        let closing = (last_start > opening_end)
            .then(|| closing_fence_offset(&text[last_start..block.end], marker, open_len))
            .flatten()
            .map(|offset| last_start + offset);
        Self {
            editable: block.start
                ..closing.map_or_else(
                    || block.end + usize::from(block.end == text.len()),
                    |_| last_start,
                ),
            opening: block.start..opening_end,
            body: body_start..closing.map_or(block.end, |_| last_start),
            closing: closing.map_or(block.end..block.end, |start| start..block.end),
            info,
            prefix: text[line_start..block.start]
                .chars()
                .map(|ch| if matches!(ch, '>' | '\t') { ch } else { ' ' })
                .collect(),
        }
    }
}

fn closing_fence_offset(line: &str, marker: u8, open_len: usize) -> Option<usize> {
    let trimmed = line.trim_end_matches([' ', '\t', '\r']);
    let quote = quote_prefix(trimmed).unwrap_or(0);
    let after_quote = &trimmed.as_bytes()[quote..];
    let spaces = after_quote
        .iter()
        .take(3)
        .take_while(|&&byte| byte == b' ')
        .count();
    let fence = after_quote.get(spaces..)?;
    (fence.len() >= open_len && fence.iter().all(|&byte| byte == marker)).then_some(quote + spaces)
}

struct Prefix {
    marker: Range<usize>,
    content: usize,
    next: String,
}

fn line_prefix(line: &str) -> Option<Prefix> {
    let quote = quote_prefix(line).unwrap_or(0);
    let marker_start = quote
        + line[quote..]
            .bytes()
            .take_while(|&byte| matches!(byte, b' ' | b'\t'))
            .count();
    let plain = || Prefix {
        marker: 0..0,
        content: quote,
        next: line[..quote].to_owned(),
    };
    let Some((token, _)) = line[marker_start..].split_once([' ', '\t']) else {
        return (quote > 0).then(plain);
    };
    let (marker_len, number) = match token {
        "-" | "*" | "+" => (1, None),
        token => {
            let Some(number) = token.strip_suffix(['.', ')']) else {
                return (quote > 0).then(plain);
            };
            let Ok(number) = number.parse::<u64>() else {
                return (quote > 0).then(plain);
            };
            (token.len(), Some(number))
        }
    };
    let marker_end = marker_start + marker_len;
    let marker = &line[marker_start..marker_end];
    let content = marker_end + 1;
    let task = matches!(
        &line.as_bytes()[content..],
        [b'[', b' ' | b'x' | b'X', b']', b' ' | b'\t', ..]
    )
    .then_some(4);
    let indent = &line[..marker_start];
    let next = match (task, number) {
        (Some(_), _) => format!("{indent}{marker} [ ] "),
        (None, Some(number)) => format!(
            "{indent}{}{} ",
            number.saturating_add(1),
            &marker[marker.len() - 1..]
        ),
        (None, None) => format!("{indent}{marker} "),
    };
    Some(Prefix {
        marker: marker_start..marker_end,
        content: content + task.unwrap_or(0),
        next,
    })
}
fn outdent(line: &str) -> usize {
    if line.starts_with('\t') {
        1
    } else {
        (line.len() - line.trim_start_matches(' ').len()).min(2)
    }
}

fn line_end(text: &str, start: usize) -> usize {
    text[start..]
        .find('\n')
        .map_or(text.len(), |offset| start + offset)
}

fn line_bounds(text: &str, caret: usize) -> (usize, usize) {
    let caret = text.floor_char_boundary(caret.min(text.len()));
    let start = text[..caret].rfind('\n').map_or(0, |newline| newline + 1);
    (start, line_end(text, caret))
}

fn line_indent(line: &str) -> &str {
    let quote = quote_prefix(line).unwrap_or(0);
    let rest = &line[quote..];
    &line[..quote + rest.len() - rest.trim_start_matches([' ', '\t']).len()]
}

fn quote_prefix(line: &str) -> Option<usize> {
    let mut index = 0;
    let mut quoted = false;
    while let Some(rest) = line.get(index..) {
        let spaces = rest
            .bytes()
            .take(3)
            .take_while(|&byte| byte == b' ')
            .count();
        if rest.as_bytes().get(spaces) != Some(&b'>') {
            break;
        }
        quoted = true;
        index += spaces + 1 + usize::from(rest.as_bytes().get(spaces + 1) == Some(&b' '));
    }
    quoted.then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_and_masks_are_opaque() {
        let text = "use `@types/node`, `$HOME`, and\n```\n$x\n```";
        let outline = Outline::parse(text, &[]);
        for needle in ["@types", "$HOME", "$x"] {
            assert!(outline.in_code(text, text.find(needle).expect("snippet")));
        }
        assert!(!outline.in_code(text, 1));
        let pill = "@src/foo_bar_baz.rs";
        assert!(
            !Outline::parse(pill, std::slice::from_ref(&(0..pill.len())))
                .spans()
                .iter()
                .any(|span| span.kind == SpanKind::Emphasis)
        );
    }

    #[test]
    fn editing_follows_structure() {
        for (text, next) in [("1. first", "\n2. "), ("> first", "\n> ")] {
            let outline = Outline::parse(text, &[]);
            let edit = outline.enter_edit(text, text.len()..text.len(), EnterMode::Newline);
            assert_eq!(edit.expect("continuation").text, next);
        }
        let fence = "```rs\n  let x = 1;";
        let outline = Outline::parse(fence, &[]);
        let edit = outline
            .enter_edit(fence, fence.len()..fence.len(), EnterMode::Plain)
            .expect("fence line");
        assert_eq!(edit.text, "\n  ");
        assert_eq!(edit.selection, fence.len() + 3..fence.len() + 3);
        assert!(matches!(
            outline.tab_edit(fence, fence.len()..fence.len(), IndentDirection::Indent),
            TabOutcome::Replace(TextReplacement { ref text, .. }) if text == "  "
        ));
        let indented = "    - item";
        let outline = Outline::parse(indented, &[]);
        assert!(matches!(
            outline.tab_edit(indented, indented.len()..indented.len(), IndentDirection::Outdent),
            TabOutcome::Replace(TextReplacement { ref range, .. }) if *range == (0..2)
        ));
        let edit = toggle_wrap("hello **world**", 8..13, "**").expect("unwrap");
        assert_eq!((edit.range, edit.text.as_str()), (6..15, "world"));
    }
}
