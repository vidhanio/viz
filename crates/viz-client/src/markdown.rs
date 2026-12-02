//! Renderer-agnostic Markdown structure and keyboard ergonomics for live
//! prompt composers.
//!
//! Parses a composer draft once into semantic [`Span`] decorations, fenced code
//! block ranges, inline code spans (so completion triggers stay quiet inside
//! code), and list/blockquote line continuations. Both the desktop and TUI
//! editors map these spans onto their own styling primitives and apply the
//! [`TextReplacement`] edits returned by [`Outline::enter_edit`],
//! [`Outline::tab_edit`], [`wrap_selection`], and [`toggle_wrap`].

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
    /// Byte range where Enter/Tab behave as code-block editing.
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
    /// Plain Enter (normally submits, except inside fenced code blocks).
    Plain,
    /// Modified Enter (Shift+Enter, Alt+Enter, Ctrl+J) that inserts a newline
    /// and continues or exits lists and blockquotes.
    Newline,
}

/// Direction for [`Outline::tab_edit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndentDirection {
    /// Indent by two spaces.
    Indent,
    /// Outdent by up to two spaces or one tab.
    Outdent,
}

/// Result of [`Outline::tab_edit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabOutcome {
    /// Caret is not inside a list item or fenced code block; caller handles
    /// Tab.
    Unhandled,
    /// Caret is in a list/fence but nothing needed changing (e.g. outdent at
    /// col 0).
    Consumed,
    /// Apply the returned text replacement.
    Replace(TextReplacement),
}

/// A self-contained text edit and resulting selection range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextReplacement {
    /// Byte range in the original text to replace.
    pub range: Range<usize>,
    /// Replacement string.
    pub text: String,
    /// Resulting selection range after applying the replacement (collapsed when
    /// `start == end`).
    pub selection: Range<usize>,
}

/// Parsed Markdown structure of a live composer draft.
#[derive(Debug, Clone, Default)]
pub struct Outline {
    spans: Vec<Span>,
    fences: Vec<Fence>,
    /// Inline code spans (backticks included) in source order.
    code_spans: Vec<Range<usize>>,
    continuations: BTreeMap<usize, LineContinuation>,
}

impl Outline {
    /// Parses `text`, treating byte ranges in `masked_ranges` (such as inline
    /// reference pills or mentions) as opaque placeholder characters so
    /// underscores or punctuation inside them do not trigger inline Markdown.
    #[must_use]
    pub fn parse(text: &str, masked_ranges: &[Range<usize>]) -> Self {
        let mut out = Self::default();
        if text.is_empty() {
            return out;
        }
        let mut masks: Vec<Range<usize>> = masked_ranges
            .iter()
            .filter(|range| !range.is_empty() && text.get((*range).clone()).is_some())
            .cloned()
            .collect();
        masks.sort_by_key(|range| range.start);
        let masked = mask_ranges(text, &masks);
        let src = masked.as_ref();

        let parser = Parser::new_ext(
            src,
            Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
        );
        for (_, def) in parser.reference_definitions().iter() {
            if let Some(slice) = src.get(def.span.clone())
                && let Some(close) = slice.find("]:")
            {
                let start = def.span.start;
                let end = start + close + 2;
                out.push_span(start..end, SpanKind::RefLabel);
                if end < def.span.end {
                    out.push_span(end..def.span.end, SpanKind::RefUrl);
                }
            }
        }

        let mut fence = None;
        let mut body_end = 0;
        for (event, range) in parser.into_offset_iter() {
            if range.is_empty() || src.get(range.clone()).is_none() {
                continue;
            }
            match &event {
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                    fence = Some((range.start, info.to_string()));
                    continue;
                }
                Event::Text(_) if fence.is_some() => {
                    body_end = range.end;
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some((start, info)) = fence.take() {
                        let parsed = Fence::new(src, start..range.end, body_end, info);
                        parsed.push_spans(src, &mut out.spans);
                        out.fences.push(parsed);
                        body_end = 0;
                    }
                }
                Event::Start(Tag::BlockQuote(_)) => {
                    let (mut offset, _) = line_bounds(src, range.start);
                    for line in src[offset..range.end].split('\n') {
                        if let Some(cont) = continuation_for_line(line) {
                            out.continuations.insert(offset, cont);
                        }
                        offset += line.len() + 1;
                    }
                }
                Event::Code(_) => out.code_spans.push(range.clone()),
                Event::Start(Tag::Item) => {
                    let (start, end) = line_bounds(src, range.start);
                    if let Some(cont) = continuation_for_line(&src[start..end]) {
                        out.continuations.insert(start, cont);
                    }
                }
                _ => {}
            }
            if overlaps_mask(range.start, range.end, &masks) && is_inline_event(&event) {
                continue;
            }
            decorate_event(src, &event, range, &mut out.spans);
        }
        out
    }

    /// Semantic highlight spans in emission order (later spans layer over
    /// earlier ones, e.g. dimmed delimiters over inline code).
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

    /// Whether `caret` sits inside code: a fenced block, a closed inline code
    /// span, or after an unmatched backtick earlier on its line.
    ///
    /// `CommonMark` treats an unmatched backtick as literal text, but while the
    /// closing backtick is still untyped the user is writing code; completion
    /// there would turn `` `@types/node` `` or `` `$HOME` `` into a mention.
    #[must_use]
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

    /// Computes a Markdown-aware Enter edit: newlines with matching indent
    /// inside fenced code blocks (even for [`EnterMode::Plain`]), and
    /// list/blockquote continuation or exit for [`EnterMode::Newline`].
    #[must_use]
    pub fn enter_edit(
        &self,
        text: &str,
        selection: Range<usize>,
        mode: EnterMode,
    ) -> Option<TextReplacement> {
        let (sel_start, sel_end) = clamp_selection(text, selection);
        let caret = sel_end;
        if let Some(fence) = self.fence_at(caret) {
            let (start, end) = line_bounds(text, caret);
            let line = text.get(start..end).unwrap_or("");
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
            let next_cursor = sel_start + insertion.len();
            return Some(TextReplacement {
                range: sel_start..sel_end,
                text: insertion,
                selection: next_cursor..next_cursor,
            });
        }
        if mode != EnterMode::Newline || sel_start != sel_end {
            return None;
        }
        let (line_start, line_end) = line_bounds(text, caret);
        let line = text.get(line_start..line_end).unwrap_or("");

        let cont = self.continuations.get(&line_start)?;
        let rest = line.get(cont.prefix_len..)?;
        if caret < line_start + cont.prefix_len {
            return None;
        }
        if rest.trim().is_empty() {
            return Some(TextReplacement {
                range: line_start..line_end,
                text: String::new(),
                selection: line_start..line_start,
            });
        }
        let mut insertion = String::with_capacity(1 + cont.next_prefix.len());
        insertion.push('\n');
        insertion.push_str(&cont.next_prefix);
        let next_cursor = caret + insertion.len();
        Some(TextReplacement {
            range: caret..caret,
            text: insertion,
            selection: next_cursor..next_cursor,
        })
    }

    /// Computes a Markdown-aware Tab / Shift+Tab edit inside lists and fenced
    /// code blocks.
    #[must_use]
    pub fn tab_edit(
        &self,
        text: &str,
        selection: Range<usize>,
        direction: IndentDirection,
    ) -> TabOutcome {
        let (sel_start, sel_end) = clamp_selection(text, selection);
        let caret = sel_end;
        let in_fence = self.in_fence(caret);
        let (line_start, line_end) = line_bounds(text, caret);
        let line = text.get(line_start..line_end).unwrap_or("");
        let is_list = self
            .continuations
            .get(&line_start)
            .is_some_and(|cont| cont.list);

        if !in_fence && !is_list {
            return TabOutcome::Unhandled;
        }
        if in_fence && direction == IndentDirection::Indent && sel_start == sel_end {
            let next_cursor = caret + 2;
            return TabOutcome::Replace(TextReplacement {
                range: caret..caret,
                text: "  ".to_owned(),
                selection: next_cursor..next_cursor,
            });
        }

        if direction == IndentDirection::Outdent {
            let removable = line
                .bytes()
                .take(2)
                .take_while(|&b| b == b' ')
                .count()
                .max(usize::from(line.starts_with('\t')));
            if removable == 0 {
                return TabOutcome::Consumed;
            }
            let new_focus = caret.saturating_sub(removable).max(line_start);
            return TabOutcome::Replace(TextReplacement {
                range: line_start..line_start + removable,
                text: String::new(),
                selection: new_focus..new_focus,
            });
        }

        let new_focus = caret + 2;
        TabOutcome::Replace(TextReplacement {
            range: line_start..line_start,
            text: "  ".to_owned(),
            selection: new_focus..new_focus,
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

    fn push_span(&mut self, range: Range<usize>, kind: SpanKind) {
        if !range.is_empty() {
            self.spans.push(Span { range, kind });
        }
    }
}

/// Wraps `selection` in `delim` (e.g. `"*"`, `"**"`, ``"`"``, `"~~"`), keeping
/// the inner text selected.
#[must_use]
pub fn wrap_selection(text: &str, selection: Range<usize>, delim: &str) -> Option<TextReplacement> {
    let (a, b) = clamp_selection(text, selection);
    let selected = text.get(a..b)?;
    let dlen = delim.len();
    let mut wrapped = String::with_capacity(selected.len() + dlen * 2);
    wrapped.push_str(delim);
    wrapped.push_str(selected);
    wrapped.push_str(delim);
    Some(TextReplacement {
        range: a..b,
        text: wrapped,
        selection: (a + dlen)..(a + dlen + selected.len()),
    })
}

/// Toggles `delim` around `selection`, or inserts an empty delimiter pair with
/// the caret inside when the selection is collapsed.
#[must_use]
pub fn toggle_wrap(text: &str, selection: Range<usize>, delim: &str) -> Option<TextReplacement> {
    let (a, b) = clamp_selection(text, selection);
    let dlen = delim.len();
    if a == b {
        let mut pair = String::with_capacity(dlen * 2);
        pair.push_str(delim);
        pair.push_str(delim);
        return Some(TextReplacement {
            range: a..a,
            text: pair,
            selection: (a + dlen)..(a + dlen),
        });
    }

    let wrapped_outside = a >= dlen
        && b + dlen <= text.len()
        && text.get(a - dlen..a) == Some(delim)
        && text.get(b..b + dlen) == Some(delim);
    if wrapped_outside {
        let inner = text.get(a..b)?.to_owned();
        let inner_len = inner.len();
        return Some(TextReplacement {
            range: (a - dlen)..(b + dlen),
            text: inner,
            selection: (a - dlen)..(a - dlen + inner_len),
        });
    }

    if let Some(selected) = text.get(a..b)
        && selected.len() >= dlen * 2
        && selected.starts_with(delim)
        && selected.ends_with(delim)
        && let Some(inner) = selected.get(dlen..selected.len() - dlen)
    {
        let inner = inner.to_owned();
        let inner_len = inner.len();
        return Some(TextReplacement {
            range: a..b,
            text: inner,
            selection: a..(a + inner_len),
        });
    }

    wrap_selection(text, a..b, delim)
}

fn clamp_selection(text: &str, selection: Range<usize>) -> (usize, usize) {
    let raw_a = selection.start.min(selection.end).min(text.len());
    let raw_b = selection.start.max(selection.end).min(text.len());
    let a = text.floor_char_boundary(raw_a);
    let b = text.floor_char_boundary(raw_b).max(a);
    (a, b)
}

fn mask_ranges<'a>(text: &'a str, ranges: &[Range<usize>]) -> Cow<'a, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut masked = text.to_owned();
    let mut placeholder = String::new();
    for range in ranges {
        let Some(label) = masked.get(range.clone()) else {
            continue;
        };
        placeholder.clear();
        placeholder.extend(label.bytes().map(|byte| match byte {
            b'\n' | b'\r' => char::from(byte),
            _ => 'x',
        }));
        masked.replace_range(range.clone(), &placeholder);
    }
    Cow::Owned(masked)
}

const fn is_inline_event(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. }
        ) | Event::Code(_)
    )
}

fn overlaps_mask(start: usize, end: usize, masks: &[Range<usize>]) -> bool {
    let next = masks.partition_point(|mask| mask.end <= start);
    masks.get(next).is_some_and(|mask| mask.start < end)
}

fn decorate_event(text: &str, event: &Event<'_>, range: Range<usize>, out: &mut Vec<Span>) {
    match event {
        Event::Start(Tag::Heading { level, .. }) => style_heading(text, range, *level, out),
        Event::Start(Tag::BlockQuote(_)) => style_blockquote(text, range, out),
        Event::Start(Tag::Item) => style_list_item(text, range, out),
        Event::TaskListMarker(checked) => style_task_marker(text, range, *checked, out),
        Event::Rule => out.push(Span {
            range,
            kind: SpanKind::Syntax,
        }),
        Event::Start(Tag::Emphasis) => {
            style_delimited_inline(text, range, 1, SpanKind::Emphasis, out);
        }
        Event::Start(Tag::Strong) => {
            style_delimited_inline(text, range, 2, SpanKind::Strong, out);
        }
        Event::Start(Tag::Strikethrough) => style_strikethrough(text, range, out),
        Event::Code(_) => style_inline_code(text, range, out),
        Event::Start(Tag::Link { dest_url, .. }) => style_link(text, range, dest_url, out),
        Event::Start(Tag::Image { .. }) => style_image(text, range, out),
        Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => out.push(Span {
            range,
            kind: SpanKind::IndentedCode,
        }),
        _ => {}
    }
}

const fn heading_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn style_heading(text: &str, range: Range<usize>, level: HeadingLevel, out: &mut Vec<Span>) {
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
    out.push(Span {
        range: range.start..(range.start + prefix_end),
        kind: SpanKind::Syntax,
    });
    let body_start = range.start + prefix_end;
    let body_end = range.start + slice.trim_end_matches(['\r', '\n']).len();
    if body_start < body_end {
        out.push(Span {
            range: body_start..body_end,
            kind: SpanKind::Heading(heading_number(level)),
        });
    }
}

fn style_blockquote(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let mut pos = range.start;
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
                    out.push(Span {
                        range: at..(at + 1),
                        kind: SpanKind::QuoteMarker,
                    });
                }
            }
            if line_start + qlen < content_end {
                out.push(Span {
                    range: (line_start + qlen)..content_end,
                    kind: SpanKind::QuoteText,
                });
            }
        }
    }
}

fn style_list_item(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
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
        out.push(Span {
            range: (base + list.marker_start)..(base + list.marker_end),
            kind: SpanKind::ListMarker,
        });
    } else if let Some(list) = parse_list_prefix(first_line) {
        out.push(Span {
            range: (range.start + list.marker_start)..(range.start + list.marker_end),
            kind: SpanKind::ListMarker,
        });
    }
}

fn style_task_marker(text: &str, range: Range<usize>, checked: bool, out: &mut Vec<Span>) {
    out.push(Span {
        range: range.clone(),
        kind: SpanKind::TaskMarker { checked },
    });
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
            out.push(Span {
                range: body_start..body_end,
                kind: SpanKind::TaskDone,
            });
        }
    }
}

fn style_delimited_inline(
    text: &str,
    range: Range<usize>,
    delim_len: usize,
    inner_kind: SpanKind,
    out: &mut Vec<Span>,
) {
    if range.len() <= delim_len * 2 {
        return;
    }
    let bytes = text[range.clone()].as_bytes();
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
    out.push(Span {
        range: range.start..inner_start,
        kind: SpanKind::Syntax,
    });
    out.push(Span {
        range: inner_start..inner_end,
        kind: inner_kind,
    });
    out.push(Span {
        range: inner_end..range.end,
        kind: SpanKind::Syntax,
    });
}

fn style_strikethrough(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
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
    out.push(Span {
        range: range.start..inner_start,
        kind: SpanKind::Syntax,
    });
    out.push(Span {
        range: inner_start..inner_end,
        kind: SpanKind::Strikethrough,
    });
    out.push(Span {
        range: inner_end..range.end,
        kind: SpanKind::Syntax,
    });
}

fn style_inline_code(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let bytes = text[range.clone()].as_bytes();
    let open_ticks = bytes.iter().take_while(|&&b| b == b'`').count();
    let close_ticks = bytes.iter().rev().take_while(|&&b| b == b'`').count();
    out.push(Span {
        range: range.clone(),
        kind: SpanKind::InlineCode,
    });
    if open_ticks > 0 && close_ticks > 0 && range.len() > open_ticks + close_ticks {
        out.push(Span {
            range: range.start..(range.start + open_ticks),
            kind: SpanKind::Syntax,
        });
        out.push(Span {
            range: (range.end - close_ticks)..range.end,
            kind: SpanKind::Syntax,
        });
    }
}

fn style_link(text: &str, range: Range<usize>, dest_url: &str, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    let is_file = dest_url.starts_with("file://");
    if slice.starts_with('[')
        && let Some(close_bracket) = find_closing_bracket(slice)
    {
        let label_start = range.start + 1;
        let label_end = range.start + close_bracket;
        if is_file {
            out.push(Span {
                range: range.clone(),
                kind: SpanKind::FileLinkPill,
            });
        }
        out.push(Span {
            range: range.start..label_start,
            kind: SpanKind::Syntax,
        });
        if label_start < label_end {
            out.push(Span {
                range: label_start..label_end,
                kind: SpanKind::LinkLabel {
                    is_file,
                    bare: false,
                },
            });
        }
        out.push(Span {
            range: label_end..range.end,
            kind: SpanKind::Syntax,
        });
        return;
    }
    out.push(Span {
        range,
        kind: SpanKind::LinkLabel {
            is_file,
            bare: true,
        },
    });
}

fn style_image(text: &str, range: Range<usize>, out: &mut Vec<Span>) {
    let slice = &text[range.clone()];
    out.push(Span {
        range: range.clone(),
        kind: SpanKind::ImageChip,
    });
    if slice.starts_with("![")
        && let Some(close_bracket) = find_closing_bracket(&slice[1..])
    {
        let close_pos = close_bracket + 1;
        let alt_start = range.start + 2;
        let alt_end = range.start + close_pos;
        out.push(Span {
            range: range.start..alt_start,
            kind: SpanKind::Syntax,
        });
        if alt_start < alt_end {
            out.push(Span {
                range: alt_start..alt_end,
                kind: SpanKind::ImageAlt,
            });
        }
        out.push(Span {
            range: alt_end..range.end,
            kind: SpanKind::ImageSyntax,
        });
    } else {
        out.push(Span {
            range,
            kind: SpanKind::ImageAlt,
        });
    }
}

impl Fence {
    fn new(text: &str, block: Range<usize>, body_end: usize, info: String) -> Self {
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
            info,
            prefix,
        }
    }

    fn push_spans(&self, text: &str, out: &mut Vec<Span>) {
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
        for range in [
            self.opening.start..label_start,
            label_end..self.opening.end,
            self.closing.clone(),
        ] {
            if !range.is_empty() {
                out.push(Span {
                    range,
                    kind: SpanKind::FenceSyntax,
                });
            }
        }
        if label_start < label_end {
            out.push(Span {
                range: label_start..label_end,
                kind: SpanKind::FenceInfo,
            });
        }
        if !self.body.is_empty() {
            out.push(Span {
                range: self.body.clone(),
                kind: SpanKind::FenceBody,
            });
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

#[derive(Debug, Clone)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_inline_code_and_fences() {
        let text = "use `@types/node` and `$HOME\n```rust\nlet x = 1;\n```";
        let outline = Outline::parse(text, &[]);
        let tick_pos = text.find("@types").expect("token present");
        assert!(outline.in_code(text, tick_pos));
        let unclosed_pos = text.find("$HOME").expect("token present");
        assert!(outline.in_code(text, unclosed_pos));
        let fence_pos = text.find("let x").expect("fence body present");
        assert!(outline.in_fence(fence_pos));
        assert!(outline.in_code(text, fence_pos));
        assert!(!outline.in_code(text, 1));
    }

    #[test]
    fn masks_pills_from_inline_emphasis() {
        let text = "@src/foo_bar_baz.rs";
        let mask = 0..text.len();
        let outline = Outline::parse(text, std::slice::from_ref(&mask));
        assert!(
            !outline
                .spans()
                .iter()
                .any(|span| span.kind == SpanKind::Emphasis),
            "underscores inside masked ranges must not italicize"
        );
    }

    #[test]
    fn enter_inside_fence_inserts_indented_newline() {
        let text = "```rs\n  let x = 1;";
        let outline = Outline::parse(text, &[]);
        let end = text.len();
        let rep = outline
            .enter_edit(text, end..end, EnterMode::Plain)
            .expect("plain Enter in fence inserts newline");
        assert_eq!(rep.text, "\n  ");
        assert_eq!(rep.range, end..end);
    }

    #[test]
    fn newline_continues_and_exits_lists() {
        let text = "1. first";
        let outline = Outline::parse(text, &[]);
        let end = text.len();
        let rep = outline
            .enter_edit(text, end..end, EnterMode::Newline)
            .expect("list continuation");
        assert_eq!(rep.text, "\n2. ");

        let empty_item = "1. ";
        let outline = Outline::parse(empty_item, &[]);
        let end = empty_item.len();
        let rep = outline
            .enter_edit(empty_item, end..end, EnterMode::Newline)
            .expect("exits empty list item");
        assert_eq!(rep.range, 0..end);
        assert_eq!(rep.text, "");
    }

    #[test]
    fn tab_indents_and_outdents_lists_and_fences() {
        let text = "- item";
        let outline = Outline::parse(text, &[]);
        let end = text.len();
        let TabOutcome::Replace(rep) = outline.tab_edit(text, end..end, IndentDirection::Indent)
        else {
            panic!("expected indent replacement");
        };
        assert_eq!(rep.range, 0..0);
        assert_eq!(rep.text, "  ");
        assert_eq!(rep.selection, (end + 2)..(end + 2));

        let indented = "  - item";
        let outline = Outline::parse(indented, &[]);
        let end = indented.len();
        let TabOutcome::Replace(rep) =
            outline.tab_edit(indented, end..end, IndentDirection::Outdent)
        else {
            panic!("expected outdent replacement");
        };
        assert_eq!(rep.range, 0..2);
        assert_eq!(rep.text, "");
        assert_eq!(rep.selection, (end - 2)..(end - 2));
    }

    #[test]
    fn toggle_wrap_adds_and_removes_delimiters() {
        let text = "hello world";
        let rep = toggle_wrap(text, 6..11, "**").expect("wrap");
        assert_eq!(rep.text, "**world**");
        assert_eq!(rep.selection, 8..13);

        let wrapped = "hello **world**";
        let rep = toggle_wrap(wrapped, 8..13, "**").expect("unwrap outside");
        assert_eq!(rep.range, 6..15);
        assert_eq!(rep.text, "world");
        assert_eq!(rep.selection, 6..11);
    }
}
