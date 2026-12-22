use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style, Stylize as _},
    text::{Line, Span, Text},
    widgets::{Block, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use viz_app::{FleetState, protocol::QuestionFieldKind};

use super::{Geometry, Ink, label, pair, panel, row, spinner};
use crate::{
    App,
    app::Hit,
    dialog::{Dialog, Form, Item, Mark, SelectDialog, Status},
};

struct FieldBlock {
    index: usize,
    lines: Vec<Line<'static>>,
    height: u16,
}

impl App {
    pub(super) fn overlay(&self, frame: &mut Frame, fleet: &FleetState, geometry: &mut Geometry) {
        geometry.form_safe = None;
        let Some(dialog) = self.dialogs.top() else {
            return;
        };
        self.dim(frame);
        geometry.hits.clear();
        let ink = &self.roles;
        let tick = self.frame;
        match dialog {
            Dialog::Picker(select) => picker(frame, select, ink, geometry, tick),
            Dialog::Threads(select) => picker(frame, select, ink, geometry, tick),
            Dialog::Help(select) => picker(frame, select, ink, geometry, tick),
            Dialog::Catalog(catalog) => picker(frame, &catalog.select, ink, geometry, tick),
            Dialog::Workflow(workflow) => picker(frame, &workflow.select, ink, geometry, tick),
            Dialog::Form(form) => form_view(frame, form, ink, geometry, tick),
            Dialog::Search(search) => {
                super::workflows::search(frame, search, fleet, ink, geometry, tick);
            }
            Dialog::Usage(usage) => {
                super::workflows::usage(frame, usage, fleet, ink, geometry, tick);
            }
            Dialog::Confirm(confirm) => {
                super::workflows::confirm(frame, confirm, ink, geometry);
            }
            Dialog::Prompt(prompt) => super::workflows::prompt(frame, prompt, ink, geometry),
        }
    }
}

enum PickerRow<'a, T> {
    Gap,
    Heading(&'a str),
    Item(usize, &'a Item<T>),
}

/// Lays matches out under their group headings. A typed query ranks across
/// groups, so rows then stand alone and name their group themselves.
fn picker_rows<T>(select: &SelectDialog<T>) -> Vec<PickerRow<'_, T>> {
    let mut rows = Vec::new();
    let mut group = "";
    for (index, item) in select.visible().enumerate() {
        if select.query().is_empty() && item.group != group {
            group = &item.group;
            if !rows.is_empty() {
                rows.push(PickerRow::Gap);
            }
            rows.push(PickerRow::Heading(group));
        }
        rows.push(PickerRow::Item(index, item));
    }
    rows
}

fn picker<T>(
    frame: &mut Frame,
    select: &SelectDialog<T>,
    ink: &Ink,
    geometry: &mut Geometry,
    tick: usize,
) {
    let rows = picker_rows(select);
    // Leave some of the screen visible behind long lists.
    let most = usize::from(frame.area().height) * 2 / 3;
    let wanted = rows.len().max(1).min(most) + 2;
    let Some(area) = panel::open(frame, select.title(), panel::NARROW, wanted, ink, geometry)
    else {
        return;
    };
    frame.render_widget(
        panel::field(select.query(), "", "Search", ink),
        row(area, 0),
    );
    let list = Rect {
        y: area.y + 2,
        height: area.height.saturating_sub(2),
        ..area
    };
    if rows.is_empty() {
        let line = match select.status() {
            Some(Status::Loading) => Line::from(spinner(tick)).fg(ink.muted),
            Some(Status::Error(error)) => Line::from(error.as_str()).fg(ink.danger),
            Some(Status::Empty(message)) => Line::from(*message).fg(ink.muted),
            None => Line::from("No results").fg(ink.muted),
        };
        label(frame, row(list, 0), line);
        return;
    }
    let selected = rows
        .iter()
        .position(|entry| matches!(entry, PickerRow::Item(index, _) if *index == select.selected()))
        .unwrap_or_default();
    let available = usize::from(list.height);
    let start = selected
        .saturating_sub(available / 2)
        .min(rows.len().saturating_sub(available));
    for (offset, entry) in rows.iter().skip(start).take(available).enumerate() {
        let slot = row(list, u16::try_from(offset).unwrap_or(u16::MAX));
        match entry {
            PickerRow::Gap => {}
            PickerRow::Heading(group) => {
                frame.render_widget(Line::from(*group).fg(ink.accent_text).bold(), slot);
            }
            PickerRow::Item(index, item) => {
                // The highlight reaches past the text on both sides.
                let bar = Rect {
                    x: slot.x - 2,
                    width: slot.width + 4,
                    ..slot
                };
                let named = !select.query().is_empty();
                item_row(frame, bar, item, *index == select.selected(), named, ink);
                geometry.hits.push((bar, Hit::Pick(*index)));
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "a row is painted from its item, two independent states, and the palette"
)]
fn item_row<T>(
    frame: &mut Frame,
    bar: Rect,
    item: &Item<T>,
    highlighted: bool,
    named: bool,
    ink: &Ink,
) {
    let current = item.mark == Mark::Current;
    let (text, hint) = if highlighted {
        frame.render_widget(Block::new().bg(ink.accent), bar);
        let style = Style::new().fg(ink.on_accent);
        (style.add_modifier(Modifier::BOLD), style)
    } else if current {
        (Style::new().fg(ink.accent_text), Style::new().fg(ink.muted))
    } else {
        (Style::new().fg(ink.text), Style::new().fg(ink.muted))
    };
    let mut spans = vec![
        Span::styled(if current { "● " } else { "  " }, text),
        Span::styled(item.label.as_str(), text),
    ];
    if named && !item.group.is_empty() {
        spans.push(Span::styled(format!("  {}", item.group), hint));
    }
    let taken = Line::from(spans.clone()).width() + 5;
    let room = usize::from(bar.width).saturating_sub(taken);
    let hint_text = if room < 6 {
        String::new()
    } else {
        truncate_hint(&item.hint, room)
    };
    let inner = Rect {
        width: bar.width - 2,
        ..bar
    };
    pair(
        frame,
        inner,
        Line::from(spans),
        Line::from(Span::styled(hint_text, hint)),
    );
}

fn truncate_hint(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0_usize;
    for ch in text.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width.saturating_add(char_width) > budget {
            break;
        }
        out.push(ch);
        width = width.saturating_add(char_width);
    }
    out.push('…');
    out
}

#[expect(
    clippy::too_many_lines,
    reason = "one field block builder spans every field kind and description"
)]
fn field_blocks(form: &Form, ink: &Ink, width: u16) -> Vec<FieldBlock> {
    let active_index = form.index;
    form.fields()
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let active = index == active_index && !form.submitting;
            let base = Style::new().bg(ink.surface_raised);
            let marker_style = if active {
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(ink.faint)
            };
            let label_style = if active {
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(ink.text_secondary)
            };
            let mut spans = vec![
                Span::styled(if active { "┃ " } else { "  " }, marker_style),
                Span::styled(field.label.clone(), label_style),
            ];
            if field.required {
                spans.push(Span::styled(" *", Style::new().fg(ink.warning)));
            }
            spans.push(Span::raw("   "));
            let display = form.values.display(index);
            match &field.kind {
                QuestionFieldKind::Text { .. } => {
                    spans.push(Span::styled(display, Style::new().fg(ink.text_strong)));
                    if active {
                        spans.push(Span::styled(" ", Style::new().bg(ink.text_strong)));
                    }
                }
                QuestionFieldKind::Select { .. } => {
                    let style = if active {
                        Style::new().fg(ink.accent_text)
                    } else {
                        Style::new().fg(ink.text)
                    };
                    spans.push(Span::styled(format!("‹ {display} ›"), style));
                }
                QuestionFieldKind::Boolean { .. } => {
                    if display == "yes" {
                        spans.push(Span::styled("● yes", Style::new().fg(ink.success)));
                    } else {
                        spans.push(Span::styled("○ no", Style::new().fg(ink.muted)));
                    }
                }
            }
            let mut lines = vec![Line::from(spans).style(base)];
            if let Some(description) = &field.description
                && !description.trim().is_empty()
            {
                lines.push(
                    Line::from(Span::styled(
                        format!("  {}", description.trim()),
                        Style::new().fg(ink.muted),
                    ))
                    .style(base),
                );
            }
            let height = u16::try_from(
                Paragraph::new(Text::from(lines.clone()))
                    .wrap(Wrap { trim: false })
                    .line_count(width),
            )
            .unwrap_or(u16::MAX)
            .max(1);
            FieldBlock {
                index,
                lines,
                height,
            }
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "form layout measures message, fields, error, and footer in one pass"
)]
fn form_view(frame: &mut Frame, form: &Form, ink: &Ink, geometry: &mut Geometry, tick: usize) {
    let viewport = frame.area();
    let width = viewport.width.saturating_sub(4).min(76);
    let content_width = width.saturating_sub(panel::PAD * 2).max(1);
    let message = form.question.message();
    let message_h = u16::try_from(
        Paragraph::new(message)
            .wrap(Wrap { trim: true })
            .line_count(content_width),
    )
    .unwrap_or(u16::MAX)
    .max(1);
    let blocks = field_blocks(form, ink, content_width);
    let total_fields = blocks
        .iter()
        .fold(0_u16, |total, block| total.saturating_add(block.height));
    let fixed = message_h.saturating_add(3);
    let wanted = usize::from(fixed.saturating_add(total_fields));
    let content = panel::open(frame, "Question", width, wanted, ink, geometry);
    let focused_height = blocks
        .iter()
        .find(|block| block.index == form.index)
        .map_or(0, |block| block.height);
    let content = content.filter(|content| {
        let capacity = content.height.saturating_sub(fixed);
        content.width >= 12
            && content.height >= fixed
            && (blocks.is_empty() || (capacity > 0 && focused_height <= capacity))
    });
    geometry.form_safe = Some(content.is_some());
    let Some(content) = content else {
        let notice = Rect {
            height: viewport.height.min(2),
            ..viewport
        };
        frame.render_widget(Clear, notice);
        frame.render_widget(
            Paragraph::new("Terminal too small\nesc to cancel")
                .style(Style::new().fg(ink.warning).bg(ink.surface_raised)),
            notice,
        );
        return;
    };
    let capacity = content.height.saturating_sub(fixed);
    let message_rect = Rect::new(content.x, content.y, content.width, message_h);
    frame.render_widget(
        Paragraph::new(Line::styled(
            message,
            Style::new()
                .fg(ink.text_strong)
                .add_modifier(Modifier::BOLD),
        ))
        .wrap(Wrap { trim: true }),
        message_rect,
    );
    let field_y = content.y.saturating_add(message_h).saturating_add(1);
    let field_area = Rect::new(content.x, field_y, content.width, capacity);
    let error_row = Rect::new(
        content.x,
        field_y.saturating_add(capacity),
        content.width,
        1,
    );
    let footer_row = Rect::new(
        content.x,
        error_row
            .y
            .saturating_add(1)
            .min(content.bottom().saturating_sub(1)),
        content.width,
        1,
    );
    let mut focused_start = 0;
    let mut focused_end = 0;
    let mut cursor = 0_u16;
    for block in &blocks {
        if block.index == form.index {
            focused_start = cursor;
            focused_end = cursor.saturating_add(block.height);
        }
        cursor = cursor.saturating_add(block.height);
    }
    let total_height = cursor;
    let mut offset = if focused_end <= capacity {
        0
    } else {
        focused_start
    };
    offset = offset.min(total_height.saturating_sub(capacity));
    cursor = 0;
    for block in &blocks {
        let start = cursor;
        let end = cursor.saturating_add(block.height);
        cursor = end;
        let visible_start = start.max(offset);
        let visible_end = end.min(offset.saturating_add(capacity));
        if visible_start >= visible_end {
            continue;
        }
        let y = field_area.y.saturating_add(visible_start - offset);
        let rect = Rect::new(
            field_area.x,
            y,
            field_area.width,
            visible_end - visible_start,
        );
        let scroll = visible_start - start;
        frame.render_widget(
            Paragraph::new(Text::from(block.lines.clone()))
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0)),
            rect,
        );
        geometry.hits.push((rect, Hit::Field(block.index)));
    }
    if !form.error.is_empty() {
        let line = Line::from(form.error.as_str()).fg(ink.danger);
        label(frame, error_row, line);
    }
    let footer = if form.submitting {
        Line::from(spinner(tick)).fg(ink.muted)
    } else {
        Line::from(vec![
            "enter".fg(ink.text),
            " send   ".fg(ink.muted),
            "ctrl+d".fg(ink.text),
            " decline".fg(ink.muted),
        ])
    };
    label(frame, footer_row, footer);
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use viz_app::{
        EnvId, ThreadKey,
        protocol::{Question, QuestionField, QuestionFieldKind, RequestId, ThreadId},
        theme::{Appearance, Scheme},
    };

    use super::form_view;
    use crate::{App, Geometry, app::Hit, dialog::Form};

    fn row_text(buffer: &Buffer, width: u16, row: u16) -> String {
        (0..width)
            .map(|column| buffer[(column, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn form_measurement_matches_rendered_content_width() {
        let app = App::new(EnvId::local(), &Scheme::default_for(Appearance::Dark));
        let question = Question::Form {
            id: RequestId::new(),
            message: "M".repeat(71),
            fields: vec![QuestionField {
                id: "boundary".into(),
                label: "Boundary".into(),
                description: Some("Z".repeat(69)),
                kind: QuestionFieldKind::Text {
                    default: Some("value".into()),
                },
                required: true,
            }],
        };
        let form = Form::new(ThreadKey::new(EnvId::local(), ThreadId::new()), question);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| form_view(frame, &form, &app.roles, &mut geometry, 0))
            .expect("render");
        let buffer = terminal.backend().buffer();
        let lines: Vec<String> = (0..24).map(|row| row_text(buffer, 80, row)).collect();
        let m_rows: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains('M'))
            .map(|(row, _)| row)
            .collect();
        assert_eq!(m_rows.len(), 2, "71-wide message wraps at content width 70");
        assert_eq!(lines[m_rows[0]].chars().filter(|ch| *ch == 'M').count(), 70);
        assert_eq!(lines[m_rows[1]].chars().filter(|ch| *ch == 'M').count(), 1);
        let label_row = lines
            .iter()
            .position(|line| line.contains("Boundary"))
            .expect("field label");
        let z_rows: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains('Z'))
            .map(|(row, _)| row)
            .collect();
        assert_eq!(
            z_rows.len(),
            2,
            "description wraps at content width 70:\n{}",
            lines.join("\n")
        );
        assert!(m_rows.iter().all(|row| *row < label_row));
        assert!(z_rows.iter().all(|row| *row > label_row));
        let field_rect = geometry
            .hits
            .iter()
            .find_map(|(rect, hit)| matches!(hit, Hit::Field(0)).then_some(*rect))
            .expect("field hit rect");
        assert_eq!(field_rect.height, 3);
    }
}
