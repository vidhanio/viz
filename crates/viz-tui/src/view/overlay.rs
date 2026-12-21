use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::Stylize as _,
    text::Line,
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
};
use viz_app::protocol::Question;

use super::{Ink, pair, row};
use crate::{
    App,
    app::Hit,
    dialog::{Dialog, Form, SelectDialog},
};
impl App {
    pub(super) fn dim(&self, frame: &mut Frame) {
        for cell in &mut frame.buffer_mut().content {
            cell.set_fg(self.roles.faint).set_bg(self.roles.scrim);
        }
    }

    pub(super) fn overlay(&self, frame: &mut Frame, hits: &mut Vec<(Rect, Hit)>) {
        let Some(dialog) = self.dialogs.top() else {
            return;
        };
        self.dim(frame);
        hits.clear();
        let ink = &self.roles;
        let (title, height) = match dialog {
            Dialog::Picker(select) => (select.title, 24),
            Dialog::Form(form) => {
                let Question::Form { fields, .. } = &form.question;
                (
                    "Input requested",
                    u16::try_from(fields.len() * 2 + 10).unwrap_or(u16::MAX),
                )
            }
        };
        let width = frame.area().width.saturating_sub(4).min(76);
        let height = frame.area().height.saturating_sub(2).min(height);
        let area = Rect::new(
            (frame.area().width - width) / 2,
            (frame.area().height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(format!(" {title} ").bold().fg(ink.accent_text))
            .border_style(ink.border_control)
            .fg(ink.text)
            .bg(ink.surface_raised);
        let inner = block.inner(area).inner(Margin::new(2, 1));
        frame.render_widget(block, area);
        match dialog {
            Dialog::Picker(select) => picker(frame, inner, select, ink, hits),
            Dialog::Form(form) => form_view(frame, inner, form, ink, hits),
        }
    }
}
fn picker<T>(
    frame: &mut Frame,
    area: Rect,
    select: &SelectDialog<T>,
    ink: &Ink,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let search = row(area, 0);
    frame.render_widget(Block::new().bg(ink.surface_recessed), search);
    pair(
        frame,
        search,
        Line::from(format!(" ⌕  {}▏", select.query)).fg(ink.accent_text),
        Line::from(format!("{} matches ", select.matches.len())).fg(ink.muted),
    );
    let mut top = 2;
    let mut group = "";
    let start =
        (select.selected + 1).saturating_sub(usize::from(area.height.saturating_sub(4) / 2));
    for (index, item) in select.matches.iter().enumerate().skip(start) {
        let item = &select.items[*item];
        if top + 2 >= area.height && item.group != group {
            break;
        }
        if item.group != group {
            group = item.group;
            frame.render_widget(
                Line::from(format!("─ {} ──", group.to_uppercase())).fg(ink.muted),
                row(area, top),
            );
            top += 1;
        }
        if top >= area.height.saturating_sub(1) {
            break;
        }
        let slot = row(area, top);
        let active = index == select.selected;
        if active {
            frame.render_widget(Block::new().bg(ink.selected), slot);
        }
        let label = format!("{}  {}", if active { "›" } else { " " }, item.label);
        pair(
            frame,
            slot,
            Line::from(label).fg(if active { ink.accent_text } else { ink.text }),
            Line::from(format!(" {} ", item.hint))
                .bg(ink.chip_fill)
                .fg(ink.text_secondary),
        );
        hits.push((slot, Hit::Pick(index)));
        top += 1;
    }
    frame.render_widget(
        Line::from("↑ ↓ navigate    Enter select    Esc close").fg(ink.muted),
        row(area, area.height.saturating_sub(1)),
    );
}
fn form_view(frame: &mut Frame, area: Rect, form: &Form, ink: &Ink, hits: &mut Vec<(Rect, Hit)>) {
    let Question::Form {
        fields, message, ..
    } = &form.question;
    frame.render_widget(
        Paragraph::new(message.as_str()).wrap(Wrap { trim: true }),
        area,
    );
    let capacity = usize::from(area.height.saturating_sub(5) / 2);
    let start = (form.index + 1).saturating_sub(capacity);
    for (offset, (index, field)) in fields
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
        .enumerate()
    {
        let slot = row(area, u16::try_from(offset * 2 + 3).unwrap_or_default());
        let active = index == form.index;
        let required = if field.required { " *" } else { "" };
        let label = format!(
            " {} {}{required}    {}",
            if active { "›" } else { " " },
            field.label,
            form.values.display(index)
        );
        frame.render_widget(
            Paragraph::new(label).bg(if active {
                ink.selected
            } else {
                ink.surface_recessed
            }),
            slot,
        );
        hits.push((slot, Hit::Field(index)));
    }
    frame.render_widget(
        Line::from(form.error.as_str()).fg(ink.danger),
        row(area, area.height.saturating_sub(2)),
    );
    frame.render_widget(
        Line::from("Tab next  ←→ select  Space flip  Enter accept  ^D decline  Esc cancel")
            .fg(ink.muted),
        row(area, area.height.saturating_sub(1)),
    );
}
