use std::{
    cmp::Ordering,
    io::{self, IsTerminal as _, Write as _},
};

use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, MoveUp, Show},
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

type Cursor = Option<(usize, u16)>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedRow {
    width: u16,
    bytes: Vec<u8>,
}

impl RenderedRow {
    #[must_use]
    pub fn blank() -> Self {
        Self::default()
    }
}

#[derive(Debug, Default)]
pub struct Frame {
    pub control: Vec<String>,
    pub rows: Vec<RenderedRow>,
    pub cursor: Option<(usize, u16)>,
    pub reset: bool,
}

#[derive(Debug)]
enum Modes {
    Suspended,
    Raw,
    Enhanced,
}

impl Modes {
    fn reset(&self, mut out: impl io::Write) -> io::Result<()> {
        queue!(
            out,
            EndSynchronizedUpdate,
            Show,
            DisableFocusChange,
            DisableBracketedPaste
        )?;
        if matches!(self, Self::Enhanced) {
            queue!(out, PopKeyboardEnhancementFlags)?;
        }
        out.flush()
    }

    fn restore(&mut self) -> io::Result<()> {
        if matches!(self, Self::Suspended) {
            return Ok(());
        }
        // A broken display must never strand the input terminal in raw mode.
        disable_raw_mode()?;

        let modes = std::mem::replace(self, Self::Suspended);
        let result = modes.reset(io::stdout().lock());
        if result.is_err() && io::stderr().is_terminal() {
            modes.reset(io::stderr().lock())?;
        }
        result
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Err(error) = self.modes.restore() {
            tracing::error!(%error, "restoring terminal");
        }
    }
}

#[derive(Debug)]
pub struct Terminal {
    width: u16,
    height: u16,
    keyboard: bool,
    modes: Modes,
    previous_lines: Vec<RenderedRow>,
    hardware_cursor_row: usize,
    max_lines_rendered: usize,
    last_cursor: Cursor,
    force_full: bool,
    out: Vec<u8>,
}

impl Terminal {
    pub fn enter() -> io::Result<Self> {
        install_panic_hook();
        let (width, height) = terminal::size()?;
        enable_raw_mode()?;
        let keyboard = terminal::supports_keyboard_enhancement().unwrap_or(false);
        let mut terminal = Self {
            modes: Modes::Raw,
            width,
            height,
            keyboard,
            previous_lines: Vec::new(),
            hardware_cursor_row: 0,
            max_lines_rendered: 0,
            last_cursor: None,
            force_full: false,
            out: Vec::with_capacity(16 * 1024),
        };
        terminal.enable_modes()?;
        Ok(terminal)
    }

    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.force_full = true;
    }

    pub fn draw(&mut self, frame: Frame) -> io::Result<()> {
        self.out.clear();
        queue!(self.out, BeginSynchronizedUpdate)?;
        if !self.render(frame)? {
            return Ok(());
        }
        queue!(self.out, EndSynchronizedUpdate)?;
        write_stdout(&self.out)
    }

    pub fn leave(&mut self, final_rows: Vec<RenderedRow>, farewell: &[String]) -> io::Result<()> {
        self.out.clear();
        let has_rows = !final_rows.is_empty();
        self.render(Frame {
            rows: final_rows,
            ..Frame::default()
        })?;
        if has_rows {
            queue!(self.out, MoveToColumn(0))?;
            self.out.extend_from_slice(b"\r\n");
        }
        queue!(self.out, Show)?;
        for sequence in farewell {
            self.out.extend_from_slice(sequence.as_bytes());
        }
        write_stdout(&self.out)?;
        self.modes.restore()
    }

    pub fn suspend(&mut self) -> io::Result<()> {
        self.out.clear();
        if let Some(last) = self.previous_lines.len().checked_sub(1) {
            queue!(self.out, MoveToColumn(0))?;
            move_vertical(self.hardware_cursor_row, last, &mut self.out)?;
            self.out.extend_from_slice(b"\r\n");
            self.hardware_cursor_row = last + 1;
        }
        queue!(self.out, Show)?;
        write_stdout(&self.out)?;
        self.modes.restore()
    }

    pub fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        self.modes = Modes::Raw;
        self.enable_modes()?;
        let (width, height) = terminal::size()?;
        self.resize(width, height);
        self.force_full = self.max_lines_rendered > 0;
        Ok(())
    }

    fn render(&mut self, frame: Frame) -> io::Result<bool> {
        let first = self.max_lines_rendered == 0 && self.previous_lines.is_empty();
        let common = self.previous_lines.len().min(frame.rows.len());
        let changed = self
            .previous_lines
            .iter()
            .zip(&frame.rows)
            .position(|(old, new)| old != new)
            .or_else(|| (self.previous_lines.len() != frame.rows.len()).then_some(common));
        let top = self
            .max_lines_rendered
            .saturating_sub(usize::from(self.height.max(1)));
        let above =
            changed.is_some_and(|first| first < top || (top > 0 && frame.rows.len() <= top));
        let full = frame.reset || self.force_full || above;
        if !first
            && !full
            && changed.is_none()
            && frame.cursor == self.last_cursor
            && frame.control.is_empty()
        {
            return Ok(false);
        }
        for sequence in &frame.control {
            self.out.extend_from_slice(sequence.as_bytes());
        }
        if first || full {
            if !first {
                queue!(
                    self.out,
                    Clear(ClearType::Purge),
                    Clear(ClearType::All),
                    MoveTo(0, 0)
                )?;
            }
            for (index, row) in frame.rows.iter().enumerate() {
                if index > 0 {
                    self.out.extend_from_slice(b"\r\n");
                }
                self.out.extend_from_slice(&row.bytes);
            }
            self.max_lines_rendered = frame.rows.len();
            self.force_full = false;
            self.place(
                frame.rows.len().saturating_sub(1),
                frame.rows.len(),
                frame.cursor,
            )?;
        } else if let Some(first_changed) = changed {
            self.diff(first_changed, &frame.rows, frame.cursor)?;
        } else if frame.cursor != self.last_cursor {
            self.place(self.hardware_cursor_row, frame.rows.len(), frame.cursor)?;
        }
        self.previous_lines = frame.rows;
        Ok(true)
    }

    fn diff(&mut self, first: usize, rows: &[RenderedRow], cursor: Cursor) -> io::Result<()> {
        if first >= rows.len() {
            queue!(self.out, MoveToColumn(0))?;
            move_vertical(self.hardware_cursor_row, first, &mut self.out)?;
            queue!(self.out, Clear(ClearType::FromCursorDown))?;
            return self.place(first, rows.len(), cursor);
        }
        let last = if rows.len() > self.previous_lines.len() {
            rows.len().saturating_sub(1)
        } else {
            rows.iter()
                .skip(first)
                .zip(self.previous_lines.iter().skip(first))
                .rposition(|(new, old)| new != old)
                .map_or(first, |offset| first + offset)
        };
        let append = first == self.previous_lines.len() && first > 0;
        let start = if append { first - 1 } else { first };
        queue!(self.out, MoveToColumn(0))?;
        move_vertical(self.hardware_cursor_row, start, &mut self.out)?;
        if append {
            self.out.extend_from_slice(b"\r\n");
        }
        let count = last.saturating_sub(first).saturating_add(1);
        for (offset, row) in rows.iter().skip(first).take(count).enumerate() {
            if offset > 0 {
                self.out.extend_from_slice(b"\r\n");
            }
            self.out.extend_from_slice(&row.bytes);
            if row.width < self.width {
                queue!(self.out, Clear(ClearType::UntilNewLine))?;
            }
        }
        self.max_lines_rendered = self.max_lines_rendered.max(rows.len());
        let cursor_row = if rows.len() < self.previous_lines.len() {
            queue!(self.out, MoveToColumn(0))?;
            move_vertical(last, rows.len(), &mut self.out)?;
            queue!(self.out, Clear(ClearType::FromCursorDown))?;
            rows.len()
        } else {
            last
        };
        self.place(cursor_row, rows.len(), cursor)
    }

    fn place(&mut self, from: usize, line_count: usize, desired: Cursor) -> io::Result<()> {
        let top = self
            .max_lines_rendered
            .saturating_sub(usize::from(self.height.max(1)));
        let last = line_count.saturating_sub(1);
        let (row, column) = match desired {
            Some((row, column)) => (
                row.min(last).max(top),
                column.min(self.width.saturating_sub(1)),
            ),
            None => (last.max(top), 0),
        };
        queue!(self.out, MoveToColumn(0))?;
        move_vertical(from, row, &mut self.out)?;
        queue!(self.out, MoveToColumn(column))?;
        if desired.is_some() {
            queue!(self.out, Show)?;
        } else {
            queue!(self.out, Hide)?;
        }
        self.hardware_cursor_row = row;
        self.last_cursor = desired;
        Ok(())
    }

    fn enable_modes(&mut self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        queue!(out, EnableBracketedPaste, EnableFocusChange)?;
        if self.keyboard {
            self.modes = Modes::Enhanced;
            queue!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        out.flush()
    }
}

#[must_use]
pub fn encode_rows(lines: &[Line<'_>], width: u16) -> Vec<RenderedRow> {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        buffer.reset();
        buffer.set_line(0, 0, line, width);
        let mut bytes = Vec::with_capacity(usize::from(width) * 2);
        let row_width = write_row(&mut bytes, &buffer).unwrap_or(0);
        out.push(RenderedRow {
            width: row_width,
            bytes,
        });
    }
    out
}

fn write_row(out: &mut Vec<u8>, buffer: &Buffer) -> io::Result<u16> {
    let width = buffer.area.width;
    let blank = |x: u16| {
        let cell = &buffer[(x, 0)];
        cell.symbol() == " "
            && cell.bg == Color::Reset
            && !cell
                .modifier
                .intersects(Modifier::REVERSED | Modifier::UNDERLINED | Modifier::CROSSED_OUT)
    };
    let end = (0..width).rev().find(|&x| !blank(x)).map_or(0, |x| x + 1);
    let mut style = None;
    let mut used = 0u16;
    let mut x = 0;
    while x < end {
        let cell = &buffer[(x, 0)];
        let skip = u16::try_from(cell.symbol().width().max(1)).unwrap_or(1);
        let cell_style = (cell.fg, cell.bg, cell.modifier);
        if style != Some(cell_style) {
            let crossterm_style = Style::new()
                .fg(cell.fg)
                .bg(cell.bg)
                .add_modifier(cell.modifier);
            queue!(
                out,
                SetAttribute(Attribute::Reset),
                SetStyle(crossterm_style.into_crossterm())
            )?;
            style = Some(cell_style);
        }
        out.extend_from_slice(cell.symbol().as_bytes());
        used = used.saturating_add(skip);
        x = x.saturating_add(skip);
    }
    if style.is_some() {
        queue!(out, SetAttribute(Attribute::Reset))?;
    }
    Ok(used)
}

fn move_vertical(from: usize, to: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let distance = u16::try_from(from.abs_diff(to)).unwrap_or(u16::MAX);
    match to.cmp(&from) {
        Ordering::Less => queue!(out, MoveUp(distance)),
        Ordering::Greater => queue!(out, MoveDown(distance)),
        Ordering::Equal => Ok(()),
    }
}

fn write_stdout(out: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(out)?;
    stdout.flush()
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Err(error) = Modes::Enhanced.restore() {
            tracing::error!(%error, "restoring terminal after panic");
        }
        previous(info);
    }));
}
