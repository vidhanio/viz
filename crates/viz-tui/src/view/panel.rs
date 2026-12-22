//! Borderless raised dialog panels: a title, a clickable `esc`, and content.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear},
};

use super::{Geometry, Ink, pair, row};
use crate::app::Hit;

/// Rows a panel spends on its top edge, title, title gap, and bottom edge.
const CHROME: u16 = 4;
/// Columns between the panel edge and its content.
pub(super) const PAD: u16 = 3;

pub(super) const NARROW: u16 = 60;
pub(super) const WIDE: u16 = 88;

/// Content rows a panel can show in `viewport` when it wants `rows`.
pub(super) fn content_height(viewport: Rect, rows: usize) -> u16 {
    let room = viewport.height.saturating_sub(CHROME + 2);
    u16::try_from(rows).unwrap_or(u16::MAX).min(room)
}

/// Paints a panel `width` wide holding up to `rows` rows and returns its
/// content area, or `None` when the terminal cannot fit one.
pub(super) fn open(
    frame: &mut Frame<'_>,
    title: &str,
    width: u16,
    rows: usize,
    ink: &Ink,
    geometry: &mut Geometry,
) -> Option<Rect> {
    let viewport = frame.area();
    let width = viewport.width.saturating_sub(4).min(width);
    let content = content_height(viewport, rows);
    if width <= PAD * 2 || content == 0 {
        return None;
    }
    let height = content + CHROME;
    let spare = viewport.height - height;
    let area = Rect::new(
        viewport.x + (viewport.width - width) / 2,
        viewport.y + (viewport.height / 4).min(spare / 2),
        width,
        height,
    );
    frame.render_widget(Clear, area);
    frame.render_widget(Block::new().bg(ink.surface_raised).fg(ink.text), area);
    let inner = super::inset(area, PAD);
    let heading = row(inner, 1);
    pair(
        frame,
        heading,
        Line::from(title).bold().fg(ink.text_strong),
        Line::from("esc").fg(ink.muted),
    );
    geometry.hits.push((viewport, Hit::Backdrop));
    geometry.hits.push((area, Hit::Dialog));
    geometry.hits.push((
        Rect::new(heading.right().saturating_sub(3), heading.y, 3, 1),
        Hit::CloseDialog,
    ));
    Some(Rect::new(inner.x, inner.y + 3, inner.width, content))
}

/// A one-line text field, showing `placeholder` until something is typed.
pub(super) fn field(before: &str, after: &str, placeholder: &str, ink: &Ink) -> Line<'static> {
    let caret = Style::new().bg(ink.text_strong).fg(ink.surface_raised);
    let text = Style::new().fg(ink.text_strong);
    if before.is_empty() && after.is_empty() {
        let mut chars = placeholder.chars();
        let first = chars.next().unwrap_or(' ');
        return Line::from(vec![
            Span::styled(first.to_string(), caret),
            Span::styled(chars.collect::<String>(), Style::new().fg(ink.faint)),
        ]);
    }
    let mut rest = after.chars();
    let under = rest.next().unwrap_or(' ');
    Line::from(vec![
        Span::styled(before.to_owned(), text),
        Span::styled(under.to_string(), caret),
        Span::styled(rest.collect::<String>(), text),
    ])
}
