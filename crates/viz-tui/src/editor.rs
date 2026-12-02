//! The prompt editor: multi-line text with a grapheme cursor, Emacs-style
//! editing, prompt history, and collapsed large pastes.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

/// Pastes with more lines than this are shown as a marker and expanded when
/// the prompt is submitted.
const PASTE_COLLAPSE_LINES: usize = 10;
/// Remembered prompts.
const HISTORY_LIMIT: usize = 200;

#[derive(Debug, Default)]
pub struct Editor {
    text: String,
    /// Byte offset, always on a grapheme boundary.
    cursor: usize,
    /// Display column kept across vertical moves.
    goal: Option<usize>,
    history: Vec<String>,
    /// Index into `history` while browsing it.
    browsing: Option<usize>,
    /// The unsent text saved when browsing started.
    stash: String,
    /// Bodies of collapsed pastes, by marker number minus one.
    pastes: Vec<String>,
}

/// Which completion sigil starts the token at the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Leading `/command`.
    Command,
    /// `@file` mention.
    File,
    /// `$skill` mention.
    Skill,
    /// `^model[:thinking]` mention.
    Model,
    /// `&thread` or `&task` mention.
    Thread,
}

impl Trigger {
    pub const fn sigil(self) -> char {
        match self {
            Self::Command => '/',
            Self::File => '@',
            Self::Skill => '$',
            Self::Model => '^',
            Self::Thread => '&',
        }
    }
}

/// Active completion token at the editor cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token<'a> {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub query: &'a str,
}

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
        self.cursor = self.text.len();
        self.goal = None;
    }

    pub fn clear(&mut self) {
        self.set_text(String::new());
        self.pastes.clear();
        self.browsing = None;
    }

    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.goal = None;
        self.browsing = None;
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
        self.text.replace_range(range.clone(), text);
        self.cursor = range.start + text.len();
        self.goal = None;
    }

    /// Applies a replacement and moves the cursor to `cursor` (clamped to a
    /// valid UTF-8 boundary).
    pub fn apply_replacement(&mut self, range: Range<usize>, text: &str, cursor: usize) {
        self.text.replace_range(range, text);
        self.cursor = self.text.floor_char_boundary(cursor.min(self.text.len()));
        self.goal = None;
        self.browsing = None;
    }

    /// Takes the prompt with pastes expanded and records it in history.
    pub fn submit(&mut self) -> String {
        let shown = std::mem::take(&mut self.text);
        let mut text = shown.clone();
        for (index, paste) in self.pastes.iter().enumerate().rev() {
            let marker_prefix = format!("[paste #{} +", index + 1);
            if let Some(start) = text.find(&marker_prefix)
                && let Some(len) = text[start..].find(" lines]")
            {
                text.replace_range(start..start + len + " lines]".len(), paste);
            }
        }
        if !shown.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
            if self.history.len() > HISTORY_LIMIT {
                self.history.remove(0);
            }
        }
        self.clear();
        text
    }

    pub fn backspace(&mut self) {
        if let Some(previous) = self.previous_boundary() {
            self.text.replace_range(previous..self.cursor, "");
            self.cursor = previous;
        }
        self.goal = None;
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.text.replace_range(self.cursor..next, "");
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
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.goal = None;
    }

    pub fn delete_word_forward(&mut self) {
        let end = self.word_end();
        self.text.replace_range(self.cursor..end, "");
        self.goal = None;
    }

    pub fn kill_to_line_start(&mut self) {
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
        let start = if start == self.cursor && start > 0 {
            start - 1
        } else {
            start
        };
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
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
        self.text.replace_range(self.cursor..end, "");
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
                self.stash = std::mem::take(&mut self.text);
                self.history.len() - 1
            }
            Some(0) => return,
            Some(index) => index - 1,
        };
        self.browsing = Some(index);
        self.text.clone_from(&self.history[index]);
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
            self.text = std::mem::take(&mut self.stash);
        }
        self.cursor = self.text.len();
        self.goal = None;
    }

    /// The active `/`, `@`, `$`, `^`, or `&` completion token at the cursor.
    ///
    /// Suppresses filesystem paths (`/usr/bin`), quoted `@"` tokens, and
    /// currency amounts (`$100`, `$€`) so literal text isn't hijacked.
    pub fn completion_token(&self) -> Option<Token<'_>> {
        let before = &self.text[..self.cursor];
        let start = before.rfind(char::is_whitespace).map_or(0, |at| {
            at + before[at..].chars().next().map_or(1, char::len_utf8)
        });
        let end = self.text[self.cursor..]
            .find(char::is_whitespace)
            .map_or(self.text.len(), |at| self.cursor + at);
        let word = &self.text[start..end];
        let mut chars = word.chars();
        let sigil = chars.next()?;
        if self.cursor < start + sigil.len_utf8() {
            return None;
        }
        let query = chars.as_str();
        let trigger = match sigil {
            '/' if start == 0 && !query.contains('/') => Trigger::Command,
            '@' if !word.starts_with("@\"") => Trigger::File,
            '$' if !query.starts_with(|ch: char| ch.is_numeric() || is_currency_symbol(ch)) => {
                Trigger::Skill
            }
            '^' => Trigger::Model,
            '&' => Trigger::Thread,
            _ => return None,
        };
        Some(Token {
            trigger,
            range: start..end,
            query,
        })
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

/// Unicode general category `Sc` (currency symbols), so `$€` or `$£` doesn't
/// trigger skill completion.
const fn is_currency_symbol(ch: char) -> bool {
    matches!(
        ch,
        '$' | '\u{a2}'..='\u{a5}'
            | '\u{58f}'
            | '\u{60b}'
            | '\u{7fe}'..='\u{7ff}'
            | '\u{9f2}'..='\u{9f3}'
            | '\u{9fb}'
            | '\u{af1}'
            | '\u{bf9}'
            | '\u{e3f}'
            | '\u{17db}'
            | '\u{20a0}'..='\u{20c0}'
            | '\u{a838}'
            | '\u{fdfc}'
            | '\u{fe69}'
            | '\u{ff04}'
            | '\u{ffe0}'..='\u{ffe1}'
            | '\u{ffe5}'..='\u{ffe6}'
            | '\u{11fdd}'..='\u{11fe0}'
            | '\u{1e2ff}'
            | '\u{1ecb0}'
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
                trigger: Trigger::Command,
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
