//! Markdown decorations and keyboard edits for live prompt composers. Desktop
//! and TUI apply the [`TextReplacement`] edits returned by [`Outline`] and the
//! wrap helpers.

use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Semantic Markdown highlight span over byte offsets of the source draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Byte range in the source text.
    pub range: Range<usize>,
    /// Semantic role of the span.
    pub kind: SpanKind,
}

/// Visual role of a [`Span`] inside a Markdown draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    /// Dimmed Markdown punctuation (`# `, `*`, `**`, `~~`, `` ` ``, `[`
    /// `](url)`, code fence delimiters, horizontal rules).
    Syntax,
    /// Heading body text (`level` in `1..=6`).
    Heading(u8),
    /// Blockquote `>` marker.
    QuoteMarker,
    /// Blockquote content after `>`.
    QuoteText,
    /// List bullet or ordinal marker (`-`, `*`, `+`, `1.`).
    ListMarker,
    /// Task list checkbox (`[ ]` or `[x]`).
    TaskMarker { checked: bool },
    /// Checked task list item body.
    TaskDone,
    /// `*emphasis*` / `_emphasis_` inner text.
    Emphasis,
    /// `**strong**` / `__strong__` inner text.
    Strong,
    /// `~~strikethrough~~` inner text.
    Strikethrough,
    /// Inline `` `code` `` span (including delimiters; backticks also receive
    /// a subsequent [`SpanKind::Syntax`] span).
    InlineCode,
    /// Link text (`[label](url)` or bare autolink).
    LinkLabel { is_file: bool, bare: bool },
    /// Background pill behind a bracketed `file://` link.
    FileLinkPill,
    /// Background chip behind an image (`![alt](url)`).
    ImageChip,
    /// Alt text of an image.
    ImageAlt,
    /// Trailing `](url)` syntax of an image.
    ImageSyntax,
    /// Reference definition label (`[id]:`).
    RefLabel,
    /// Reference definition URL/title tail.
    RefUrl,
    /// Indented code block body.
    IndentedCode,
    /// Opening/closing code fence delimiters (rendered monospace + dimmed).
    FenceSyntax,
    /// Language identifier on an opening code fence (e.g. `rust` in ````
    /// ```rust ````).
    FenceInfo,
    /// Body of a fenced code block (excluding opening and closing fence lines).
    FenceBody,
}

/// A parsed fenced code block within a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fence {
    /// Byte range where Enter/Tab behave as code-block editing. It starts at
    /// the beginning of the physical opening line and ends before the closing
    /// fence line; an unclosed fence at EOF includes the caret after its last
    /// byte.
    pub editable: Range<usize>,
    /// Opening fence line slice starting at the fence marker.
    pub opening: Range<usize>,
    /// Body byte range inside the fence.
    pub body: Range<usize>,
    /// Closing fence marker range (empty when unclosed).
    pub closing: Range<usize>,
    /// Info string following the opening fence marker (e.g. `"rust"`).
    pub info: String,
    /// Leading blockquote/indentation prefix copied onto new lines.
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
    code: Vec<Range<usize>>,
    continuations: BTreeMap<usize, Continuation>,
}

impl Outline {
    /// Parses `text`; `masked_ranges` are pills or mentions. Invalid ranges
    /// are ignored, as the previous implementation did.
    #[must_use]
    pub fn parse(text: &str, masked_ranges: &[Range<usize>]) -> Self {
        let mut out = Self::default();
        let masks = masks(text, masked_ranges);
        let masked = mask_ranges(text, &masks);
        let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let parser = Parser::new_ext(masked.as_ref(), options);
        for (_, definition) in parser.reference_definitions().iter() {
            out.reference(&masked, definition.span.clone());
        }
        let mut block = None;
        let mut body_end = 0;
        for (event, range) in parser.into_offset_iter() {
            if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = &event {
                block = Some((range.start, info.to_string()));
                continue;
            }
            if matches!(&event, Event::End(TagEnd::CodeBlock))
                && let Some((start, info)) = block.take()
            {
                let (fence, opening) = Fence::new(&masked, start..range.end, body_end, info);
                out.fence_spans(&fence, &opening);
                out.fences.push(fence);
                body_end = 0;
                continue;
            }
            if block.is_some() && matches!(&event, Event::Text(_)) {
                body_end = range.end;
            }
            if matches!(&event, Event::Code(_)) {
                out.code.push(range.clone());
            }
            if matches!(&event, Event::Start(Tag::BlockQuote(_))) {
                out.quote_continuations(&masked, range.clone());
            }
            if matches!(&event, Event::Start(Tag::Item)) {
                out.line_continuation(&masked, range.start);
            }
            if overlaps_mask(&masks, range.start, range.end) && is_inline_event(&event) {
                continue;
            }
            out.decorate(&masked, &event, range);
        }
        debug_assert!(
            out.spans.iter().all(|span| {
                text.is_char_boundary(span.range.start) && text.is_char_boundary(span.range.end)
            }),
            "markdown spans must sit on source character boundaries"
        );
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
        self.fence_at(caret).is_some()
    }

    fn fence_at(&self, caret: usize) -> Option<&Fence> {
        let index = self
            .fences
            .partition_point(|fence| fence.editable.end <= caret);
        self.fences
            .get(index)
            .filter(|fence| fence.editable.contains(&caret))
    }

    /// Whether `caret` sits inside code: a fence, closed code span, or an
    /// unmatched backtick on its line (still being typed, so completion is
    /// off).
    #[must_use]
    pub fn in_code(&self, text: &str, caret: usize) -> bool {
        if self.in_fence(caret) || self.in_inline_code(caret) {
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
                    && !self.code.iter().any(|span| span.contains(&tick))
            })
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
        if let Some(fence) = self.fence_at(end) {
            let (line_start, line_end) = line_bounds(text, end);
            let indent = line_indent(&text[line_start..line_end]);
            let indent = if indent.len() >= fence.prefix.len() {
                indent
            } else {
                &fence.prefix
            };
            return Some(TextReplacement::replace(
                start..end,
                format!("\n{indent}"),
                start,
            ));
        }
        if mode != EnterMode::Newline || start != end {
            return None;
        }
        let (line_start, line_end) = line_bounds(text, end);
        let continuation = self.continuations.get(&line_start)?;
        let content_start = line_start + continuation.prefix_len;
        if end < content_start {
            return None;
        }
        if text[content_start..line_end].trim().is_empty() {
            return Some(TextReplacement::replace(
                line_start..line_end,
                String::new(),
                line_start,
            ));
        }
        Some(TextReplacement::replace(
            end..end,
            format!("\n{}", continuation.next),
            end,
        ))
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
        let is_list = self
            .continuations
            .get(&line_start)
            .is_some_and(|continuation| continuation.list);
        if !in_fence && !is_list {
            return TabOutcome::Unhandled;
        }
        if in_fence && direction == IndentDirection::Indent && start == end {
            return TabOutcome::Replace(TextReplacement::replace(end..end, "  ".to_owned(), end));
        }
        if direction == IndentDirection::Outdent {
            let removable = outdent(line);
            if removable == 0 {
                return TabOutcome::Consumed;
            }
            let focus = end.saturating_sub(removable).max(line_start);
            return TabOutcome::Replace(TextReplacement::new(
                line_start..line_start + removable,
                String::new(),
                focus..focus,
            ));
        }
        TabOutcome::Replace(TextReplacement::replace(
            line_start..line_start,
            "  ".to_owned(),
            end,
        ))
    }

    fn in_inline_code(&self, caret: usize) -> bool {
        self.code
            .iter()
            .any(|span| span.start < caret && caret < span.end)
    }

    fn quote_continuations(&mut self, text: &str, range: Range<usize>) {
        let (mut offset, _) = line_bounds(text, range.start);
        for line in text[offset..range.end].split('\n') {
            if let Some(continuation) = Continuation::from_line(line) {
                self.continuations.insert(offset, continuation);
            }
            offset += line.len() + 1;
        }
    }

    fn line_continuation(&mut self, text: &str, at: usize) {
        let (start, end) = line_bounds(text, at);
        if let Some(continuation) = Continuation::from_line(&text[start..end]) {
            self.continuations.insert(start, continuation);
        }
    }

    fn push_span(&mut self, range: Range<usize>, kind: SpanKind) {
        if !range.is_empty() {
            self.spans.push(Span { range, kind });
        }
    }

    fn push_syntax(&mut self, range: Range<usize>) {
        self.push_span(range, SpanKind::Syntax);
    }

    fn reference(&mut self, text: &str, span: Range<usize>) {
        let Some(close) = text[span.clone()].find("]:") else {
            return;
        };
        let end = span.start + close + 2;
        self.push_span(span.start..end, SpanKind::RefLabel);
        self.push_span(end..span.end, SpanKind::RefUrl);
    }

    fn decorate(&mut self, text: &str, event: &Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => self.heading(text, range, *level),
            Event::Start(Tag::BlockQuote(_)) => self.blockquote(text, range),
            Event::Start(Tag::Item) => self.list_marker(text, range),
            Event::TaskListMarker(checked) => self.task_marker(text, range, *checked),
            Event::Rule => self.push_syntax(range),
            Event::Start(Tag::Emphasis) => {
                self.delimited(text, range, 1, SpanKind::Emphasis);
            }
            Event::Start(Tag::Strong) => self.delimited(text, range, 2, SpanKind::Strong),
            Event::Start(Tag::Strikethrough) => {
                self.delimited(text, range, 2, SpanKind::Strikethrough);
            }
            Event::Code(_) => self.inline_code(text, range),
            Event::Start(Tag::Link { dest_url, .. }) => self.link(text, range, dest_url),
            Event::Start(Tag::Image { .. }) => self.image(text, range),
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
                self.push_span(range, SpanKind::IndentedCode);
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

    fn heading(&mut self, text: &str, range: Range<usize>, level: HeadingLevel) {
        let slice = &text[range.clone()];
        let indent = (slice.len() - slice.trim_start_matches(' ').len()).min(3);
        let hashes = slice[indent..]
            .bytes()
            .take_while(|&byte| byte == b'#')
            .count();
        if hashes == 0 {
            return;
        }
        let prefix = indent
            + hashes
            + usize::from(matches!(
                slice.as_bytes().get(indent + hashes),
                Some(b' ' | b'\t')
            ));
        self.push_syntax(range.start..range.start + prefix);
        let text = range.start + prefix..range.start + slice.trim_end_matches(['\r', '\n']).len();
        self.push_span(text, SpanKind::Heading(level as u8));
    }

    fn blockquote(&mut self, text: &str, range: Range<usize>) {
        let mut position = range.start;
        for raw in text[range.clone()].split('\n') {
            let line_start = position;
            let line_end = line_start + raw.len();
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if let Some(quote) = quote_prefix(line) {
                for (offset, _) in line[..quote].match_indices('>') {
                    self.push_span(
                        line_start + offset..line_start + offset + 1,
                        SpanKind::QuoteMarker,
                    );
                }
                self.push_span(
                    line_start + quote..line_start + line.len(),
                    SpanKind::QuoteText,
                );
            }
            position = (line_end + 1).min(range.end);
        }
    }

    fn list_marker(&mut self, text: &str, range: Range<usize>) {
        let line_start = text[..range.start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let line_end = line_end(text, line_start);
        let parser_start = range.start.clamp(line_start, line_end);
        let marker = list_marker_at(&text[line_start..line_end], line_start).or_else(|| {
            if parser_start == line_start {
                return None;
            }
            list_marker_at(&text[parser_start..line_end], parser_start)
        });
        if let Some(marker) = marker {
            self.push_span(marker, SpanKind::ListMarker);
        }
    }

    fn task_marker(&mut self, text: &str, range: Range<usize>, checked: bool) {
        self.push_span(range.clone(), SpanKind::TaskMarker { checked });
        if checked {
            let end = line_end(text, range.end);
            let body_start = range.end
                + text[range.end..end]
                    .bytes()
                    .take_while(|&byte| matches!(byte, b' ' | b'\t'))
                    .count();
            let body_end = text[body_start..end].trim_end_matches('\r').len() + body_start;
            self.push_span(body_start..body_end, SpanKind::TaskDone);
        }
    }

    fn delimited(&mut self, text: &str, range: Range<usize>, max: usize, kind: SpanKind) {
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
        self.push_syntax(range.start..range.start + open);
        self.push_span(range.start + open..range.end - close, kind);
        self.push_syntax(range.end - close..range.end);
    }

    fn inline_code(&mut self, text: &str, range: Range<usize>) {
        let slice = &text[range.clone()];
        let (open, close) = runs(slice.as_bytes(), b'`');
        self.push_span(range.clone(), SpanKind::InlineCode);
        if open == 0 || close == 0 || slice.len() <= open + close {
            return;
        }
        self.push_syntax(range.start..range.start + open);
        self.push_syntax(range.end - close..range.end);
    }

    fn link(&mut self, text: &str, range: Range<usize>, dest_url: &str) {
        let slice = &text[range.clone()];
        let is_file = dest_url.starts_with("file://");
        let kind = SpanKind::LinkLabel {
            is_file,
            bare: false,
        };
        if slice.starts_with('[')
            && let Some(close) = find_closing_bracket(slice)
        {
            let label_start = range.start + 1;
            let label_end = range.start + close;
            if is_file {
                self.push_span(range.clone(), SpanKind::FileLinkPill);
            }
            self.push_syntax(range.start..label_start);
            self.push_span(label_start..label_end, kind);
            self.push_syntax(label_end..range.end);
            return;
        }
        self.push_span(
            range,
            SpanKind::LinkLabel {
                is_file,
                bare: true,
            },
        );
    }

    fn image(&mut self, text: &str, range: Range<usize>) {
        self.push_span(range.clone(), SpanKind::ImageChip);
        let slice = &text[range.clone()];
        if slice.starts_with("![")
            && let Some(close) = find_closing_bracket(&slice[1..])
        {
            let close_pos = close + 1;
            let alt_start = range.start + 2;
            let alt_end = range.start + close_pos;
            self.push_syntax(range.start..alt_start);
            self.push_span(alt_start..alt_end, SpanKind::ImageAlt);
            self.push_span(alt_end..range.end, SpanKind::ImageSyntax);
        } else {
            self.push_span(range, SpanKind::ImageAlt);
        }
    }

    fn fence_spans(&mut self, fence: &Fence, opening: &FenceOpening) {
        for range in [
            fence.opening.start..opening.info_start,
            opening.info_end..fence.opening.end,
            fence.closing.clone(),
        ] {
            self.push_span(range, SpanKind::FenceSyntax);
        }
        self.push_span(opening.info_start..opening.info_end, SpanKind::FenceInfo);
        self.push_span(fence.body.clone(), SpanKind::FenceBody);
    }
}

/// Wraps `selection` in `delim`, keeping the inner text selected.
#[must_use]
pub fn wrap_selection(text: &str, selection: Range<usize>, delim: &str) -> Option<TextReplacement> {
    let (start, end) = clamp_selection(text, selection);
    let selected = text.get(start..end)?;
    let width = delim.len();
    Some(TextReplacement::new(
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
        return Some(TextReplacement::new(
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
        let inner_start = start - width;
        let selection = inner_start..inner_start + inner.len();
        return Some(TextReplacement::new(
            inner_start..end + width,
            inner,
            selection,
        ));
    }
    if let Some(inner) = text
        .get(start..end)?
        .strip_prefix(delim)
        .and_then(|selected| selected.strip_suffix(delim))
    {
        return Some(TextReplacement::new(
            start..end,
            inner.to_owned(),
            start..start + inner.len(),
        ));
    }
    wrap_selection(text, start..end, delim)
}

impl TextReplacement {
    /// A self-contained edit and the resulting selection.
    const fn new(range: Range<usize>, text: String, selection: Range<usize>) -> Self {
        Self {
            range,
            text,
            selection,
        }
    }

    /// An edit that places the caret after the replacement text.
    const fn replace(range: Range<usize>, text: String, focus: usize) -> Self {
        let caret = focus + text.len();
        Self::new(range, text, caret..caret)
    }
}

fn clamp_selection(text: &str, selection: Range<usize>) -> (usize, usize) {
    let start = text.floor_char_boundary(selection.start.min(selection.end).min(text.len()));
    let end = text.floor_char_boundary(selection.start.max(selection.end).min(text.len()));
    (start, end.max(start))
}

fn masks(text: &str, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut masks = Vec::new();
    for range in ranges {
        if !range.is_empty() && text.get(range.clone()).is_some() {
            masks.push(range.clone());
        }
    }
    masks.sort_by_key(|range| range.start);
    masks
}

fn mask_ranges<'a>(text: &'a str, masks: &[Range<usize>]) -> Cow<'a, str> {
    if masks.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut masked = text.to_owned();
    let mut replacement = String::new();
    for range in masks {
        replacement.clear();
        replacement.extend(text[range.clone()].bytes().map(|byte| {
            if matches!(byte, b'\n' | b'\r') {
                char::from(byte)
            } else {
                'x'
            }
        }));
        masked.replace_range(range.clone(), &replacement);
    }
    Cow::Owned(masked)
}

fn overlaps_mask(masks: &[Range<usize>], start: usize, end: usize) -> bool {
    let index = masks.partition_point(|mask| mask.end <= start);
    masks.get(index).is_some_and(|mask| mask.start < end)
}

const fn is_inline_event(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. }
        ) | Event::Code(_)
    )
}

#[derive(Debug, Clone)]
struct Continuation {
    list: bool,
    prefix_len: usize,
    next: String,
}

impl Continuation {
    fn from_line(line: &str) -> Option<Self> {
        if let Some(quote) = quote_prefix(line) {
            let after = &line[quote..];
            if let Some(list) = ListPrefix::parse(after) {
                let (extra, list_next) = list.continuation(after);
                let mut next = line[..quote].to_owned();
                next.push_str(&list_next);
                return Some(Self {
                    list: true,
                    prefix_len: quote + extra,
                    next,
                });
            }
            return Some(Self {
                list: false,
                prefix_len: quote,
                next: line[..quote].to_owned(),
            });
        }
        let list = ListPrefix::parse(line)?;
        let (prefix_len, next) = list.continuation(line);
        Some(Self {
            list: true,
            prefix_len,
            next,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct ListPrefix {
    marker_start: usize,
    marker_end: usize,
    content_start: usize,
    number: Option<u64>,
}

impl ListPrefix {
    fn parse(line: &str) -> Option<Self> {
        let bytes = line.as_bytes();
        let marker_start = bytes
            .iter()
            .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
            .count();
        let rest = bytes.get(marker_start..)?;
        if rest.len() >= 2
            && matches!(rest[0], b'-' | b'*' | b'+')
            && matches!(rest[1], b' ' | b'\t')
        {
            return Some(Self {
                marker_start,
                marker_end: marker_start + 1,
                content_start: marker_start + 2,
                number: None,
            });
        }
        let digits = rest
            .iter()
            .take(9)
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits > 0
            && rest.len() >= digits + 2
            && matches!(rest[digits], b'.' | b')')
            && matches!(rest[digits + 1], b' ' | b'\t')
        {
            let number = rest[..digits].iter().fold(0_u64, |number, &digit| {
                number * 10 + u64::from(digit - b'0')
            });
            return Some(Self {
                marker_start,
                marker_end: marker_start + digits + 1,
                content_start: marker_start + digits + 2,
                number: Some(number),
            });
        }
        None
    }

    fn continuation(self, line: &str) -> (usize, String) {
        let indent = &line[..self.marker_start];
        let marker = &line[self.marker_start..self.marker_end];
        if task_box(&line[self.content_start..]) {
            return (self.content_start + 4, format!("{indent}{marker} [ ] "));
        }
        if let Some(number) = self.number {
            let delimiter = char::from(line.as_bytes()[self.marker_end - 1]);
            return (
                self.content_start,
                format!("{indent}{}{delimiter} ", number.saturating_add(1)),
            );
        }
        (self.content_start, format!("{indent}{marker} "))
    }
}

const fn task_box(text: &str) -> bool {
    matches!(
        text.as_bytes(),
        [b'[', b' ' | b'x' | b'X', b']', b' ' | b'\t', ..]
    )
}

fn list_marker_at(line: &str, line_start: usize) -> Option<Range<usize>> {
    let quote = quote_prefix(line).unwrap_or(0);
    let list = ListPrefix::parse(&line[quote..])?;
    Some(line_start + quote + list.marker_start..line_start + quote + list.marker_end)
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

const fn find_closing_bracket(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut index = 1;
    let mut depth = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'[' => {
                depth += 1;
                index += 1;
            }
            b']' if depth == 0 => return Some(index),
            b']' => {
                depth -= 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// The parsed syntax of a fence opening line.
#[derive(Debug, Clone, Copy)]
struct FenceOpening {
    marker: u8,
    run: usize,
    info_start: usize,
    info_end: usize,
}

impl FenceOpening {
    fn parse(text: &str, opening: Range<usize>) -> Self {
        let line = &text[opening.clone()];
        let indent = line
            .bytes()
            .take(3)
            .take_while(|&byte| byte == b' ')
            .count();
        let delimiter = &line[indent..];
        let marker = delimiter.as_bytes().first().copied().unwrap_or(b'`');
        let run = delimiter.bytes().take_while(|&byte| byte == marker).count();
        let label = delimiter[run..].trim_start();
        let info_start = opening.end - label.len();
        let info_end = info_start + label.split_whitespace().next().map_or(0, str::len);
        Self {
            marker,
            run,
            info_start,
            info_end,
        }
    }
}

/// A closing fence line found by [`Fence::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct FenceClosing {
    line_start: usize,
    range: Range<usize>,
}

impl Fence {
    fn new(text: &str, block: Range<usize>, body_end: usize, info: String) -> (Self, FenceOpening) {
        let (line_start, opening_end) = line_bounds(text, block.start);
        let opening_range = block.start..opening_end.min(block.end);
        let opening = FenceOpening::parse(text, opening_range.clone());
        let body_start = (opening_end + 1).min(block.end);
        let trimmed_end = text[..block.end].trim_end_matches(['\r', '\n']).len();
        let (closing_line, closing_end) =
            line_bounds(text, trimmed_end.saturating_sub(1).max(block.start));
        let closing = if closing_line > opening_end && body_end <= closing_line {
            let line = &text[closing_line..closing_end.min(block.end)];
            closing_fence_offset(line, opening.marker, opening.run.max(3)).map(|offset| {
                FenceClosing {
                    line_start: closing_line,
                    range: closing_line + offset..block.end,
                }
            })
        } else {
            None
        };
        let (editable_end, body, closing_range) = match closing {
            Some(closing) => (
                closing.line_start,
                body_start..closing.line_start,
                closing.range,
            ),
            None => (
                unclosed_fence_end(block.end, text.len()),
                body_start..block.end,
                block.end..block.end,
            ),
        };
        let fence = Self {
            editable: line_start..editable_end,
            opening: opening_range,
            body,
            closing: closing_range,
            info,
            prefix: text[line_start..block.start]
                .chars()
                .map(|ch| if matches!(ch, '>' | '\t') { ch } else { ' ' })
                .collect(),
        };
        (fence, opening)
    }
}

/// End of an unclosed fence's editable range, including the caret at EOF.
///
/// Ranges are half-open. When an unclosed fence runs to the end of the draft,
/// extend past its last byte so `caret == text.len()` still counts as inside.
const fn unclosed_fence_end(block_end: usize, text_len: usize) -> usize {
    if block_end == text_len {
        block_end + 1
    } else {
        block_end
    }
}

fn closing_fence_offset(line: &str, marker: u8, open_run: usize) -> Option<usize> {
    let trimmed = line.trim_end_matches([' ', '\t', '\r']);
    let quote = quote_prefix(trimmed).unwrap_or(0);
    let after_quote = &trimmed.as_bytes()[quote..];
    let spaces = after_quote
        .iter()
        .take(3)
        .take_while(|&&byte| byte == b' ')
        .count();
    let fence = after_quote.get(spaces..)?;
    (fence.len() >= open_run && fence.iter().all(|&byte| byte == marker)).then_some(quote + spaces)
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

    fn assert_boundaries(text: &str, outline: &Outline) {
        for span in outline.spans() {
            assert!(
                text.is_char_boundary(span.range.start) && text.is_char_boundary(span.range.end),
                "span {:?} splits a character in {text:?}",
                span.range
            );
        }
    }

    #[test]
    fn editing_matches_parser_structure() {
        for (text, next) in [("1. first", "\n2. "), ("> first", "\n> ")] {
            let outline = Outline::parse(text, &[]);
            let edit = outline.enter_edit(text, text.len()..text.len(), EnterMode::Newline);
            assert_eq!(edit.expect("continuation").text, next, "{text:?}");
        }
        for text in ["```\n> ```", "  ```\ncode", "> ```\n> code"] {
            let outline = Outline::parse(text, &[]);
            assert!(
                outline.in_fence(0),
                "caret before the opener must stay editable in {text:?}"
            );
            assert!(
                outline.enter_edit(text, 0..0, EnterMode::Plain).is_some(),
                "plain Enter must not submit before {text:?}"
            );
        }
        let fence = "```rs\n  let x = 1;";
        let outline = Outline::parse(fence, &[]);
        let edit = outline
            .enter_edit(fence, fence.len()..fence.len(), EnterMode::Plain)
            .expect("fence line");
        assert_eq!(edit.text, "\n  ");
        assert_eq!(edit.selection, fence.len() + 3..fence.len() + 3);
        let fence = "```rust\nbody\n```";
        let outline = Outline::parse(fence, &[]);
        let parsed = &outline.fences()[0];
        assert_eq!(parsed.editable, 0..13);
        assert_eq!(parsed.opening, 0..7);
        assert_eq!(parsed.body, 8..13);
        assert_eq!(parsed.closing, 13..16);

        let continuation = [
            ("9) item", "\n10) "),
            ("  - item", "\n  - "),
            ("- [ ] task", "\n- [ ] "),
        ];
        for (text, next) in continuation {
            let outline = Outline::parse(text, &[]);
            let edit = outline.enter_edit(text, text.len()..text.len(), EnterMode::Newline);
            assert_eq!(edit.expect("continuation").text, next, "{text:?}");
        }
        for text in ["+1. item", "    - item", "1234567890. item", "  - [x] "] {
            let outline = Outline::parse(text, &[]);
            assert!(
                outline.enter_edit(text, 4..4, EnterMode::Newline).is_none(),
                "unexpected continuation for {text:?}"
            );
        }
        let nested = "  - item";
        let outline = Outline::parse(nested, &[]);
        assert!(matches!(
            outline.tab_edit(nested, nested.len()..nested.len(), IndentDirection::Outdent),
            TabOutcome::Replace(TextReplacement { ref range, .. }) if *range == (0..2)
        ));
    }

    #[test]
    fn span_ranges_stay_in_source_bounds() {
        let text = "-   parent\n    > - child";
        let outline = Outline::parse(text, &[]);
        let markers: Vec<_> = outline
            .spans()
            .iter()
            .filter(|span| span.kind == SpanKind::ListMarker)
            .map(|span| span.range.clone())
            .collect();
        assert_eq!(
            markers,
            [0..1, 17..18],
            "nested list marker must cover the parser's item offset"
        );
        for (text, quote) in [("> a\n界🙂", 2..3), ("> a\r\n界🙂", 2..3)] {
            let outline = Outline::parse(text, &[]);
            assert_boundaries(text, &outline);
            let quote_text: Vec<_> = outline
                .spans()
                .iter()
                .filter(|span| span.kind == SpanKind::QuoteText)
                .map(|span| span.range.clone())
                .collect();
            assert_eq!(quote_text, [quote], "{text:?}");
        }
    }

    #[test]
    fn masked_spans_keep_parser_structure() {
        for (text, mask) in [
            ("@x\n# h", 0..3),
            ("@x\r\n# h", 0..4),
            ("# 界", 2..5),
            ("界", 10..20),
            ("界", 1..2),
        ] {
            let outline = Outline::parse(text, std::slice::from_ref(&mask));
            assert_boundaries(text, &outline);
            if text.contains('#') {
                assert!(
                    outline
                        .spans()
                        .iter()
                        .any(|span| matches!(span.kind, SpanKind::Heading(1))),
                    "multiline mask must preserve line boundaries in {text:?}"
                );
            }
        }
        let text = "*@foo*";
        let mask = 1..5;
        let outline = Outline::parse(text, std::slice::from_ref(&mask));
        assert!(
            !outline
                .spans()
                .iter()
                .any(|span| matches!(span.kind, SpanKind::Emphasis | SpanKind::Strong))
        );
        let text = "use `@foo`";
        let mask = 5..9;
        let outline = Outline::parse(text, std::slice::from_ref(&mask));
        assert!(outline.in_code(text, text.find("@foo").expect("masked code")));
        let text = "``x``";
        let outline = Outline::parse(text, &[]);
        assert!(!outline.in_code(text, 0));
        assert!(outline.in_code(text, 1));
        assert!(!outline.in_code(text, text.len()));
    }

    fn assert_replacement_valid(text: &str, edit: &TextReplacement) {
        assert!(edit.range.start <= edit.range.end && edit.range.end <= text.len());
        assert!(text.is_char_boundary(edit.range.start));
        assert!(text.is_char_boundary(edit.range.end));
        let mut applied = text.to_owned();
        applied.replace_range(edit.range.clone(), &edit.text);
        assert!(edit.selection.start <= edit.selection.end && edit.selection.end <= applied.len());
        assert!(applied.is_char_boundary(edit.selection.start));
        assert!(applied.is_char_boundary(edit.selection.end));
    }

    proptest::proptest! {
        #[test]
        fn outline_and_edits_stay_on_utf8_boundaries(
            text in "[a-zA-Z0-9 `~*_#>\\-\\+\\.\\[\\]\\(\\)\\r\\n\\t界🙂]{0,96}",
            masks in proptest::collection::vec((0usize..120, 0usize..120), 0..5),
            sel_start in 0usize..120,
            sel_end in 0usize..120,
        ) {
            let mask_ranges: Vec<Range<usize>> = masks
                .into_iter()
                .map(|(start, end)| start..end)
                .collect();
            let outline = Outline::parse(&text, &mask_ranges);
            assert_boundaries(&text, &outline);
            for fence in outline.fences() {
                for range in [&fence.opening, &fence.body, &fence.closing] {
                    assert!(range.start <= range.end && range.end <= text.len());
                    assert!(text.is_char_boundary(range.start));
                    assert!(text.is_char_boundary(range.end));
                }
            }
            let selection = sel_start..sel_end;
            for mode in [EnterMode::Plain, EnterMode::Newline] {
                if let Some(edit) = outline.enter_edit(&text, selection.clone(), mode) {
                    assert_replacement_valid(&text, &edit);
                }
            }
            for direction in [IndentDirection::Indent, IndentDirection::Outdent] {
                if let TabOutcome::Replace(edit) = outline.tab_edit(&text, selection.clone(), direction) {
                    assert_replacement_valid(&text, &edit);
                }
            }
            for delim in ["*", "**", "`", "~~"] {
                if let Some(edit) = toggle_wrap(&text, selection.clone(), delim) {
                    assert_replacement_valid(&text, &edit);
                }
            }
        }
    }
}
