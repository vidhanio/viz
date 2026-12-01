//! The terminal in inline mode: finished output is written into the normal
//! scrollback, and only a live region at the bottom is redrawn.
//!
//! The region is repainted in full each frame inside a synchronized update
//! (mode 2026), so it never tears. Its rows are never wider than the terminal,
//! and it is never taller than the screen, so its top can always be reached by
//! moving the cursor up from the row the cursor was left on.

use std::io::{self, Write as _};

use crossterm::{
    cursor::{MoveToColumn, MoveUp, SetCursorStyle, Show},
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

/// Output written above the live region, in order.
#[derive(Debug)]
pub enum History {
    Lines(Vec<Line<'static>>),
    /// An escape sequence that belongs at this point of the output, such as a
    /// semantic prompt mark.
    Raw(String),
}

/// One frame: scrollback output, then the redrawn live region.
#[derive(Debug, Default)]
pub struct Frame {
    /// Sequences with no position, such as titles and status reports.
    pub control: Vec<String>,
    pub history: Vec<History>,
    pub region: Vec<Line<'static>>,
    /// The cursor's row and column within the region, if shown.
    pub cursor: Option<(u16, u16)>,
}

#[derive(Debug)]
pub struct Terminal {
    width: u16,
    height: u16,
    /// Display widths of the region's rows as last drawn.
    rows: Vec<u16>,
    /// Where the cursor was left within the region.
    cursor: (u16, u16),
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
            width,
            height,
            rows: Vec::new(),
            cursor: (0, 0),
            keyboard,
        })
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Accepts a new size. Terminals reflow the region's rows when the width
    /// changes, so the cursor's distance from the region's top is
    /// re-estimated from the rows' widths.
    pub fn resize(&mut self, width: u16, height: u16) {
        if width != self.width && width > 0 {
            let (row, column) = self.cursor;
            let above: u16 = self
                .rows
                .iter()
                .take(usize::from(row))
                .map(|&row_width| row_width.div_ceil(width).max(1))
                .sum();
            self.cursor = (above + column / width, column % width);
            self.rows.clear();
        }
        self.width = width;
        self.height = height;
    }

    /// Writes scrollback output and redraws the region.
    pub fn draw(&mut self, frame: Frame) -> io::Result<()> {
        let mut out = Vec::with_capacity(16 * 1024);
        queue!(out, BeginSynchronizedUpdate)?;
        for control in &frame.control {
            out.extend_from_slice(control.as_bytes());
        }
        let up = self.cursor.0.min(self.height.saturating_sub(1));
        if up > 0 {
            queue!(out, MoveUp(up))?;
        }
        queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        for item in frame.history {
            match item {
                History::Raw(sequence) => out.extend_from_slice(sequence.as_bytes()),
                History::Lines(lines) => {
                    let buffer = self.lines_buffer(&super::wrap::lines(&lines, self.width));
                    for y in 0..buffer.area.height {
                        write_row(&mut out, &buffer, y)?;
                        out.extend_from_slice(b"\r\n");
                    }
                }
            }
        }
        let max = usize::from(self.height.saturating_sub(1).max(1));
        let skip = frame.region.len().saturating_sub(max);
        let region = &frame.region[skip..];
        let buffer = self.lines_buffer(region);
        self.rows.clear();
        for y in 0..buffer.area.height {
            if y > 0 {
                out.extend_from_slice(b"\r\n");
            }
            self.rows.push(write_row(&mut out, &buffer, y)?);
        }
        let last = buffer.area.height.saturating_sub(1);
        let (row, column) = frame.cursor.map_or((last, 0), |(row, column)| {
            (
                usize::from(row)
                    .saturating_sub(skip)
                    .try_into()
                    .unwrap_or(last)
                    .min(last),
                column.min(self.width.saturating_sub(1)),
            )
        });
        if last > row {
            queue!(out, MoveUp(last - row))?;
        }
        queue!(out, MoveToColumn(column))?;
        if frame.cursor.is_some() {
            queue!(out, Show, SetCursorStyle::DefaultUserShape)?;
        } else {
            queue!(out, crossterm::cursor::Hide)?;
        }
        self.cursor = (row, column);
        queue!(out, EndSynchronizedUpdate)?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()
    }

    /// Clears the region and restores the terminal's modes.
    pub fn leave(&mut self, farewell: &[String]) -> io::Result<()> {
        self.clear_region()?;
        let mut out = io::stdout().lock();
        for sequence in farewell {
            out.write_all(sequence.as_bytes())?;
        }
        out.flush()?;
        drop(out);
        disable_modes(self.keyboard)
    }

    /// Hands the terminal to another program, such as an editor, until
    /// [`Self::resume`].
    pub fn suspend(&mut self) -> io::Result<()> {
        self.clear_region()?;
        disable_modes(self.keyboard)
    }

    /// Takes the terminal back after [`Self::suspend`]. The next frame draws
    /// the region from the cursor's row.
    pub fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        enable_modes(self.keyboard)?;
        let (width, height) = terminal::size()?;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Erases the region and leaves the cursor where it began.
    fn clear_region(&mut self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        let up = self.cursor.0.min(self.height.saturating_sub(1));
        if up > 0 {
            queue!(out, MoveUp(up))?;
        }
        queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown), Show)?;
        out.flush()?;
        self.rows.clear();
        self.cursor = (0, 0);
        Ok(())
    }

    /// Renders already-fitted lines, one row each.
    fn lines_buffer(&self, lines: &[Line<'static>]) -> Buffer {
        let height = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        let area = Rect::new(0, 0, self.width, height);
        let mut buffer = Buffer::empty(area);
        for (y, line) in (0..height).zip(lines) {
            buffer.set_line(0, y, line, self.width);
        }
        buffer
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
