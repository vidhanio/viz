//! Unicode-width-aware styled text wrapping and line-shaping helpers shared by
//! the transcript, Markdown engine, diffs, and context panels.

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr;
use viz_app::theme::{Roles, Scheme};

pub type Ink = Roles<Color>;

/// Flattens a derived base16 palette to exact terminal RGB roles.
pub fn dense_roles(scheme: &Scheme) -> Ink {
    let roles = Roles::derive(scheme);
    let canvas = roles.canvas;
    roles.map(&|color| {
        let [red, green, blue] = color.flatten(canvas).to_srgb8();
        Color::Rgb(red, green, blue)
    })
}

/// Display width of `spans` in terminal cells, ignoring newlines.
pub(super) fn width_of(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

/// Appends `text` to `out`, merging into the previous span when styles match.
pub(super) fn push_text(out: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    out.push(Span::styled(text.to_owned(), style));
}

#[derive(Debug, Clone, Copy)]
struct Glyph<'a> {
    text: &'a str,
    style: Style,
    width: usize,
}

impl<'a> Glyph<'a> {
    fn new(text: &'a str, style: Style) -> Self {
        Self {
            text,
            style,
            width: UnicodeWidthStr::width(text),
        }
    }
}

#[derive(Debug)]
enum Token<'a> {
    Word(Vec<Glyph<'a>>),
    Space(Vec<Glyph<'a>>),
    Break,
}

fn tokenize<'a>(spans: &'a [Span<'static>]) -> Vec<Token<'a>> {
    let mut tokens: Vec<Token<'a>> = Vec::new();
    let mut word: Vec<Glyph<'a>> = Vec::new();
    let mut spaces: Vec<Glyph<'a>> = Vec::new();
    let flush_word = |word: &mut Vec<Glyph<'a>>, tokens: &mut Vec<Token<'a>>| {
        if !word.is_empty() {
            tokens.push(Token::Word(std::mem::take(word)));
        }
    };
    let flush_spaces = |spaces: &mut Vec<Glyph<'a>>, tokens: &mut Vec<Token<'a>>| {
        if !spaces.is_empty() {
            tokens.push(Token::Space(std::mem::take(spaces)));
        }
    };
    for span in spans {
        let style = span.style;
        for grapheme in span.content.graphemes(true) {
            if grapheme == "\n" {
                flush_word(&mut word, &mut tokens);
                flush_spaces(&mut spaces, &mut tokens);
                tokens.push(Token::Break);
            } else if grapheme.chars().all(char::is_whitespace) {
                flush_word(&mut word, &mut tokens);
                spaces.push(Glyph::new(grapheme, style));
            } else {
                flush_spaces(&mut spaces, &mut tokens);
                word.push(Glyph::new(grapheme, style));
            }
        }
    }
    flush_word(&mut word, &mut tokens);
    flush_spaces(&mut spaces, &mut tokens);
    tokens
}

fn glyph_width(glyphs: &[Glyph<'_>]) -> usize {
    glyphs.iter().map(|glyph| glyph.width).sum()
}

fn push_glyph(line: &mut Vec<Span<'static>>, glyph: &Glyph<'_>) {
    if glyph.text == "\n" {
        return;
    }
    push_text(line, glyph.text, glyph.style);
}

/// Wraps styled `spans` into visual lines of display width at most `width`.
///
/// Word boundaries are preferred; words wider than `width` (including CJK and
/// emoji runs without spaces) break at grapheme boundaries so no line ever
/// overflows. A grapheme wider than an empty line degrades to an ellipsis.
#[expect(
    clippy::too_many_lines,
    clippy::excessive_nesting,
    reason = "grapheme wrapping handles words, spaces, forced breaks, and long tokens in one pass"
)]
pub(super) fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    if width == 0 {
        return vec![Vec::new()];
    }
    let tokens = tokenize(spans);
    if tokens.is_empty() {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut line: Vec<Span<'static>> = Vec::new();
    let mut line_width = 0_usize;
    let mut pending_width = 0_usize;
    let mut pending_glyphs: Vec<Glyph<'_>> = Vec::new();

    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            Token::Break => {
                pending_width = 0;
                pending_glyphs.clear();
                if line_width > 0 || !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                    line_width = 0;
                } else if lines.is_empty() || tokens.peek().is_some() {
                    lines.push(Vec::new());
                }
            }
            Token::Space(glyphs) => {
                // Only keep spaces that can trail non-empty content; they are
                // committed only when the next word fits on the same line.
                for glyph in glyphs {
                    pending_glyphs.push(glyph);
                }
                pending_width = glyph_width(&pending_glyphs);
            }
            Token::Word(glyphs) => {
                let word_width = glyph_width(&glyphs);
                let total_with_pending = pending_width.saturating_add(word_width);
                if line_width > 0 && line_width.saturating_add(total_with_pending) > width {
                    lines.push(std::mem::take(&mut line));
                    line_width = 0;
                    pending_glyphs.clear();
                    pending_width = 0;
                } else if line_width == 0 {
                    pending_glyphs.clear();
                    pending_width = 0;
                }
                if pending_width > 0 {
                    for glyph in std::mem::take(&mut pending_glyphs) {
                        push_glyph(&mut line, &glyph);
                        line_width = line_width.saturating_add(glyph.width);
                    }
                    pending_width = 0;
                }
                if line_width.saturating_add(word_width) <= width {
                    for glyph in &glyphs {
                        push_glyph(&mut line, glyph);
                        line_width = line_width.saturating_add(glyph.width);
                    }
                    continue;
                }
                // Long word: break at grapheme boundaries.
                for glyph in &glyphs {
                    if glyph.width > width {
                        if line_width > 0 {
                            lines.push(std::mem::take(&mut line));
                            line_width = 0;
                        }
                        let ellipsis = Glyph::new("…", glyph.style);
                        push_glyph(&mut line, &ellipsis);
                        line_width = line_width.saturating_add(ellipsis.width);
                        continue;
                    }
                    if line_width.saturating_add(glyph.width) > width {
                        lines.push(std::mem::take(&mut line));
                        line_width = 0;
                    }
                    push_glyph(&mut line, glyph);
                    line_width = line_width.saturating_add(glyph.width);
                }
            }
        }
    }
    if line_width > 0 || lines.is_empty() {
        lines.push(std::mem::take(&mut line));
    }
    lines
}

/// Wraps preformatted text without dropping or collapsing whitespace.
///
/// Every grapheme is preserved in order (leading/trailing spaces included) and
/// lines break only at the width boundary or explicit newlines. Used for diff
/// lines where indentation is semantically meaningful.
pub(super) fn wrap_preformatted_spans(
    spans: &[Span<'static>],
    width: usize,
) -> Vec<Vec<Span<'static>>> {
    if width == 0 {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut line: Vec<Span<'static>> = Vec::new();
    let mut line_width = 0_usize;
    let mut logical_column = 0_usize;
    for span in spans {
        for grapheme in span.content.graphemes(true) {
            if grapheme == "\n" {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
                logical_column = 0;
                continue;
            }
            if grapheme == "\t" {
                const TAB_WIDTH: usize = 4;
                let stop = ((logical_column / TAB_WIDTH) + 1) * TAB_WIDTH;
                let spaces = stop.saturating_sub(logical_column).max(1);
                push_tab_spaces(
                    &mut lines,
                    &mut line,
                    &mut line_width,
                    width,
                    span.style,
                    spaces,
                );
                logical_column = stop;
                continue;
            }
            let glyph_width = UnicodeWidthStr::width(grapheme);
            if glyph_width > width {
                if line_width > 0 {
                    lines.push(std::mem::take(&mut line));
                    line_width = 0;
                }
                push_text(&mut line, "…", span.style);
                lines.push(std::mem::take(&mut line));
                logical_column = logical_column.saturating_add(glyph_width);
                continue;
            }
            if line_width > 0 && line_width.saturating_add(glyph_width) > width {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
            }
            push_text(&mut line, grapheme, span.style);
            line_width = line_width.saturating_add(glyph_width);
            logical_column = logical_column.saturating_add(glyph_width);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[expect(
    clippy::too_many_arguments,
    reason = "tab expansion threads the active line buffer, display width, and style while wrapping"
)]
fn push_tab_spaces(
    lines: &mut Vec<Vec<Span<'static>>>,
    line: &mut Vec<Span<'static>>,
    line_width: &mut usize,
    width: usize,
    style: Style,
    mut spaces: usize,
) {
    if *line_width >= width {
        lines.push(std::mem::take(line));
        *line_width = 0;
    }
    while spaces > 0 {
        if *line_width >= width {
            lines.push(std::mem::take(line));
            *line_width = 0;
        }
        let take = spaces.min(width - *line_width);
        push_text(line, &" ".repeat(take), style);
        *line_width = line_width.saturating_add(take);
        spaces -= take;
        if spaces > 0 {
            lines.push(std::mem::take(line));
            *line_width = 0;
        }
    }
}

/// Convenience wrapper returning styled [`Line`]s.
pub(super) fn wrap_lines(spans: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    wrap_spans(spans, width)
        .into_iter()
        .map(Line::from)
        .collect()
}

/// Clips styled `spans` to `width`, adding an ellipsis when content is cut.
pub(super) fn clip_spans(spans: &[Span<'static>], width: usize) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if width_of(spans) <= width {
        return spans.to_vec();
    }
    let budget = width.saturating_sub(1);
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0_usize;
    let mut truncated = false;
    let mut last_style = Style::default();
    for span in spans {
        last_style = span.style;
        for grapheme in span.content.graphemes(true) {
            let width = UnicodeWidthStr::width(grapheme);
            if used.saturating_add(width) > budget {
                truncated = true;
                break;
            }
            push_text(&mut out, grapheme, span.style);
            used += width;
        }
        if truncated {
            break;
        }
    }
    push_text(&mut out, "…", last_style);
    out
}

#[cfg(test)]
pub(super) fn test_ink(appearance: viz_app::theme::Appearance) -> Ink {
    dense_roles(&Scheme::default_for(appearance))
}

#[cfg(test)]
mod tests {
    use ratatui::{style::Color, text::Span};
    use viz_app::theme::Appearance;

    use super::{clip_spans, test_ink, width_of, wrap_preformatted_spans, wrap_spans};

    fn plain(text: &str) -> Vec<Span<'static>> {
        vec![Span::raw(text.to_owned())]
    }

    fn line_texts(lines: Vec<Vec<Span<'static>>>) -> Vec<String> {
        lines
            .into_iter()
            .map(|spans| {
                spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn wraps_words_and_long_tokens_without_overflow() {
        let lines = wrap_spans(&plain("hello world again"), 11);
        assert_eq!(line_texts(lines), vec!["hello world", "again"]);
        let long = wrap_spans(&plain("abcdefghij"), 4);
        assert_eq!(line_texts(long), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn wraps_cjk_and_emoji_by_display_width() {
        let _ink = test_ink(Appearance::Dark);
        let spans = plain("你好世界😀🎉");
        let lines = wrap_spans(&spans, 5);
        for line in &lines {
            assert!(width_of(line) <= 5, "line overflow: {line:?}");
        }
        let texts = line_texts(lines);
        assert_eq!(texts.join(""), "你好世界😀🎉");
        let narrow = wrap_spans(&plain("好"), 1);
        assert_eq!(line_texts(narrow), vec!["…"]);
        assert_eq!(line_texts(wrap_spans(&plain(""), 4)), vec![String::new()],);
    }

    #[test]
    fn preserves_styles_and_clips_with_ellipsis() {
        let red = Span::styled(
            "red",
            ratatui::style::Style::new().fg(Color::Rgb(255, 0, 0)),
        );
        let blue = Span::styled(
            " blue",
            ratatui::style::Style::new().fg(Color::Rgb(0, 0, 255)),
        );
        let wrapped = wrap_spans(&[red.clone(), blue.clone()], 5);
        assert_eq!(line_texts(wrapped.clone()), vec!["red", "blue"]);
        assert_eq!(wrapped[0][0].style, red.style);
        assert_eq!(wrapped[1][0].style, blue.style);
        let clipped = clip_spans(&[red, blue], 5);
        assert_eq!(
            clipped
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "red …"
        );
        assert_eq!(
            clip_spans(&plain("hello"), 3)
                .first()
                .unwrap()
                .content
                .as_ref(),
            "he…"
        );
        assert_eq!(width_of(&clip_spans(&plain("hello"), 1)), 1);
    }

    #[test]
    fn exact_width_followed_by_newline_does_not_insert_blank_row() {
        let lines = wrap_spans(&plain("abcd\nef"), 4);
        assert_eq!(line_texts(lines), vec!["abcd", "ef"]);
        let double = wrap_spans(&plain("abcd\n\nef"), 4);
        assert_eq!(line_texts(double), vec!["abcd", "", "ef"]);
    }

    #[test]
    fn preformatted_wrapping_preserves_leading_trailing_and_inner_spaces() {
        let lines = wrap_preformatted_spans(&plain("  two\n    four  "), 5);
        assert_eq!(line_texts(lines), vec!["  two", "    f", "our  "]);
        let exact = wrap_preformatted_spans(&plain("abcd"), 4);
        assert_eq!(line_texts(exact), vec!["abcd"]);
        let empty = wrap_preformatted_spans(&plain(""), 4);
        assert_eq!(line_texts(empty), vec![""]);
    }

    #[test]
    fn preformatted_wrapping_expands_tabs_to_four_column_stops() {
        let tabbed = wrap_preformatted_spans(&plain("\tlet x = 1;"), 40);
        assert_eq!(line_texts(tabbed), vec!["    let x = 1;"]);
        let mixed = wrap_preformatted_spans(&plain("  \tfoo\tbar"), 40);
        assert_eq!(line_texts(mixed), vec!["    foo bar"]);
        let narrow = wrap_preformatted_spans(&plain("\tx"), 3);
        assert_eq!(line_texts(narrow), vec!["   ", " x"]);
    }

    #[test]
    fn preformatted_tabs_use_logical_source_column_across_soft_wraps() {
        let lines = wrap_preformatted_spans(&plain("abcde\tX"), 5);
        assert_eq!(line_texts(lines), vec!["abcde", "   X"]);
        let multiline = wrap_preformatted_spans(&plain("abcdefgh\tX\n\tY"), 5);
        assert_eq!(
            line_texts(multiline),
            vec!["abcde", "fgh  ", "  X", "    Y"]
        );
    }
}
