//! Shared `nucleo-matcher` fuzzy ranker and case-insensitive comparator.
//!
//! Used across pickers, palettes, sidebar filters, and composer completions so
//! the same query matches and orders results identically in every client.

use std::{cell::RefCell, cmp::Ordering};

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};

/// Thread-local scratch space for `nucleo_matcher::Matcher` (each `Matcher`
/// allocates large dynamic-programming matrices that `nucleo-matcher` expects
/// callers to reuse across queries).
struct MatcherScratch {
    default: Matcher,
    paths: Matcher,
    buf: Vec<char>,
}

thread_local! {
    static SCRATCH: RefCell<MatcherScratch> = RefCell::new(MatcherScratch {
        default: Matcher::new(Config::DEFAULT),
        paths: Matcher::new(Config::DEFAULT.match_paths()),
        buf: Vec::new(),
    });
}

/// Zero-allocation Unicode case-folded string comparison equivalent to
/// `left.to_lowercase().cmp(&right.to_lowercase())` for `sort_by` comparators.
#[must_use]
pub fn cmp_ignore_case(left: &str, right: &str) -> Ordering {
    left.chars()
        .flat_map(char::to_lowercase)
        .cmp(right.chars().flat_map(char::to_lowercase))
}

/// Single-pass fuzzy ranker backed by `nucleo-matcher` (smart case and
/// Unicode normalization, whitespace-separated terms all required).
///
/// An empty query matches everything with score `0` and never touches the
/// matcher's scratch buffers.
#[derive(Debug)]
pub struct FuzzyRanker {
    active: bool,
    match_paths: bool,
    pattern: Pattern,
}

impl FuzzyRanker {
    /// Ranks against `query`; `match_paths` favors path-segment boundaries.
    #[must_use]
    pub fn new(query: &str, match_paths: bool) -> Self {
        let trimmed = query.trim();
        let active = !trimmed.is_empty();
        Self {
            active,
            match_paths,
            pattern: Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart),
        }
    }

    /// Whether the query is blank (everything matches equally).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.active
    }

    /// Score of `candidate`, higher is better; `None` when it doesn't match.
    #[must_use]
    pub fn score(&self, candidate: &str) -> Option<u32> {
        if !self.active {
            return Some(0);
        }
        SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let MatcherScratch {
                default,
                paths,
                buf,
            } = &mut *scratch;
            buf.clear();
            let haystack = Utf32Str::new(candidate, buf);
            let matcher = if self.match_paths { paths } else { default };
            self.pattern.score(haystack, matcher)
        })
    }

    /// Best score across `candidates` (e.g. a name, then its path).
    #[must_use]
    pub fn best<'a>(&self, candidates: impl IntoIterator<Item = &'a str>) -> Option<u32> {
        candidates
            .into_iter()
            .filter_map(|candidate| self.score(candidate))
            .max()
    }
}
