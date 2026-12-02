//! The terminal in inline mode with whole-transcript differential rendering.
//!
//! Each frame supplies the full wrapped document (transcript + live tail +
//! bottom chrome). The renderer compares it line-by-line against the previous
//! frame inside a synchronized update (mode 2026):
//! - **First render:** writes all rows sequentially without clearing prior
//!   scrollback.
//! - **In-viewport change:** moves the cursor to the first changed row and
//!   updates only the changed range, scrolling naturally on append and clearing
//!   trailing rows on shrink.
//! - **Resize, reset, or above-viewport change:** clears scrollback and the
//!   screen (`\x1b[3J\x1b[2J\x1b[H`) and re-renders the whole document
//!   atomically.

use std::{
    io::{self, Write as _},
    sync::Arc,
};

use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, MoveUp, SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    queue,
    style::{Attribute, SetAttribute, SetStyle},
    terminal::{
        self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, disable_raw_mode,
        enable_raw_mode,
    },
};
use ratatui::{
    backend::IntoCrossterm as _,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
};
use unicode_width::UnicodeWidthStr as _;

use super::osc::{self, Mark};

/// Semantic prompt marks (OSC 133) attached to a rendered row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    pub prompt_start: bool,
    pub output_start: bool,
    pub turn_end: bool,
}

/// One pre-rendered, wrapped terminal row, at most `width` display columns
/// wide.
#[derive(Debug, Clone)]
pub struct RenderedRow {
    /// Display width of the rendered cells, excluding trailing blanks.
    width: u16,
    /// OSC 133 marks emitted around this row.
    pub marks: Marks,
    /// ANSI-encoded row cells, ending with SGR reset when styled.
    bytes: Arc<[u8]>,
}

impl RenderedRow {
    /// An empty blank row.
    pub fn blank() -> Self {
        Self {
            width: 0,
            marks: Marks::default(),
            bytes: Arc::from([] as [u8; 0]),
        }
    }

    /// Plain text of the row with ANSI CSI escapes stripped, for tests.
    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        let text = std::str::from_utf8(&self.bytes).expect("utf-8 row");
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }
}

impl PartialEq for RenderedRow {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.marks == other.marks
            && (Arc::ptr_eq(&self.bytes, &other.bytes) || self.bytes == other.bytes)
    }
}

impl Eq for RenderedRow {}

/// Encodes already-wrapped `lines` (each at most `width` columns wide) into
/// [`RenderedRow`]s ready for differential comparison and output.
pub fn encode_rows(lines: &[Line<'_>], width: u16) -> Vec<RenderedRow> {
    if lines.is_empty() {
        return Vec::new();
    }
    if width == 0 {
        return lines.iter().map(|_| RenderedRow::blank()).collect();
    }
    let area = Rect::new(0, 0, width, 1);
    let mut buffer = Buffer::empty(area);
    let mut scratch = Vec::with_capacity(usize::from(width) * 2);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        buffer.reset();
        buffer.set_line(0, 0, line, width);
        scratch.clear();
        let row_width = write_row(&mut scratch, &buffer, 0).unwrap_or(0);
        out.push(RenderedRow {
            width: row_width,
            marks: Marks::default(),
            bytes: Arc::from(scratch.as_slice()),
        });
    }
    out
}

/// One full document frame: control sequences, wrapped rows, and cursor.
#[derive(Debug, Default)]
pub struct Frame {
    /// Position-independent sequences changed since the last frame.
    pub control: Vec<String>,
    /// Status sequences to re-emit if the frame performs a full clear and
    /// redraw, since re-emitting OSC 133;A resets terminal program status.
    pub reassert_control: Vec<String>,
    /// All wrapped rows of the document from top to bottom.
    pub rows: Vec<RenderedRow>,
    /// The cursor's document row and column, if shown.
    pub cursor: Option<(usize, u16)>,
    /// Force a full clear and redraw (e.g., after switching threads), unless
    /// nothing has been rendered yet.
    pub reset: bool,
}

#[derive(Debug)]
pub struct Terminal {
    screen: Screen,
    keyboard: bool,
}

impl Terminal {
    /// Enters raw mode with bracketed paste, focus reports, and, where the
    /// terminal supports it, the kitty keyboard protocol so modified Enter and
    /// Escape arrive unambiguously.
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        install_panic_hook();
        let keyboard = terminal::supports_keyboard_enhancement().unwrap_or(false);
        enable_modes(keyboard)?;
        let (width, height) = terminal::size()?;
        Ok(Self {
            screen: Screen::new(width, height),
            keyboard,
        })
    }

    pub const fn width(&self) -> u16 {
        self.screen.width
    }

    /// Records a new terminal size. The next [`Self::draw`] detects the size
    /// change and performs a synchronized clear and redraw.
    pub const fn resize(&mut self, width: u16, height: u16) {
        self.screen.resize(width, height);
    }

    /// Renders `frame` differentially into the terminal.
    pub fn draw(&mut self, frame: Frame) -> io::Result<()> {
        let mut out = Vec::with_capacity(16 * 1024);
        self.screen.render_into(frame, &mut out)?;
        if out.is_empty() {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()
    }

    /// Draws the final transcript (without bottom chrome), moves the cursor
    /// below it, emits farewell sequences, and restores terminal modes.
    pub fn leave(&mut self, final_rows: Vec<RenderedRow>, farewell: &[String]) -> io::Result<()> {
        let mut out = Vec::with_capacity(4 * 1024);
        self.screen.finish_into(final_rows, farewell, &mut out)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        drop(stdout);
        disable_modes(self.keyboard)
    }

    /// Hands the terminal to another program, such as an editor, until
    /// [`Self::resume`].
    pub fn suspend(&mut self) -> io::Result<()> {
        let mut out = Vec::with_capacity(256);
        self.screen.suspend_into(&mut out)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        drop(stdout);
        disable_modes(self.keyboard)
    }

    /// Takes the terminal back after [`Self::suspend`]. The next frame forces
    /// a clean full redraw in case the external program touched the screen.
    pub fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        enable_modes(self.keyboard)?;
        let (width, height) = terminal::size()?;
        self.screen.resize(width, height);
        self.screen.force_full = self.screen.max_lines_rendered > 0;
        Ok(())
    }
}

/// Pure differential rendering state machine, decoupled from stdout for tests.
#[derive(Debug)]
struct Screen {
    width: u16,
    height: u16,
    previous_lines: Vec<RenderedRow>,
    previous_width: u16,
    previous_height: u16,
    /// Document line index where the terminal's hardware cursor currently sits.
    hardware_cursor_row: usize,
    /// Last applied cursor state (`Some((row, col))` when visible, `None` when
    /// hidden), used to skip redundant writes on no-op frames.
    last_cursor: Option<(usize, u16)>,
    /// High-water mark of lines rendered since the last full clear.
    max_lines_rendered: usize,
    /// Force a full clear + redraw on the next frame (e.g., after `resume`).
    force_full: bool,
}

impl Screen {
    const fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            previous_lines: Vec::new(),
            previous_width: width,
            previous_height: height,
            hardware_cursor_row: 0,
            last_cursor: None,
            max_lines_rendered: 0,
            force_full: false,
        }
    }

    const fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    fn render_into(&mut self, frame: Frame, out: &mut Vec<u8>) -> io::Result<()> {
        let height = usize::from(self.height.max(1));
        let width = self.width;
        let first_render = self.max_lines_rendered == 0 && self.previous_lines.is_empty();
        let resized =
            !first_render && (width != self.previous_width || self.height != self.previous_height);

        let viewport_top = self.max_lines_rendered.saturating_sub(height);
        let first_changed = if first_render || frame.reset || self.force_full || resized {
            None
        } else {
            let common = self.previous_lines.len().min(frame.rows.len());
            (0..common)
                .find(|&i| self.previous_lines[i] != frame.rows[i])
                .or_else(|| (self.previous_lines.len() != frame.rows.len()).then_some(common))
        };

        if !first_render
            && !frame.reset
            && !self.force_full
            && !resized
            && first_changed.is_none()
            && frame.cursor == self.last_cursor
            && frame.control.is_empty()
        {
            return Ok(());
        }

        queue!(out, BeginSynchronizedUpdate)?;

        let full_rerender = if first_render {
            write_all_rows(&frame.rows, out);
            let cursor_row = frame.rows.len().saturating_sub(1);
            self.max_lines_rendered = frame.rows.len();
            self.position_cursor(cursor_row, frame.rows.len(), frame.cursor, out)?;
            self.force_full = false;
            false
        } else if frame.reset || self.force_full || resized {
            self.full_render(&frame.rows, frame.cursor, out)?;
            true
        } else {
            match first_changed {
                None => {
                    if frame.cursor != self.last_cursor {
                        self.position_cursor(
                            self.hardware_cursor_row,
                            frame.rows.len(),
                            frame.cursor,
                            out,
                        )?;
                    }
                    false
                }
                Some(first)
                    if first < viewport_top
                        || (viewport_top > 0 && frame.rows.len() <= viewport_top) =>
                {
                    self.full_render(&frame.rows, frame.cursor, out)?;
                    true
                }
                Some(first) => {
                    self.diff_render(first, &frame.rows, frame.cursor, out)?;
                    false
                }
            }
        };

        self.previous_lines = frame.rows;
        self.previous_width = width;
        self.previous_height = self.height;

        if full_rerender {
            for seq in &frame.reassert_control {
                if !frame.control.contains(seq) {
                    out.extend_from_slice(seq.as_bytes());
                }
            }
        }
        for seq in &frame.control {
            out.extend_from_slice(seq.as_bytes());
        }
        queue!(out, EndSynchronizedUpdate)?;
        Ok(())
    }

    fn full_render(
        &mut self,
        rows: &[RenderedRow],
        cursor: Option<(usize, u16)>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        queue!(
            out,
            Clear(ClearType::Purge),
            Clear(ClearType::All),
            MoveTo(0, 0)
        )?;
        write_all_rows(rows, out);
        let cursor_row = rows.len().saturating_sub(1);
        self.max_lines_rendered = rows.len();
        self.force_full = false;
        self.position_cursor(cursor_row, rows.len(), cursor, out)
    }

    fn diff_render(
        &mut self,
        first: usize,
        rows: &[RenderedRow],
        cursor: Option<(usize, u16)>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        // Pure truncation: all remaining rows match, erase everything from
        // `first` down.
        if first == rows.len() {
            queue!(out, MoveToColumn(0))?;
            move_vertical(self.hardware_cursor_row, first, out)?;
            queue!(out, Clear(ClearType::FromCursorDown))?;
            return self.position_cursor(first, rows.len(), cursor, out);
        }

        let last = if rows.len() > self.previous_lines.len() {
            rows.len() - 1
        } else {
            (first..rows.len())
                .rev()
                .find(|&i| self.previous_lines[i] != rows[i])
                .unwrap_or(first)
        };

        // Appending past the last rendered line cannot use MoveDown (which
        // clamps at the bottom of the screen without scrolling); step onto
        // the last existing row and emit `\r\n` instead.
        let append_start = first == self.previous_lines.len() && first > 0;
        let target = if append_start { first - 1 } else { first };
        queue!(out, MoveToColumn(0))?;
        move_vertical(self.hardware_cursor_row, target, out)?;
        if append_start {
            out.extend_from_slice(b"\r\n");
        }

        for (offset, row) in rows[first..=last].iter().enumerate() {
            if offset > 0 {
                out.extend_from_slice(b"\r\n");
            }
            write_rendered_row(row, out);
            // Only clear to end of line when the row is strictly narrower than
            // the terminal; at exact width the cursor holds pending-wrap and
            // EL 0 would erase the last cell on VT100/xterm terminals.
            if row.width < self.width {
                queue!(out, Clear(ClearType::UntilNewLine))?;
            }
        }

        let mut cursor_row = last;
        self.max_lines_rendered = self.max_lines_rendered.max(rows.len());

        if rows.len() < self.previous_lines.len() {
            queue!(out, MoveToColumn(0))?;
            move_vertical(cursor_row, rows.len(), out)?;
            queue!(out, Clear(ClearType::FromCursorDown))?;
            cursor_row = rows.len();
        }

        self.position_cursor(cursor_row, rows.len(), cursor, out)
    }

    fn position_cursor(
        &mut self,
        cursor_row: usize,
        line_count: usize,
        desired: Option<(usize, u16)>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let height = usize::from(self.height.max(1));
        let viewport_top = self.max_lines_rendered.saturating_sub(height);
        let last_row = line_count.saturating_sub(1);
        let (target_row, target_col, show) = match desired {
            Some((row, col)) => (
                row.min(last_row).max(viewport_top),
                col.min(self.width.saturating_sub(1)),
                true,
            ),
            None => (last_row.max(viewport_top), 0, false),
        };
        // Return to column 0 before vertical motion to clear any pending wrap.
        queue!(out, MoveToColumn(0))?;
        move_vertical(cursor_row, target_row, out)?;
        if target_col > 0 {
            queue!(out, MoveToColumn(target_col))?;
        }
        if show {
            queue!(out, Show, SetCursorStyle::DefaultUserShape)?;
        } else {
            queue!(out, Hide)?;
        }
        self.hardware_cursor_row = target_row;
        self.last_cursor = desired;
        Ok(())
    }

    fn finish_into(
        &mut self,
        final_rows: Vec<RenderedRow>,
        farewell: &[String],
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        if self.max_lines_rendered > 0 || !self.previous_lines.is_empty() {
            self.render_into(
                Frame {
                    rows: final_rows,
                    ..Frame::default()
                },
                out,
            )?;
            if !self.previous_lines.is_empty() {
                let last = self.previous_lines.len() - 1;
                queue!(out, MoveToColumn(0))?;
                move_vertical(self.hardware_cursor_row, last, out)?;
                out.extend_from_slice(b"\r\n");
                self.hardware_cursor_row = last + 1;
            }
        }
        queue!(out, Show, SetCursorStyle::DefaultUserShape)?;
        for sequence in farewell {
            out.extend_from_slice(sequence.as_bytes());
        }
        Ok(())
    }

    fn suspend_into(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        if !self.previous_lines.is_empty() {
            let last = self.previous_lines.len() - 1;
            queue!(out, MoveToColumn(0))?;
            move_vertical(self.hardware_cursor_row, last, out)?;
            out.extend_from_slice(b"\r\n");
            self.hardware_cursor_row = last + 1;
        }
        queue!(out, Show, SetCursorStyle::DefaultUserShape)?;
        Ok(())
    }
}

fn write_all_rows(rows: &[RenderedRow], out: &mut Vec<u8>) {
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b"\r\n");
        }
        write_rendered_row(row, out);
    }
}

fn write_rendered_row(row: &RenderedRow, out: &mut Vec<u8>) {
    if row.marks.prompt_start {
        out.extend_from_slice(osc::mark_str(Mark::PromptStart).as_bytes());
    }
    out.extend_from_slice(&row.bytes);
    if row.marks.output_start {
        out.extend_from_slice(osc::mark_str(Mark::OutputStart).as_bytes());
    }
    if row.marks.turn_end {
        out.extend_from_slice(osc::mark_str(Mark::TurnEnd).as_bytes());
    }
}

fn move_vertical(from: usize, to: usize, out: &mut Vec<u8>) -> io::Result<()> {
    match to.cmp(&from) {
        std::cmp::Ordering::Less => {
            let up = u16::try_from(from - to).unwrap_or(u16::MAX);
            queue!(out, MoveUp(up))
        }
        std::cmp::Ordering::Greater => {
            let down = u16::try_from(to - from).unwrap_or(u16::MAX);
            queue!(out, MoveDown(down))
        }
        std::cmp::Ordering::Equal => Ok(()),
    }
}

/// Turns on bracketed paste, focus reports, and, where supported, the kitty
/// keyboard protocol so modified Enter and Escape arrive unambiguously.
fn enable_modes(keyboard: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    queue!(out, EnableBracketedPaste, EnableFocusChange)?;
    if keyboard {
        queue!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    out.flush()
}

/// Undoes [`enable_modes`] and leaves raw mode.
fn disable_modes(keyboard: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if keyboard {
        queue!(out, PopKeyboardEnhancementFlags)?;
    }
    queue!(out, DisableFocusChange, DisableBracketedPaste)?;
    out.flush()?;
    drop(out);
    disable_raw_mode()
}

/// Writes one row without trailing blanks, returning its display width.
fn write_row(out: &mut Vec<u8>, buffer: &Buffer, y: u16) -> io::Result<u16> {
    let width = buffer.area.width;
    let blank = |x: u16| {
        let cell = &buffer[(x, y)];
        cell.symbol() == " "
            && cell.bg == Color::Reset
            && !cell
                .modifier
                .intersects(Modifier::REVERSED | Modifier::UNDERLINED | Modifier::CROSSED_OUT)
    };
    let end = (0..width).rev().find(|&x| !blank(x)).map_or(0, |x| x + 1);
    let mut style = None;
    let mut x = 0;
    while x < end {
        let cell = &buffer[(x, y)];
        let skip = cell.symbol().width().max(1);
        let cell_style = (cell.fg, cell.bg, cell.modifier);
        if style != Some(cell_style) {
            queue!(
                out,
                SetAttribute(Attribute::Reset),
                SetStyle(
                    Style::new()
                        .fg(cell.fg)
                        .bg(cell.bg)
                        .add_modifier(cell.modifier)
                        .into_crossterm()
                )
            )?;
            style = Some(cell_style);
        }
        out.extend_from_slice(cell.symbol().as_bytes());
        x = x.saturating_add(u16::try_from(skip).unwrap_or(1));
    }
    if style.is_some() {
        queue!(out, SetAttribute(Attribute::Reset))?;
    }
    Ok(end)
}

/// Restores the terminal before a panic message prints, so it is readable.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut out = io::stdout();
        let _ = queue!(
            out,
            PopKeyboardEnhancementFlags,
            DisableFocusChange,
            DisableBracketedPaste,
            Show
        );
        let _ = out.write_all(b"\r\n");
        let _ = out.flush();
        let _ = disable_raw_mode();
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal VT100/xterm terminal simulator with scrollback and pending-wrap
    /// semantics to verify cursor math and rendered content across frames.
    struct SimTerm {
        width: usize,
        height: usize,
        scrollback: Vec<Vec<char>>,
        screen: Vec<Vec<char>>,
        row: usize,
        col: usize,
        pending_wrap: bool,
        cursor_visible: bool,
    }

    impl SimTerm {
        fn new(width: usize, height: usize) -> Self {
            Self {
                width,
                height,
                scrollback: Vec::new(),
                screen: vec![vec![' '; width]; height],
                row: 0,
                col: 0,
                pending_wrap: false,
                cursor_visible: true,
            }
        }

        fn resize(&mut self, width: usize, height: usize) {
            self.width = width;
            self.height = height;
            self.screen = vec![vec![' '; width]; height];
            self.row = self.row.min(height.saturating_sub(1));
            self.col = self.col.min(width.saturating_sub(1));
            self.pending_wrap = false;
        }

        fn feed(&mut self, bytes: &[u8]) {
            let text = std::str::from_utf8(bytes).expect("utf-8 output");
            let chars: Vec<char> = text.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                match chars[i] {
                    '\x1b' => {
                        i += 1;
                        if i >= chars.len() {
                            break;
                        }
                        match chars[i] {
                            '[' => {
                                i += 1;
                                let start = i;
                                while i < chars.len() && !('@'..='~').contains(&chars[i]) {
                                    i += 1;
                                }
                                if i >= chars.len() {
                                    break;
                                }
                                let params: String = chars[start..i].iter().collect();
                                let final_ch = chars[i];
                                self.csi(&params, final_ch);
                            }
                            ']' => {
                                i += 1;
                                while i + 1 < chars.len()
                                    && !(chars[i] == '\x1b' && chars[i + 1] == '\\')
                                {
                                    i += 1;
                                }
                                i += 1;
                            }
                            _ => {}
                        }
                    }
                    '\r' => {
                        self.col = 0;
                        self.pending_wrap = false;
                    }
                    '\n' => {
                        self.pending_wrap = false;
                        if self.row + 1 < self.height {
                            self.row += 1;
                        } else {
                            let top = self.screen.remove(0);
                            self.scrollback.push(top);
                            self.screen.push(vec![' '; self.width]);
                        }
                    }
                    ch => {
                        if self.pending_wrap {
                            self.col = 0;
                            self.pending_wrap = false;
                            if self.row + 1 < self.height {
                                self.row += 1;
                            } else {
                                let top = self.screen.remove(0);
                                self.scrollback.push(top);
                                self.screen.push(vec![' '; self.width]);
                            }
                        }
                        if self.col < self.width {
                            self.screen[self.row][self.col] = ch;
                        }
                        if self.col + 1 >= self.width {
                            // VT100 pending-wrap: cursor stays on last column.
                            self.col = self.width - 1;
                            self.pending_wrap = true;
                        } else {
                            self.col += 1;
                        }
                    }
                }
                i += 1;
            }
        }

        fn csi(&mut self, params: &str, final_ch: char) {
            if let Some(private) = params.strip_prefix('?') {
                match (private, final_ch) {
                    ("25", 'h') => self.cursor_visible = true,
                    ("25", 'l') => self.cursor_visible = false,
                    _ => {}
                }
                return;
            }
            let nums: Vec<usize> = params
                .split(';')
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse().ok())
                .collect();
            let first = nums.first().copied().unwrap_or(0);
            match final_ch {
                'A' => {
                    self.pending_wrap = false;
                    self.row = self.row.saturating_sub(first.max(1));
                }
                'B' => {
                    self.pending_wrap = false;
                    self.row = (self.row + first.max(1)).min(self.height - 1);
                }
                'G' => {
                    self.pending_wrap = false;
                    self.col = first.max(1).saturating_sub(1).min(self.width - 1);
                }
                'H' => {
                    self.pending_wrap = false;
                    let r = nums.first().copied().unwrap_or(1).max(1) - 1;
                    let c = nums.get(1).copied().unwrap_or(1).max(1) - 1;
                    self.row = r.min(self.height - 1);
                    self.col = c.min(self.width - 1);
                }
                'K' => {
                    // Simulate VT100 EL 0: clears from current column (which is
                    // width-1 if pending_wrap was left set!).
                    if first == 0 {
                        for c in self.col..self.width {
                            self.screen[self.row][c] = ' ';
                        }
                    }
                }
                'J' => match first {
                    0 => {
                        for c in self.col..self.width {
                            self.screen[self.row][c] = ' ';
                        }
                        for r in (self.row + 1)..self.height {
                            self.screen[r].fill(' ');
                        }
                    }
                    2 => {
                        for row in &mut self.screen {
                            row.fill(' ');
                        }
                    }
                    3 => self.scrollback.clear(),
                    _ => {}
                },
                _ => {}
            }
        }

        /// All lines in scrollback followed by visible screen, trimming
        /// trailing spaces per row and trailing empty screen rows.
        fn lines(&self) -> Vec<String> {
            let mut all: Vec<String> = self
                .scrollback
                .iter()
                .chain(&self.screen)
                .map(|row| row.iter().collect::<String>().trim_end().to_owned())
                .collect();
            while all.last().is_some_and(String::is_empty) {
                all.pop();
            }
            all
        }
    }

    fn rows(lines: &[&str], width: u16) -> Vec<RenderedRow> {
        let ratatui_lines: Vec<Line<'static>> = lines
            .iter()
            .map(|text| Line::from((*text).to_owned()))
            .collect();
        encode_rows(&ratatui_lines, width)
    }

    fn draw_step(
        screen: &mut Screen,
        sim: &mut SimTerm,
        lines: &[&str],
        cursor: Option<(usize, u16)>,
        reset: bool,
    ) -> String {
        let mut out = Vec::new();
        screen
            .render_into(
                Frame {
                    rows: rows(lines, screen.width),
                    cursor,
                    reset,
                    ..Frame::default()
                },
                &mut out,
            )
            .expect("render");
        sim.feed(&out);
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn first_render_preserves_prior_scrollback() {
        let mut sim = SimTerm::new(20, 6);
        sim.feed(b"prior shell line\r\n");
        let mut screen = Screen::new(20, 6);
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["hello", "editor"],
            Some((1, 2)),
            false,
        );
        assert!(!out.contains("\x1b[3J"), "must not purge shell scrollback");
        assert!(
            !out.contains("\x1b[2J"),
            "must not clear screen on first render"
        );
        assert_eq!(sim.lines(), ["prior shell line", "hello", "editor"]);
        assert_eq!((sim.row, sim.col), (2, 2));
        assert!(sim.cursor_visible);
    }

    #[test]
    fn diff_updates_only_changed_in_viewport_rows() {
        let mut sim = SimTerm::new(20, 5);
        let mut screen = Screen::new(20, 5);
        draw_step(
            &mut screen,
            &mut sim,
            &[
                "L0", "L1", "L2", "L3", "L4", "L5", "spin1", "editor", "footer",
            ],
            Some((7, 3)),
            false,
        );
        assert_eq!(
            sim.lines(),
            [
                "L0", "L1", "L2", "L3", "L4", "L5", "spin1", "editor", "footer"
            ]
        );

        let out = draw_step(
            &mut screen,
            &mut sim,
            &[
                "L0", "L1", "L2", "L3", "L4", "L5", "spin2", "editor", "footer",
            ],
            Some((7, 3)),
            false,
        );
        assert!(
            !out.contains("\x1b[3J"),
            "in-viewport diff must not clear scrollback"
        );
        assert!(out.contains("spin2"));
        assert!(
            !out.contains("editor"),
            "unchanged lower rows must not be rewritten"
        );
        assert!(!out.contains("footer"));
        assert_eq!(
            sim.lines(),
            [
                "L0", "L1", "L2", "L3", "L4", "L5", "spin2", "editor", "footer"
            ]
        );
        assert_eq!((sim.row, sim.col), (3, 3));
    }

    #[test]
    fn pure_append_scrolls_naturally_without_full_clear() {
        let mut sim = SimTerm::new(20, 4);
        let mut screen = Screen::new(20, 4);
        draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3"],
            Some((2, 1)),
            false,
        );
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3", "L4", "L5"],
            Some((5, 2)),
            false,
        );
        assert!(!out.contains("\x1b[3J"), "append should not full-clear");
        assert_eq!(sim.lines(), ["L0", "L1", "L2", "L3", "L4", "L5"]);
        assert_eq!((sim.row, sim.col), (3, 2));
    }

    #[test]
    fn shrink_and_regrow_keeps_cursor_synced() {
        let mut sim = SimTerm::new(20, 5);
        let mut screen = Screen::new(20, 5);
        draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3", "L4", "L5", "L6", "L7"],
            Some((6, 2)),
            false,
        );
        // Shrink by 2 rows (e.g., completion menu closes).
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3", "L4", "L5"],
            Some((5, 1)),
            false,
        );
        assert!(
            !out.contains("\x1b[3J"),
            "in-viewport shrink should not clear scrollback"
        );
        assert_eq!(sim.lines(), ["L0", "L1", "L2", "L3", "L4", "L5"]);
        assert_eq!((sim.row, sim.col), (2, 1));

        // Grow back past the previous high-water mark.
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3", "L4", "L5", "N6", "N7", "N8"],
            Some((8, 2)),
            false,
        );
        assert!(!out.contains("\x1b[3J"), "regrowth should diff cleanly");
        assert_eq!(
            sim.lines(),
            ["L0", "L1", "L2", "L3", "L4", "L5", "N6", "N7", "N8"]
        );
        assert_eq!((sim.row, sim.col), (4, 2));
    }

    #[test]
    fn above_viewport_change_triggers_full_clear_and_rerender() {
        let mut sim = SimTerm::new(20, 4);
        let mut screen = Screen::new(20, 4);
        draw_step(
            &mut screen,
            &mut sim,
            &["T0", "T1", "T2", "T3", "T4", "T5"],
            Some((5, 0)),
            false,
        );
        // Expand an item above the viewport (row 1).
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["T0", "T1 expanded", "T1 detail", "T2", "T3", "T4", "T5"],
            Some((6, 0)),
            false,
        );
        assert!(
            out.contains("\x1b[3J"),
            "above-viewport change must purge old scrollback"
        );
        assert_eq!(
            sim.lines(),
            ["T0", "T1 expanded", "T1 detail", "T2", "T3", "T4", "T5"]
        );
    }

    #[test]
    fn resize_triggers_full_clear_and_rerender() {
        let mut sim = SimTerm::new(20, 4);
        let mut screen = Screen::new(20, 4);
        draw_step(
            &mut screen,
            &mut sim,
            &["A", "B", "C", "D", "E"],
            Some((4, 1)),
            false,
        );

        sim.resize(12, 4);
        screen.resize(12, 4);
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["A", "B1", "B2", "C", "D", "E"],
            Some((5, 1)),
            false,
        );
        assert!(out.contains("\x1b[3J"));
        assert_eq!(sim.lines(), ["A", "B1", "B2", "C", "D", "E"]);
    }

    #[test]
    fn full_width_row_keeps_last_column_intact() {
        let mut sim = SimTerm::new(10, 4);
        let mut screen = Screen::new(10, 4);
        draw_step(
            &mut screen,
            &mut sim,
            &["1234567890", "editor"],
            Some((1, 0)),
            false,
        );
        assert_eq!(sim.lines(), ["1234567890", "editor"]);

        // Mutate the full-width row in place and ensure column 10 isn't erased.
        draw_step(
            &mut screen,
            &mut sim,
            &["abcdefghij", "editor"],
            Some((1, 2)),
            false,
        );
        assert_eq!(sim.lines(), ["abcdefghij", "editor"]);
        assert_eq!((sim.row, sim.col), (1, 2));
    }

    #[test]
    fn shrink_to_or_below_viewport_top_triggers_full_rerender() {
        let mut sim = SimTerm::new(20, 4);
        let mut screen = Screen::new(20, 4);
        draw_step(
            &mut screen,
            &mut sim,
            &["L0", "L1", "L2", "L3", "L4", "L5"],
            Some((5, 0)),
            false,
        );
        // viewport_top is 6 - 4 = 2; shrinking to 2 rows leaves nothing in
        // viewport unless full-rendered.
        let out = draw_step(&mut screen, &mut sim, &["L0", "L1"], Some((1, 0)), false);
        assert!(out.contains("\x1b[3J"));
        assert_eq!(sim.lines(), ["L0", "L1"]);
        assert_eq!((sim.row, sim.col), (1, 0));
    }

    #[test]
    fn finish_clears_bottom_chrome_and_keeps_transcript() {
        let mut sim = SimTerm::new(20, 5);
        let mut screen = Screen::new(20, 5);
        draw_step(
            &mut screen,
            &mut sim,
            &["Q: hi", "A: hello", "", "editor", "footer"],
            Some((3, 2)),
            false,
        );
        let mut out = Vec::new();
        screen
            .finish_into(rows(&["Q: hi", "A: hello"], 20), &[], &mut out)
            .expect("finish");
        sim.feed(&out);
        assert_eq!(sim.lines(), ["Q: hi", "A: hello"]);
        assert!(sim.cursor_visible);
        assert_eq!((sim.row, sim.col), (2, 0));
    }

    #[test]
    fn full_rerender_emits_reassert_control_sequences() {
        let mut screen = Screen::new(20, 3);
        let mut out = Vec::new();
        screen
            .render_into(
                Frame {
                    rows: rows(&["A", "B", "C", "D"], 20),
                    reassert_control: vec!["\x1b]7501;state=working:app=viz\x1b\\".into()],
                    ..Frame::default()
                },
                &mut out,
            )
            .expect("first");
        assert!(!String::from_utf8_lossy(&out).contains("7501"));

        out.clear();
        screen
            .render_into(
                Frame {
                    rows: rows(&["A-changed", "B", "C", "D"], 20),
                    reassert_control: vec!["\x1b]7501;state=working:app=viz\x1b\\".into()],
                    ..Frame::default()
                },
                &mut out,
            )
            .expect("full");
        assert!(String::from_utf8_lossy(&out).contains("7501;state=working"));
    }

    #[test]
    fn noop_frame_writes_nothing() {
        let mut sim = SimTerm::new(20, 4);
        let mut screen = Screen::new(20, 4);
        draw_step(&mut screen, &mut sim, &["A", "editor"], Some((1, 2)), false);
        let out = draw_step(&mut screen, &mut sim, &["A", "editor"], Some((1, 2)), false);
        assert!(out.is_empty(), "unchanged frame should emit zero bytes");
    }

    #[test]
    fn bottom_of_screen_start_and_reset_behavior() {
        let mut sim = SimTerm::new(20, 6);
        sim.feed(b"s0\r\ns1\r\ns2\r\ns3\r\ns4\r\n");
        assert_eq!(sim.row, 5);
        let mut screen = Screen::new(20, 6);
        // Startup with reset=true (e.g. opening a thread directly) preserves
        // shell scrollback.
        let out = draw_step(&mut screen, &mut sim, &["A", "B", "C"], Some((1, 1)), true);
        assert!(!out.contains("\x1b[3J"));
        assert_eq!(sim.lines(), ["s0", "s1", "s2", "s3", "s4", "A", "B", "C"]);

        // Updating row 0 while starting from bottom of terminal works in place.
        let out = draw_step(
            &mut screen,
            &mut sim,
            &["A2", "B", "C"],
            Some((1, 1)),
            false,
        );
        assert!(!out.contains("\x1b[3J"));
        assert_eq!(sim.lines(), ["s0", "s1", "s2", "s3", "s4", "A2", "B", "C"]);

        // Switching threads later (reset=true after first render) clears and
        // redraws cleanly.
        let out = draw_step(&mut screen, &mut sim, &["new thread"], Some((0, 0)), true);
        assert!(out.contains("\x1b[3J"));
        assert_eq!(sim.lines(), ["new thread"]);
    }
}
