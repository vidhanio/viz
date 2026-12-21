//! Syntax highlighting into UI-neutral spans backed by `rune-highlights`.
//!
//! [`Highlighter`] wraps a [`HighlightSession`] and maps Zed capture names to
//! the twelve [`SyntaxRole`]s that line up 1:1 with [`crate::theme::Syntax`],
//! so each frontend can paint spans from its own theme without knowing
//! anything about the highlighter.

use std::ops::Range;

use rune_highlights::{HighlightSession, Lang, LineStatus};

use crate::theme::Syntax;

/// Semantic syntax role, mapping 1:1 onto [`crate::theme::Syntax`] fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxRole {
    Keyword,
    String,
    Constant,
    Comment,
    TypeName,
    Function,
    Property,
    Punctuation,
    Inserted,
    Deleted,
    Plain,
    Regex,
}

impl SyntaxRole {
    /// Maps a Zed capture name (for example `keyword.control` or
    /// `string.regex`) to its role by prefix. Unknown captures map to
    /// [`SyntaxRole::Plain`].
    #[must_use]
    pub fn from_capture(name: &str) -> Self {
        if name == "string.regex" || name.starts_with("regexp") {
            return Self::Regex;
        }
        if name.starts_with("diff.plus") {
            return Self::Inserted;
        }
        if name.starts_with("diff.minus") {
            return Self::Deleted;
        }
        let head = name.split('.').next().unwrap_or(name);
        match head {
            "keyword" | "tag" | "preproc" => Self::Keyword,
            "string" => Self::String,
            "comment" => Self::Comment,
            "type" | "constructor" | "namespace" | "enum" => Self::TypeName,
            "function" | "title" | "link_uri" | "link_text" => Self::Function,
            "number" | "constant" | "boolean" | "variant" => Self::Constant,
            "property" | "attribute" | "label" | "selector" => Self::Property,
            "operator" | "punctuation" => Self::Punctuation,
            "inserted" => Self::Inserted,
            "deleted" => Self::Deleted,
            "regexp" | "regex" => Self::Regex,
            _ => Self::Plain,
        }
    }

    /// The matching ink field in `syntax`.
    #[must_use]
    pub const fn ink<C>(self, syntax: &Syntax<C>) -> &C {
        match self {
            Self::Keyword => &syntax.keyword,
            Self::String => &syntax.string,
            Self::Constant => &syntax.constant,
            Self::Comment => &syntax.comment,
            Self::TypeName => &syntax.type_name,
            Self::Function => &syntax.function,
            Self::Property => &syntax.property,
            Self::Punctuation => &syntax.punctuation,
            Self::Inserted => &syntax.inserted,
            Self::Deleted => &syntax.deleted,
            Self::Plain => &syntax.plain,
            Self::Regex => &syntax.regex,
        }
    }
}

/// One highlighted byte range within a single source line (excluding its
/// newline terminator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: Range<usize>,
    pub role: SyntaxRole,
}

/// Incremental-run wrapper around [`rune_highlights::HighlightSession`].
#[derive(Debug)]
pub struct Highlighter {
    lang: Lang,
    session: HighlightSession,
}

impl Highlighter {
    /// Resolves a source language tag to a lexer, falling back to
    /// [`Lang::PLAIN`] for empty or unknown tags.
    #[must_use]
    pub fn lang(language: &str) -> Lang {
        Lang::from_name(language.trim()).unwrap_or(Lang::PLAIN)
    }

    /// Creates a highlighter for `source` in `language`. Unknown or plain
    /// language tags highlight every non-empty line as [`SyntaxRole::Plain`].
    #[must_use]
    pub fn new(language: &str, source: &str) -> Self {
        let lang = Self::lang(language);
        let mut session = HighlightSession::new(lang, source);
        let _result = session.flush();
        Self { lang, session }
    }

    /// Resolved language lexer.
    #[must_use]
    pub const fn language(&self) -> Lang {
        self.lang
    }

    /// Number of source lines.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.session.line_count()
    }

    /// Text of `line` excluding its terminator, if in range.
    #[must_use]
    pub fn line_text(&mut self, line: usize) -> Option<&str> {
        self.session.line_text(line)
    }

    /// Highlighted spans for `line`, covering the line's bytes (excluding its
    /// terminator) with contiguous, ordered, non-overlapping ranges. Empty
    /// lines and out-of-range line indices produce an empty span list.
    #[must_use]
    pub fn line(&mut self, line: usize) -> Vec<HighlightSpan> {
        let mut runs = Vec::new();
        let Some(status) = self.session.line_tokens_into(line, &mut runs) else {
            return Vec::new();
        };
        let Some(len) = self.session.line_byte_len(line) else {
            return Vec::new();
        };
        let mut spans = Vec::with_capacity(runs.len() + 1);
        let mut cursor = 0_usize;
        if status == LineStatus::Ready {
            for (range, token) in runs {
                let start = range.start.max(cursor).min(len);
                let end = range.end.max(start).min(len);
                if start > cursor {
                    spans.push(HighlightSpan {
                        range: cursor..start,
                        role: SyntaxRole::Plain,
                    });
                }
                if end > start {
                    spans.push(HighlightSpan {
                        range: start..end,
                        role: SyntaxRole::from_capture(token.name()),
                    });
                    cursor = end;
                }
            }
        }
        if cursor < len {
            spans.push(HighlightSpan {
                range: cursor..len,
                role: SyntaxRole::Plain,
            });
        }
        spans
    }

    /// Highlighted spans for each line in `lines`.
    #[must_use]
    pub fn lines(&mut self, lines: Range<usize>) -> Vec<Vec<HighlightSpan>> {
        lines.map(|line| self.line(line)).collect()
    }

    /// Highlighted spans for every line of the source.
    #[must_use]
    pub fn all_lines(&mut self) -> Vec<Vec<HighlightSpan>> {
        self.lines(0..self.line_count())
    }
}

/// Convenience one-shot highlighting of every source line.
#[must_use]
pub fn highlight_lines(language: &str, source: &str) -> Vec<Vec<HighlightSpan>> {
    Highlighter::new(language, source).all_lines()
}

/// One-shot syntax highlighting of `source` in `language`, returning spans
/// per source line.
#[must_use]
pub fn highlight(language: &str, source: &str) -> Vec<Vec<HighlightSpan>> {
    highlight_lines(language, source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_language_falls_back_to_plain_spans_without_panicking() {
        let spans = highlight_lines("not-a-real-language", "hello world\nsecond");
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0],
            vec![HighlightSpan {
                range: 0..11,
                role: SyntaxRole::Plain,
            }]
        );
    }

    #[test]
    fn capture_prefixes_map_to_roles() {
        assert_eq!(
            SyntaxRole::from_capture("keyword.control"),
            SyntaxRole::Keyword
        );
        assert_eq!(
            SyntaxRole::from_capture("string.escape"),
            SyntaxRole::String
        );
        assert_eq!(SyntaxRole::from_capture("string.regex"), SyntaxRole::Regex);
        assert_eq!(SyntaxRole::from_capture("comment.doc"), SyntaxRole::Comment);
        assert_eq!(
            SyntaxRole::from_capture("type.builtin"),
            SyntaxRole::TypeName
        );
        assert_eq!(
            SyntaxRole::from_capture("function.method"),
            SyntaxRole::Function
        );
        assert_eq!(SyntaxRole::from_capture("number"), SyntaxRole::Constant);
        assert_eq!(
            SyntaxRole::from_capture("constant.builtin"),
            SyntaxRole::Constant
        );
        assert_eq!(
            SyntaxRole::from_capture("attribute.jsx"),
            SyntaxRole::Property
        );
        assert_eq!(
            SyntaxRole::from_capture("operator"),
            SyntaxRole::Punctuation
        );
        assert_eq!(
            SyntaxRole::from_capture("punctuation.bracket"),
            SyntaxRole::Punctuation
        );
        assert_eq!(SyntaxRole::from_capture("regexp"), SyntaxRole::Regex);
        assert_eq!(SyntaxRole::from_capture("variable"), SyntaxRole::Plain);
    }
}
