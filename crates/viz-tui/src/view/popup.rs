//! Inline slash-command and `@` mention completions above the prompt.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear},
};
use unicode_width::UnicodeWidthStr;

use super::{Ink, inset, label, row};
use crate::popup::InlinePopup;

const MAX_VISIBLE_ROWS: usize = 10;

pub(super) fn render_popup(frame: &mut Frame<'_>, popup: &InlinePopup, composer: Rect, ink: &Ink) {
    let (rows, selected): (Vec<(String, String)>, usize) = match popup {
        InlinePopup::Slash(slash) => (
            slash
                .items()
                .iter()
                .map(|item| (item.label.clone(), item.detail.clone().unwrap_or_default()))
                .collect(),
            slash.selected(),
        ),
        InlinePopup::Mention(mention) => (
            mention
                .items()
                .iter()
                .map(|item| (item.label.clone(), item.detail.clone().unwrap_or_default()))
                .collect(),
            mention.selected(),
        ),
    };
    let height = u16::try_from(rows.len().min(MAX_VISIBLE_ROWS))
        .unwrap_or(u16::MAX)
        .min(composer.y);
    if height == 0 || composer.width < 8 {
        return;
    }
    let area = Rect {
        y: composer.y - height,
        height,
        ..composer
    };
    frame.render_widget(Clear, area);
    frame.render_widget(Block::new().bg(ink.surface_raised).fg(ink.text), area);
    let visible = usize::from(height);
    let start = (selected + 1).saturating_sub(visible);
    let label_width = rows
        .iter()
        .map(|(name, _)| name.width())
        .max()
        .unwrap_or_default()
        .min(usize::from(area.width) / 2);
    for (offset, (index, (name, detail))) in rows
        .into_iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
    {
        let slot = row(area, u16::try_from(offset).unwrap_or(u16::MAX));
        let (name_style, detail_style) = if index == selected {
            frame.render_widget(Block::new().bg(ink.accent), slot);
            let style = Style::new().fg(ink.on_accent);
            (style.bold(), style)
        } else {
            (Style::new().fg(ink.text), Style::new().fg(ink.muted))
        };
        let gap = label_width.saturating_sub(name.width()) + 2;
        label(
            frame,
            inset(slot, 2),
            Line::from(vec![
                Span::styled(name, name_style),
                Span::raw(" ".repeat(gap)),
                Span::styled(detail, detail_style),
            ]),
        );
    }
}
