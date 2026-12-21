//! Inline slash-command and `@` mention completion popup above the composer.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear},
};

use super::{Ink, pair, row};
use crate::popup::InlinePopup;

const MAX_VISIBLE_ROWS: usize = 10;

#[expect(
    clippy::too_many_lines,
    reason = "the inline popup paints windowing, slash rows, and mention badges in one compact renderer"
)]
pub(super) fn render_popup(frame: &mut Frame<'_>, popup: &InlinePopup, composer: Rect, ink: &Ink) {
    let item_count = match popup {
        InlinePopup::Slash(slash) => slash.items().len(),
        InlinePopup::Mention(mention) => mention.items().len(),
    };
    if item_count == 0 || composer.y < 3 || composer.width < 8 {
        return;
    }
    let rows = item_count.min(MAX_VISIBLE_ROWS);
    let height = u16::try_from(rows.saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(composer.y);
    if height < 3 {
        return;
    }
    let area = Rect::new(
        composer.x,
        composer.y.saturating_sub(height),
        composer.width,
        height,
    );
    frame.render_widget(Clear, area);
    let (title, selected) = match popup {
        InlinePopup::Slash(slash) => (
            " Commands · ↑↓ move · Tab/Enter insert · Esc close ",
            slash.selected(),
        ),
        InlinePopup::Mention(mention) => (
            " Mentions · ↑↓ move · Tab/Enter insert · Esc close ",
            mention.selected(),
        ),
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title.bold().fg(ink.accent_text))
        .border_style(ink.border_control)
        .fg(ink.text)
        .bg(ink.surface_raised);
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let visible = usize::from(inner.height);
    let start = selected.saturating_add(1).saturating_sub(visible);
    for (offset, index) in (start..item_count).take(visible).enumerate() {
        let Ok(y) = u16::try_from(offset) else {
            break;
        };
        let slot = row(inner, y);
        let active = index == selected;
        if active {
            frame.render_widget(Block::new().bg(ink.selected), slot);
        }
        match popup {
            InlinePopup::Slash(slash) => {
                let Some(item) = slash.items().get(index) else {
                    continue;
                };
                let marker = if active { "› " } else { "  " };
                let label = Line::from(vec![
                    Span::styled(marker, Style::new().fg(ink.accent_text)),
                    Span::styled(
                        item.label.clone(),
                        Style::new()
                            .fg(if active { ink.accent_text } else { ink.text })
                            .bold(),
                    ),
                ]);
                let detail = Line::from(item.detail.clone().unwrap_or_default()).fg(if active {
                    ink.text_secondary
                } else {
                    ink.muted
                });
                pair(frame, slot, label, detail);
            }
            InlinePopup::Mention(mention) => {
                let Some(item) = mention.items().get(index) else {
                    continue;
                };
                let marker = if active { "› " } else { "  " };
                let label = Line::from(vec![
                    Span::styled(marker, Style::new().fg(ink.accent_text)),
                    Span::styled(
                        format!(" {} ", item.badge()),
                        Style::new().bg(ink.chip_fill).fg(if active {
                            ink.accent_text
                        } else {
                            ink.text_secondary
                        }),
                    ),
                    Span::raw(" "),
                    Span::styled(
                        item.label.clone(),
                        Style::new()
                            .fg(if active { ink.accent_text } else { ink.text })
                            .bold(),
                    ),
                ]);
                let detail = Line::from(item.detail.clone().unwrap_or_default()).fg(if active {
                    ink.text_secondary
                } else {
                    ink.muted
                });
                pair(frame, slot, label, detail);
            }
        }
    }
}
