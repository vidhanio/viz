//! Plain, non-modal composer over `tui-textarea-2` with standard editing keys
//! and an external `$VISUAL`/`$EDITOR` handoff shortcut.

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tui_textarea::{Input, TextArea, WrapMode};

use crate::text;

/// Result of feeding one key or paste to the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerEvent {
    Handled,
    Edited,
    Submit,
}

/// Plain text composer state.
#[derive(Debug)]
pub struct Composer {
    textarea: TextArea<'static>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

impl Composer {
    #[must_use]
    pub fn new() -> Self {
        let mut textarea = TextArea::default();
        textarea.set_wrap_mode(WrapMode::WordOrGlyph);
        textarea.set_min_rows(1);
        textarea.set_max_rows(8);
        textarea.set_undo_coalescing(true);
        textarea.set_tab_length(2);
        textarea.set_placeholder_text("Type a message · Enter send · Shift+Enter newline");
        Self { textarea }
    }

    #[must_use]
    pub fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    pub fn set_text(&mut self, text: &str) {
        let lines: Vec<String> = text::sanitize_content(text)
            .split('\n')
            .map(ToOwned::to_owned)
            .collect();
        let row = lines.len().saturating_sub(1);
        let col = lines[row].chars().count();
        self.textarea.set_lines(lines, (row, col));
    }

    pub fn clear(&mut self) {
        self.set_text("");
    }

    /// Replaces composer content while keeping the caret's coordinates relative
    /// to the user's live edit.
    pub fn replace_text_keeping_caret(&mut self, text: &str) {
        let (row, col) = self.textarea.cursor();
        let lines: Vec<String> = text::sanitize_content(text)
            .split('\n')
            .map(ToOwned::to_owned)
            .collect();
        let row = row.min(lines.len().saturating_sub(1));
        let col = col.min(lines[row].chars().count());
        self.textarea.set_lines(lines, (row, col));
    }

    #[must_use]
    pub fn caret_byte(&self) -> usize {
        let (row, col) = self.textarea.cursor();
        self.textarea
            .lines()
            .iter()
            .take(row)
            .map(|line| line.len() + 1)
            .sum::<usize>()
            + self.textarea.lines()[row]
                .char_indices()
                .nth(col)
                .map_or_else(|| self.textarea.lines()[row].len(), |(byte, _)| byte)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerEvent {
        if key.kind == KeyEventKind::Release {
            return ComposerEvent::Handled;
        }
        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                self.textarea.insert_newline();
                return ComposerEvent::Edited;
            }
            return ComposerEvent::Submit;
        }
        changed(self.textarea.input(Input::from(key)))
    }

    pub fn handle_paste(&mut self, text: &str) -> ComposerEvent {
        let sanitized = text::sanitize_content(text);
        if sanitized.is_empty() {
            return ComposerEvent::Handled;
        }
        changed(self.textarea.insert_str(sanitized))
    }

    pub fn replace_byte_range(&mut self, range: Range<usize>, replacement: &str) -> bool {
        let text = self.text();
        if range.start > range.end || range.end > text.len() {
            return false;
        }
        jump(&mut self.textarea, byte_to_char_pos(&text, range.start));
        self.textarea.cancel_selection();
        let mut changed = if range.start < range.end {
            self.textarea.start_selection();
            jump(&mut self.textarea, byte_to_char_pos(&text, range.end));
            self.textarea.cut()
        } else {
            false
        };
        changed |= self
            .textarea
            .insert_str(text::sanitize_content(replacement));
        changed
    }

    pub(crate) const fn area(&self) -> &TextArea<'static> {
        &self.textarea
    }

    pub(crate) const fn area_mut(&mut self) -> &mut TextArea<'static> {
        &mut self.textarea
    }
}

const fn changed(edited: bool) -> ComposerEvent {
    if edited {
        ComposerEvent::Edited
    } else {
        ComposerEvent::Handled
    }
}

fn jump(area: &mut TextArea<'static>, pos: (usize, usize)) {
    area.move_cursor(tui_textarea::CursorMove::Jump(
        u16::try_from(pos.0).unwrap_or(u16::MAX),
        u16::try_from(pos.1).unwrap_or(u16::MAX),
    ));
}

fn byte_to_char_pos(text: &str, byte: usize) -> (usize, usize) {
    let mut byte = byte.min(text.len());
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    let before = &text[..byte];
    let row = before.bytes().filter(|&byte| byte == b'\n').count();
    let col = before
        .rsplit('\n')
        .next()
        .map_or(0, |line| line.chars().count());
    (row, col)
}
