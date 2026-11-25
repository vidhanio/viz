//! The one search ranker every list uses (palette, pickers, sidebar filter,
//! project settings, model picker, and composer completions), so the same
//! query matches and orders results the same way everywhere.

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};

/// Single-pass fuzzy ranker backed by `nucleo-matcher` (smart case and
/// Unicode normalization, whitespace-separated terms all required).
///
/// An empty query matches everything with score `0` and never builds the
/// matcher's buffers.
pub struct FuzzyRanker {
    matcher: Option<Matcher>,
    pattern: Pattern,
    buf: Vec<char>,
}

impl FuzzyRanker {
    /// Ranks against `query`; `match_paths` favors path-segment boundaries.
    #[must_use]
    pub fn new(query: &str, match_paths: bool) -> Self {
        let trimmed = query.trim();
        let matcher = (!trimmed.is_empty()).then(|| {
            Matcher::new(if match_paths {
                Config::DEFAULT.match_paths()
            } else {
                Config::DEFAULT
            })
        });
        Self {
            matcher,
            pattern: Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart),
            buf: Vec::new(),
        }
    }

    /// Whether the query is blank (everything matches equally).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.matcher.is_none()
    }

    /// Score of `candidate`, higher is better; `None` when it doesn't match.
    pub fn score(&mut self, candidate: &str) -> Option<u32> {
        let Some(matcher) = self.matcher.as_mut() else {
            return Some(0);
        };
        self.buf.clear();
        let haystack = Utf32Str::new(candidate, &mut self.buf);
        self.pattern.score(haystack, matcher)
    }

    /// Best score across `candidates` (e.g. a name, then its path).
    pub fn best<'a>(&mut self, candidates: impl IntoIterator<Item = &'a str>) -> Option<u32> {
        candidates
            .into_iter()
            .filter_map(|candidate| self.score(candidate))
            .max()
    }
}
