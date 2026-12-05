//! The prompt editor: multi-line text with a grapheme cursor, Emacs-style
//! editing, prompt history, and collapsed large pastes.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;
use viz_client::{
    core::{DraftData, DraftPill, PillRef},
    protocol::PromptRef,
};

/// Pastes with more lines than this are shown as a marker and expanded when
/// the prompt is submitted.
const PASTE_COLLAPSE_LINES: usize = 10;
/// Remembered prompts.
const HISTORY_LIMIT: usize = 200;

#[derive(Debug, Default)]
pub struct Editor {
    text: String,
    pills: Vec<DraftPill>,
    /// Byte offset, always on a grapheme boundary.
    cursor: usize,
    /// Display column kept across vertical moves.
    goal: Option<usize>,
    history: Vec<String>,
    /// Index into `history` while browsing it.
    browsing: Option<usize>,
    /// The unsent text saved when browsing started.
    stash: DraftData,
    /// Bodies of collapsed pastes, by marker number minus one.
    pastes: Vec<String>,
}

pub use viz_client::completion::{CompletionKind as Trigger, CompletionToken as Token};

/// The editor wrapped to a width.
#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    /// Byte ranges of the visual rows.
    pub rows: Vec<Range<usize>>,
    /// Cursor row and display column.
    pub cursor: (usize, usize),
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the text and puts the cursor at the end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.pills.clear();
        self.cursor = self.text.len();
        self.goal = None;
    }

    pub fn set_draft(&mut self, draft: DraftData) {
        if self.text != draft.text {
            self.set_text(draft.text);
        }
        self.pills = draft.pills;
        self.pastes.clear();
        self.browsing = None;
    }

    /// Keeps references inside unchanged spans when an external editor
    /// returns the whole buffer instead of individual edits.
    pub fn apply_external_edit(&mut self, text: String) {
        if self.pills.is_empty() {
            self.set_text(text);
            return;
        }
        let byte_offsets = |value: &str| {
            value
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(value.len()))
                .collect::<Vec<_>>()
        };
        let old = byte_offsets(&self.text);
        let new = byte_offsets(&text);
        let diff = similar::TextDiff::from_chars(&self.text, &text);
        let edits = diff
            .ops()
            .iter()
            .rev()
            .filter(|op| op.tag() != similar::DiffTag::Equal)
            .map(|op| {
                let from = op.old_range();
                let to = op.new_range();
                (
                    old[from.start]..old[from.end],
                    &text[new[to.start]..new[to.end]],
                )
            })
            .collect::<Vec<_>>();
        for (range, replacement) in edits {
            self.replace(range, replacement);
        }
        self.cursor = self.text.len();
    }

    pub fn draft(&self) -> DraftData {
        DraftData {
            text: self.text.clone(),
            pills: self.pills.clone(),
            ..DraftData::default()
        }
    }

    pub fn mention_ranges(&self) -> Vec<Range<usize>> {
        self.pills.iter().map(|pill| pill.range.clone()).collect()
    }

    pub fn clear_references(&mut self) {
        self.pills.clear();
        self.stash.pills.clear();
    }

    pub fn clear(&mut self) {
        self.set_text(String::new());
        self.pastes.clear();
        self.browsing = None;
    }

    pub fn insert(&mut self, text: &str) {
        self.replace(self.cursor..self.cursor, text);
    }

    /// Inserts pasted text, collapsing a long paste into a marker.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines = text.lines().count();
        if lines > PASTE_COLLAPSE_LINES {
            self.pastes.push(text);
            let marker = format!("[paste #{} +{lines} lines]", self.pastes.len());
            self.insert(&marker);
        } else {
            self.insert(&text);
        }
    }

    /// Replaces a byte range, putting the cursor after the replacement.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let cursor = range.start + text.len();
        self.apply_replacement(range, text, cursor);
    }

    pub fn replace_with_reference(
        &mut self,
        range: Range<usize>,
        label: &str,
        target: PromptRef,
        trailing_space: bool,
    ) {
        let start = range.start;
        self.replace(range, &viz_client::pill::editor_text(&target, label));
        let end = self.cursor;
        if trailing_space {
            self.insert(" ");
        }
        let index = self.pills.partition_point(|pill| pill.range.start < start);
        self.pills.insert(
            index,
            DraftPill {
                range: start..end,
                reference: PillRef::new(target),
            },
        );
    }

    /// Applies a replacement and moves the cursor to `cursor` (clamped to a
    /// valid UTF-8 boundary).
    pub fn apply_replacement(&mut self, range: Range<usize>, text: &str, cursor: usize) {
        self.pills.retain_mut(|pill| {
            if pill.range.end <= range.start {
                true
            } else if pill.range.start >= range.end {
                // The old range ends at or before this pill, so this cannot
                // underflow.
                pill.range.start = pill.range.start - range.len() + text.len();
                pill.range.end = pill.range.end - range.len() + text.len();
                true
            } else {
                false
            }
        });
        self.text.replace_range(range, text);
        self.cursor = self.text.floor_char_boundary(cursor.min(self.text.len()));
        self.goal = None;
        self.browsing = None;
    }

    /// Takes the prompt with pastes expanded and records it in history.
    pub fn submit(&mut self) -> String {
        self.submit_draft().text
    }

    pub fn submit_draft(&mut self) -> DraftData {
        let remember = !self.text.trim().is_empty();
        let pastes = std::mem::take(&mut self.pastes);
        for (index, paste) in pastes.iter().enumerate().rev() {
            let marker_prefix = format!("[paste #{} +", index + 1);
            if let Some(start) = self.text.find(&marker_prefix)
                && let Some(len) = self.text[start..].find(" lines]")
            {
                self.replace(start..start + len + " lines]".len(), paste);
            }
        }
        if remember && self.history.last() != Some(&self.text) {
            self.history.push(self.text.clone());
            if self.history.len() > HISTORY_LIMIT {
                self.history.remove(0);
            }
        }
        let draft = DraftData {
            text: std::mem::take(&mut self.text),
            pills: std::mem::take(&mut self.pills),
            ..DraftData::default()
        };
        self.clear();
        draft
    }

    pub fn backspace(&mut self) {
        if let Some(previous) = self.previous_boundary() {
            self.replace(previous..self.cursor, "");
        }
        self.goal = None;
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.replace(self.cursor..next, "");
        }
        self.goal = None;
    }

    pub fn left(&mut self) {
        if let Some(previous) = self.previous_boundary() {
            self.cursor = previous;
        }
        self.goal = None;
    }

    pub fn right(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
        self.goal = None;
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start();
        self.goal = None;
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_end();
        self.goal = None;
    }

    pub fn line_start(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
        self.goal = None;
    }

    pub fn line_end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at);
        self.goal = None;
    }

    pub fn delete_word_back(&mut self) {
        let start = self.word_start();
        self.replace(start..self.cursor, "");
        self.goal = None;
    }

    pub fn delete_word_forward(&mut self) {
        let end = self.word_end();
        self.replace(self.cursor..end, "");
        self.goal = None;
    }

    pub fn kill_to_line_start(&mut self) {
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
        let start = if start == self.cursor && start > 0 {
            start - 1
        } else {
            start
        };
        self.replace(start..self.cursor, "");
        self.goal = None;
    }

    pub fn kill_to_line_end(&mut self) {
        let end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at);
        let end = if end == self.cursor && end < self.text.len() {
            end + 1
        } else {
            end
        };
        self.replace(self.cursor..end, "");
        self.goal = None;
    }

    /// Moves up one visual row. Returns `false` on the first row, where the
    /// caller browses history instead.
    pub fn up(&mut self, width: usize) -> bool {
        self.vertical(width, -1)
    }

    /// Moves down one visual row. Returns `false` on the last row.
    pub fn down(&mut self, width: usize) -> bool {
        self.vertical(width, 1)
    }

    /// Starts with prompts saved by earlier sessions, oldest first.
    pub fn load_history(&mut self, mut history: Vec<String>) {
        history.drain(..history.len().saturating_sub(HISTORY_LIMIT));
        self.history = history;
    }

    /// Replaces the text with the previous prompt in history.
    pub fn history_previous(&mut self) {
        let index = match self.browsing {
            None if self.history.is_empty() => return,
            None => {
                self.stash = DraftData {
                    text: std::mem::take(&mut self.text),
                    pills: std::mem::take(&mut self.pills),
                    ..DraftData::default()
                };
                self.history.len() - 1
            }
            Some(0) => return,
            Some(index) => index - 1,
        };
        self.browsing = Some(index);
        self.text.clone_from(&self.history[index]);
        self.pills.clear();
        self.cursor = self.text.len();
        self.goal = None;
    }

    /// Replaces the text with the next prompt in history, or the stash.
    pub fn history_next(&mut self) {
        let Some(index) = self.browsing else {
            return;
        };
        if index + 1 < self.history.len() {
            self.browsing = Some(index + 1);
            self.text.clone_from(&self.history[index + 1]);
        } else {
            self.browsing = None;
            let stash = std::mem::take(&mut self.stash);
            self.text = stash.text;
            self.pills = stash.pills;
        }
        self.cursor = self.text.len();
        self.goal = None;
    }

    /// The active `/`, `@`, `$`, `^`, or `&` completion token at the cursor.
    ///
    /// Suppresses filesystem paths (`/usr/bin`), quoted `@"` tokens, and
    /// currency amounts (`$100`, `$€`) so literal text isn't hijacked.
    pub fn completion_token(&self) -> Option<Token<'_>> {
        let mut token = viz_client::completion::token_at(&self.text, self.cursor)?;
        if token.trigger == Trigger::Slash && token.range.start != 0 {
            return None;
        }
        token.query = &self.text[token.range.start + 1..token.range.end];
        Some(token)
    }

    /// Wraps the text to `width` display columns.
    pub fn layout(&self, width: usize) -> Layout {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        let mut offset = 0;
        for line in self.text.split('\n') {
            let mut start = offset;
            let mut column = 0;
            for (at, grapheme) in line.grapheme_indices(true) {
                let at = offset + at;
                let grapheme_width = grapheme.width();
                if column + grapheme_width > width && column > 0 {
                    rows.push(start..at);
                    start = at;
                    column = 0;
                }
                if at == self.cursor {
                    cursor = (rows.len(), column);
                }
                column += grapheme_width;
            }
            let end = offset + line.len();
            if end == self.cursor {
                if column >= width {
                    rows.push(start..end);
                    start = end;
                    column = 0;
                }
                cursor = (rows.len(), column);
            }
            rows.push(start..end);
            offset = end + 1;
        }
        Layout { rows, cursor }
    }

    fn vertical(&mut self, width: usize, step: isize) -> bool {
        let layout = self.layout(width);
        let (row, column) = layout.cursor;
        let Some(target) = row
            .checked_add_signed(step)
            .filter(|row| *row < layout.rows.len())
        else {
            return false;
        };
        let goal = *self.goal.get_or_insert(column);
        let range = layout.rows[target].clone();
        let mut at = range.start;
        let mut used = 0;
        for (offset, grapheme) in self.text[range.clone()].grapheme_indices(true) {
            let grapheme_width = grapheme.width();
            if used + grapheme_width > goal {
                break;
            }
            used += grapheme_width;
            at = range.start + offset + grapheme.len();
        }
        self.cursor = at;
        true
    }

    fn previous_boundary(&self) -> Option<usize> {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(at, _)| at)
    }

    fn next_boundary(&self) -> Option<usize> {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map(|grapheme| self.cursor + grapheme.len())
    }

    fn word_start(&self) -> usize {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        trimmed
            .rfind(|ch: char| ch.is_whitespace() || is_separator(ch))
            .map_or(0, |at| {
                let ch_len = trimmed[at..].chars().next().map_or(1, char::len_utf8);
                if at + ch_len == trimmed.len() {
                    at
                } else {
                    at + ch_len
                }
            })
    }

    fn word_end(&self) -> usize {
        let after = &self.text[self.cursor..];
        let skipped = after.len() - after.trim_start().len();
        let rest = &after[skipped..];
        let word = rest
            .find(|ch: char| ch.is_whitespace() || is_separator(ch))
            .map_or(rest.len(), |at| at.max(1));
        self.cursor + skipped + word
    }
}

const fn is_separator(ch: char) -> bool {
    matches!(
        ch,
        '/' | '.' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '-'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::default();
        editor.set_text(text);
        editor
    }

    #[test]
    fn layout_wraps_and_places_the_cursor() {
        let editor = editor("abcdef\nxy");
        let layout = editor.layout(4);
        assert_eq!(layout.rows, [0..4, 4..6, 7..9]);
        assert_eq!(layout.cursor, (2, 2));
    }

    #[test]
    fn layout_moves_a_full_row_cursor_to_the_next_row() {
        let layout = editor("abcd").layout(4);
        assert_eq!(layout.rows, [0..4, 4..4]);
        assert_eq!(layout.cursor, (1, 0));
    }

    #[test]
    fn vertical_moves_keep_the_goal_column() {
        let mut editor = editor("hello\nhi\nworld");
        assert!(editor.up(80));
        assert_eq!(editor.cursor(), 8);
        assert!(editor.up(80));
        assert_eq!(editor.cursor(), 5);
        assert!(!editor.up(80));
    }

    #[test]
    fn words_are_deleted_back_to_separators() {
        let mut editor = editor("open src/main.rs");
        editor.delete_word_back();
        assert_eq!(editor.text(), "open src/main.");
        editor.delete_word_back();
        editor.delete_word_back();
        assert_eq!(editor.text(), "open src/");
    }

    #[test]
    fn long_pastes_collapse_and_expand_on_submit() {
        let mut editor = Editor::default();
        editor.insert("see ");
        let body = (0..12)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        editor.paste(&body);
        assert_eq!(editor.text(), "see [paste #1 +12 lines]");
        assert_eq!(editor.submit(), format!("see {body}"));
        assert!(editor.is_empty());
    }

    #[test]
    fn history_restores_the_unsent_text() {
        let mut editor = Editor::default();
        editor.insert("first");
        editor.submit();
        editor.insert("draft");
        editor.history_previous();
        assert_eq!(editor.text(), "first");
        editor.history_next();
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn queries_follow_the_cursor() {
        assert_eq!(
            editor("/mod").completion_token(),
            Some(Token {
                trigger: Trigger::Slash,
                range: 0..4,
                query: "mod",
            })
        );
        assert_eq!(editor("/model x").completion_token(), None);
        assert_eq!(editor("/usr/bin").completion_token(), None);
        assert_eq!(
            editor("look at @src/ma").completion_token(),
            Some(Token {
                trigger: Trigger::File,
                range: 8..15,
                query: "src/ma",
            })
        );
        assert_eq!(editor("@\"quoted\"").completion_token(), None);
        assert_eq!(
            editor("run $rev").completion_token(),
            Some(Token {
                trigger: Trigger::Skill,
                range: 4..8,
                query: "rev",
            })
        );
        assert_eq!(editor("costs $100").completion_token(), None);
        assert_eq!(editor("costs $€").completion_token(), None);
        assert_eq!(
            editor("ask ^opus:high").completion_token(),
            Some(Token {
                trigger: Trigger::Model,
                range: 4..14,
                query: "opus:high",
            })
        );
        assert_eq!(
            editor("see &fix").completion_token(),
            Some(Token {
                trigger: Trigger::Thread,
                range: 4..8,
                query: "fix",
            })
        );
    }
}
