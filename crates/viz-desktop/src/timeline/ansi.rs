//! ANSI escape parsing onto flat base16 [`Theme`] text spans via
//! `anstyle-parse`.

use std::ops::Range;

use anstyle_parse::{DefaultCharAccumulator, Params, Parser, Perform};
use rune::{Color, Span};

use crate::theme::Theme;

/// Theme-independent foreground color parsed from an ANSI SGR sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsiColor {
    /// Dim / faint foreground (`SGR 2`).
    Muted,
    /// Standard or bright ANSI palette index (`0..=15`) or 256-color index.
    Indexed(u8),
    /// 24-bit truecolor RGB (`SGR 38;2;r;g;b`).
    Rgb(u8, u8, u8),
}

impl AnsiColor {
    /// Resolves this ANSI color against the active base16 [`Theme`].
    #[must_use]
    pub fn resolve(self, theme: &Theme) -> Color {
        match self {
            Self::Muted => theme.muted,
            Self::Indexed(idx) => indexed_color(idx, theme),
            Self::Rgb(red, green, blue) => srgb8(red, green, blue),
        }
    }
}

/// Theme-independent styled range inside a plain ANSI-stripped string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsiSpan {
    /// UTF-8 byte range within the stripped chunk text.
    pub range: Range<usize>,
    /// Foreground color, if set.
    pub color: Option<AnsiColor>,
    /// Bold weight (`SGR 1`).
    pub bold: bool,
    /// Italic style (`SGR 3`).
    pub italic: bool,
}

impl AnsiSpan {
    /// Splits this span at byte `cut`, pushing the head and tail parts.
    fn split_at(self, cut: usize, head: &mut Vec<Self>, tail: &mut Vec<Self>) {
        if self.range.end <= cut {
            head.push(self);
        } else if self.range.start >= cut {
            tail.push(Self {
                range: (self.range.start - cut)..(self.range.end - cut),
                ..self
            });
        } else {
            tail.push(Self {
                range: 0..(self.range.end - cut),
                color: self.color,
                bold: self.bold,
                italic: self.italic,
            });
            head.push(Self {
                range: self.range.start..cut,
                color: self.color,
                bold: self.bold,
                italic: self.italic,
            });
        }
    }
}

/// One ANSI-stripped display chunk with theme-independent style spans.
#[derive(Debug, Clone)]
pub struct AnsiChunk {
    /// Plain UTF-8 text with all ANSI escape sequences removed.
    pub text: String,
    /// Styled byte ranges inside [`Self::text`].
    pub spans: Vec<AnsiSpan>,
}

impl AnsiChunk {
    /// Resolves [`Self::spans`] into Rune text spans for `t`, clamping ranges
    /// to `max_len` bytes when the caller strips a trailing newline.
    #[must_use]
    pub fn resolve_spans(&self, max_len: usize, theme: &Theme) -> Vec<Span> {
        resolve_spans(&self.spans, max_len, theme)
    }
}

/// Strips ANSI escapes using `anstyle-parse` and maps SGR styles onto base16
/// [`Theme`] spans for terminal output rendering.
#[must_use]
pub fn parse_ansi(input: &str, theme: &Theme) -> (String, Vec<Span>) {
    if !input.contains('\x1b') {
        return (input.to_owned(), Vec::new());
    }
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut performer = AnsiPerformer::new(input.len(), None);
    for byte in input.as_bytes() {
        parser.advance(&mut performer, *byte);
    }
    let mut chunks = performer.finish();
    let chunk = chunks.pop().unwrap_or_else(|| AnsiChunk {
        text: String::new(),
        spans: Vec::new(),
    });
    let spans = chunk.resolve_spans(chunk.text.len(), theme);
    (chunk.text, spans)
}

/// Parses `input` through one continuous `anstyle-parse` state machine and
/// splits the stripped output into chunks up to `max_chunk_bytes`, preferring
/// line boundaries so escape sequences are never split and active SGR state
/// carries cleanly across chunk boundaries.
#[must_use]
pub fn parse_ansi_chunks(input: &str, max_chunk_bytes: usize) -> Vec<AnsiChunk> {
    if input.is_empty() {
        return Vec::new();
    }
    let limit = max_chunk_bytes.max(1);
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut performer = AnsiPerformer::new(input.len().min(limit), Some(limit));
    for byte in input.as_bytes() {
        parser.advance(&mut performer, *byte);
    }
    performer.finish()
}

fn resolve_spans(spans: &[AnsiSpan], max_len: usize, theme: &Theme) -> Vec<Span> {
    spans
        .iter()
        .filter_map(|span| {
            let start = span.range.start.min(max_len);
            let end = span.range.end.min(max_len);
            (end > start).then(|| Span {
                color: span.color.map(|color| color.resolve(theme)),
                weight: span.bold.then_some(600.0),
                italic: span.italic,
                ..Span::new(start, end)
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SgrState {
    color: Option<AnsiColor>,
    bold: bool,
    italic: bool,
}

impl SgrState {
    const fn is_plain(self) -> bool {
        self.color.is_none() && !self.bold && !self.italic
    }
}

struct AnsiPerformer {
    chunks: Vec<AnsiChunk>,
    plain: String,
    spans: Vec<AnsiSpan>,
    state: SgrState,
    span_start: usize,
    chunk_limit: Option<usize>,
}

impl AnsiPerformer {
    fn new(capacity: usize, chunk_limit: Option<usize>) -> Self {
        Self {
            chunks: Vec::new(),
            plain: String::with_capacity(capacity),
            spans: Vec::new(),
            state: SgrState::default(),
            span_start: 0,
            chunk_limit,
        }
    }

    fn flush_span(&mut self) {
        let end = self.plain.len();
        if end > self.span_start && !self.state.is_plain() {
            self.spans.push(AnsiSpan {
                range: self.span_start..end,
                color: self.state.color,
                bold: self.state.bold,
                italic: self.state.italic,
            });
        }
        self.span_start = end;
    }

    fn push_char(&mut self, ch: char) {
        if let Some(limit) = self.chunk_limit
            && !self.plain.is_empty()
            && self.plain.len() + ch.len_utf8() > limit
        {
            self.split_chunk();
        }
        self.plain.push(ch);
        if let Some(limit) = self.chunk_limit
            && ch == '\n'
            && self.plain.len() >= limit / 2
        {
            self.commit_whole_chunk();
        }
    }

    /// Commits the current buffer at the last newline when one exists so lines
    /// stay intact, keeping any trailing partial line and its open style span
    /// in the next chunk.
    fn split_chunk(&mut self) {
        self.flush_span();
        if let Some(nl) = self.plain.rfind('\n') {
            let cut = nl + 1;
            if cut < self.plain.len() {
                let tail_text = self.plain.split_off(cut);
                let mut tail_spans = Vec::new();
                let mut head_spans = Vec::with_capacity(self.spans.len());
                for span in self.spans.drain(..) {
                    span.split_at(cut, &mut head_spans, &mut tail_spans);
                }
                let head_text = std::mem::replace(&mut self.plain, tail_text);
                self.chunks.push(AnsiChunk {
                    text: head_text,
                    spans: head_spans,
                });
                self.spans = tail_spans;
                self.span_start = self.plain.len();
                return;
            }
        }
        self.commit_whole_chunk();
    }

    fn commit_whole_chunk(&mut self) {
        self.flush_span();
        if self.plain.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.plain);
        let spans = std::mem::take(&mut self.spans);
        self.chunks.push(AnsiChunk { text, spans });
        self.span_start = 0;
    }

    fn finish(mut self) -> Vec<AnsiChunk> {
        self.commit_whole_chunk();
        self.chunks
    }
}

impl Perform for AnsiPerformer {
    fn print(&mut self, character: char) {
        self.push_char(character);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\t') {
            self.push_char(char::from(byte));
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: u8) {
        if ignore || !intermediates.is_empty() || action != b'm' {
            return;
        }
        let before = self.state;
        apply_sgr(params, &mut self.state);
        if self.state != before {
            let next = self.state;
            self.state = before;
            self.flush_span();
            self.state = next;
        }
    }
}

fn apply_sgr(params: &Params, state: &mut SgrState) {
    if params.is_empty() {
        *state = SgrState::default();
        return;
    }
    let mut iter = params.iter();
    while let Some(param) = iter.next() {
        let code = param.first().copied().unwrap_or(0);
        match code {
            0 => *state = SgrState::default(),
            1 => state.bold = true,
            2 => state.color = Some(AnsiColor::Muted),
            3 => state.italic = true,
            22 => {
                state.bold = false;
                if state.color == Some(AnsiColor::Muted) {
                    state.color = None;
                }
            }
            23 => state.italic = false,
            30..=37 => {
                if let Ok(idx) = u8::try_from(code - 30) {
                    state.color = Some(AnsiColor::Indexed(idx));
                }
            }
            90..=97 => {
                if let Ok(idx) = u8::try_from(code - 90 + 8) {
                    state.color = Some(AnsiColor::Indexed(idx));
                }
            }
            38 => {
                if let Some(color) = parse_extended_color(param, &mut iter) {
                    state.color = Some(color);
                }
            }
            39 => state.color = None,
            // Background and underline colors are not rendered, but their
            // parameters must still be consumed.
            48 | 58 => drop(parse_extended_color(param, &mut iter)),
            _ => {}
        }
    }
}

/// Parses an extended SGR color sequence (`38`/`48`/`58`) in either colon-
/// separated subparameter form (`38:5:n`, `38:2::r:g:b`, `38:2:r:g:b`) or
/// semicolon-separated parameter form (`38;5;n`, `38;2;r;g;b`), advancing
/// `iter` past all consumed parameters so none are mis-interpreted as SGR
/// attributes.
fn parse_extended_color<'a>(
    param: &[u16],
    iter: &mut impl Iterator<Item = &'a [u16]>,
) -> Option<AnsiColor> {
    if param.len() >= 2 {
        return match param[1] {
            5 => param
                .get(2)
                .and_then(|&n| u8::try_from(n).ok())
                .map(AnsiColor::Indexed),
            2 => {
                let (red, green, blue) = if param.len() >= 6 {
                    (param[3], param[4], param[5])
                } else if param.len() >= 5 {
                    (param[2], param[3], param[4])
                } else {
                    return None;
                };
                Some(AnsiColor::Rgb(
                    clamp_u8(red),
                    clamp_u8(green),
                    clamp_u8(blue),
                ))
            }
            _ => None,
        };
    }
    let mode = iter.next()?.first().copied().unwrap_or(0);
    match mode {
        5 => {
            let index = iter.next()?.first().copied().unwrap_or(0);
            u8::try_from(index).ok().map(AnsiColor::Indexed)
        }
        2 => {
            let red = iter.next()?.first().copied().unwrap_or(0);
            let green = iter.next()?.first().copied().unwrap_or(0);
            let blue = iter.next()?.first().copied().unwrap_or(0);
            Some(AnsiColor::Rgb(
                clamp_u8(red),
                clamp_u8(green),
                clamp_u8(blue),
            ))
        }
        _ => None,
    }
}

fn clamp_u8(value: u16) -> u8 {
    u8::try_from(value.min(255)).unwrap_or(255)
}

fn indexed_color(index: u8, theme: &Theme) -> Color {
    match index {
        0 | 8 => theme.faint,
        1 | 9 => theme.danger,
        2 | 10 => theme.success,
        3 | 11 => theme.warning,
        4 | 12 => theme.accent_text,
        5 | 13 => theme.delegated,
        6 | 14 => theme.info,
        7 | 15 => theme.text,
        16..=231 => {
            let n = index - 16;
            let level = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
            srgb8(level(n / 36), level((n % 36) / 6), level(n % 6))
        }
        232..=255 => {
            let gray = 8 + (index - 232) * 10;
            srgb8(gray, gray, gray)
        }
    }
}

fn srgb8(red: u8, green: u8, blue: u8) -> Color {
    use rune::color::srgb_decode;
    Color {
        r: srgb_decode(f32::from(red) / 255.0),
        g: srgb_decode(f32::from(green) / 255.0),
        b: srgb_decode(f32::from(blue) / 255.0),
        a: 1.0,
    }
}
