use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Modifier, Style, Stylize as _},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use viz_app::protocol::QuestionFieldKind;

use super::{Geometry, Ink, label, pair, row};
use crate::{
    App,
    app::Hit,
    dialog::{Dialog, Form, SelectDialog, TextDialog},
};

struct FieldBlock {
    index: usize,
    lines: Vec<Line<'static>>,
    height: u16,
}

impl App {
    pub(super) fn dim(&self, frame: &mut Frame) {
        for cell in &mut frame.buffer_mut().content {
            cell.set_fg(self.roles.faint).set_bg(self.roles.scrim);
        }
    }

    pub(super) fn overlay(&self, frame: &mut Frame, geometry: &mut Geometry) {
        geometry.form_safe = None;
        let Some(dialog) = self.dialogs.top() else {
            return;
        };
        self.dim(frame);
        geometry.hits.clear();
        let ink = &self.roles;
        match dialog {
            Dialog::Picker(select) => {
                picker(
                    frame,
                    select,
                    ink,
                    geometry,
                    "↑ ↓ navigate    Enter select    Esc close",
                );
            }
            Dialog::Help(select) => {
                picker(
                    frame,
                    select,
                    ink,
                    geometry,
                    "↑ ↓ navigate    Enter/Esc close",
                );
            }
            Dialog::Catalog(select) => {
                picker(
                    frame,
                    select,
                    ink,
                    geometry,
                    "↑ ↓ navigate    Enter select    Esc close",
                );
            }
            Dialog::Text(text) => text_prompt(frame, text, ink),
            Dialog::Form(form) => form_view(frame, form, ink, geometry),
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "text prompt view paints title, prompt, input, error, and footer in one bounded layout"
)]
fn text_prompt(frame: &mut Frame, dialog: &TextDialog, ink: &Ink) {
    let viewport = frame.area();
    let width = viewport.width.saturating_sub(4).min(64);
    let height = viewport.height.saturating_sub(2).min(8);
    if width < 4 || height < 4 {
        return;
    }
    let area = Rect::new(
        viewport.x + viewport.width.saturating_sub(width) / 2,
        viewport.y + viewport.height.saturating_sub(height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", dialog.title).bold().fg(ink.accent_text))
        .border_style(ink.border_control)
        .fg(ink.text)
        .bg(ink.surface_raised);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    frame.render_widget(
        Line::from(dialog.prompt.as_str()).fg(ink.text_secondary),
        row(inner, 0),
    );
    if inner.height > 2 {
        let input = row(inner, 2);
        frame.render_widget(Block::new().bg(ink.surface_recessed), input);
        let line = Line::from(vec![Span::styled(
            format!(" {}▏", dialog.input),
            Style::new().fg(ink.accent_text),
        )]);
        frame.render_widget(line, input);
    }
    if inner.height > 4 && !dialog.error.is_empty() {
        frame.render_widget(
            Line::from(vec![
                Span::styled("! ", Style::new().fg(ink.danger).bold()),
                Span::styled(dialog.error.as_str(), Style::new().fg(ink.danger)),
            ]),
            row(inner, 4),
        );
    }
    if inner.height > 5 {
        let footer = Line::from(vec![
            Span::styled(
                " Enter ",
                Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
            ),
            Span::styled("save  ", Style::new().fg(ink.text_secondary)),
            Span::styled(
                " Esc ",
                Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
            ),
            Span::styled("cancel", Style::new().fg(ink.text_secondary)),
        ]);
        frame.render_widget(footer, row(inner, inner.height.saturating_sub(1)));
    }
}

fn overlay_area(frame: &Frame, height: u16) -> Rect {
    let width = frame.area().width.saturating_sub(4).min(76);
    let height = frame.area().height.saturating_sub(2).min(height);
    Rect::new(
        (frame.area().width.saturating_sub(width)) / 2,
        (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "picker paints search, grouped matches, hints, and footer together"
)]
fn picker<T>(
    frame: &mut Frame,
    select: &SelectDialog<T>,
    ink: &Ink,
    geometry: &mut Geometry,
    footer: &str,
) {
    let area = overlay_area(frame, 24);
    if area.width < 2 || area.height < 2 {
        return;
    }
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} ", select.title()).bold().fg(ink.accent_text))
        .border_style(ink.border_control)
        .fg(ink.text)
        .bg(ink.surface_raised);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    frame.render_widget(block, area);
    let search = row(inner, 0);
    frame.render_widget(Block::new().bg(ink.surface_recessed), search);
    pair(
        frame,
        search,
        Line::from(format!(" ⌕  {}▏", select.query())).fg(ink.accent_text),
        Line::from(format!("{} matches ", select.matched_count())).fg(ink.muted),
    );
    let mut top = 2;
    let mut group = "";
    let max_hint = usize::from(inner.width).saturating_sub(24).clamp(12, 40);
    let start =
        (select.selected() + 1).saturating_sub(usize::from(inner.height.saturating_sub(4) / 2));
    for (index, item) in select.visible().enumerate().skip(start) {
        if top + 2 >= inner.height && item.group != group {
            break;
        }
        if item.group != group {
            group = item.group;
            frame.render_widget(
                Line::from(format!("─ {} ──", group.to_uppercase())).fg(ink.muted),
                row(inner, top),
            );
            top += 1;
        }
        if top >= inner.height.saturating_sub(1) {
            break;
        }
        let slot = row(inner, top);
        let active = index == select.selected();
        if active {
            frame.render_widget(Block::new().bg(ink.selected), slot);
        }
        let text = format!("{}  {}", if active { "›" } else { " " }, item.label);
        let hint = truncate_hint(&item.hint, max_hint);
        pair(
            frame,
            slot,
            Line::from(text).fg(if active { ink.accent_text } else { ink.text }),
            Line::from(format!(" {hint} "))
                .bg(ink.chip_fill)
                .fg(ink.text_secondary),
        );
        geometry.hits.push((slot, Hit::Pick(index)));
        top += 1;
    }
    frame.render_widget(
        Line::from(footer).fg(ink.muted),
        row(inner, inner.height.saturating_sub(1)),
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
            let base = Style::new().bg(if active {
                ink.selected
            } else {
                ink.surface_recessed
            });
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
                Span::styled(if active { "› " } else { "  " }, marker_style),
                Span::styled(field.label.clone(), label_style),
            ];
            if field.required {
                spans.push(Span::styled(" *", Style::new().fg(ink.warning)));
            }
            spans.push(Span::raw("   "));
            let display = form.values.display(index);
            match &field.kind {
                QuestionFieldKind::Text { .. } => {
                    if display.is_empty() {
                        spans.push(Span::styled("…", Style::new().fg(ink.faint)));
                    } else {
                        spans.push(Span::styled(display, Style::new().fg(ink.text_strong)));
                    }
                    if active {
                        spans.push(Span::styled("▌", Style::new().fg(ink.accent_text)));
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
                        format!("    {}", description.trim()),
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
fn form_view(frame: &mut Frame, form: &Form, ink: &Ink, geometry: &mut Geometry) {
    let viewport = frame.area();
    let width = viewport.width.saturating_sub(4).min(76);
    let max_height = viewport
        .height
        .saturating_sub(2)
        .max(2)
        .min(viewport.height);
    if width < 2 || max_height < 2 {
        geometry.form_safe = Some(false);
        return;
    }
    let content_width = width.saturating_sub(6).max(1);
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
    let desired_inner = fixed.saturating_add(total_fields);
    let panel_height = desired_inner.saturating_add(4).min(max_height).max(2);
    let area = Rect::new(
        viewport.x + viewport.width.saturating_sub(width) / 2,
        viewport.y + viewport.height.saturating_sub(panel_height) / 2,
        width,
        panel_height,
    );
    frame.render_widget(Clear, area);
    let title = if form.submitting {
        " Input requested  ·  submitting… "
    } else {
        " Input requested "
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title.bold().fg(ink.accent_text))
        .border_style(ink.border_control)
        .fg(ink.text)
        .bg(ink.surface_raised);
    let body = block.inner(area);
    frame.render_widget(block, area);

    let pad_y = u16::from(body.height >= desired_inner.saturating_add(2));
    let content_x = if body.width >= 4 { body.x + 2 } else { body.x };
    let content_width = body.width.saturating_sub(4);
    let content_height = body.height.saturating_sub(pad_y.saturating_mul(2));
    let capacity = content_height.saturating_sub(fixed);
    let focused_height = blocks
        .iter()
        .find(|block| block.index == form.index)
        .map_or(0, |block| block.height);
    let safe = content_width >= 12
        && content_height >= fixed
        && (blocks.is_empty() || (capacity > 0 && focused_height <= capacity));
    geometry.form_safe = Some(safe);
    if !safe {
        let lines = vec![
            Line::from(Span::styled(
                "terminal too small",
                Style::new().fg(ink.warning).bold(),
            )),
            Line::from(Span::styled("resize/Esc cancel", Style::new().fg(ink.text))),
        ];
        let message_area = if body.height >= 2 { body } else { viewport };
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: true }),
            message_area,
        );
        return;
    }
    let content = Rect::new(content_x, body.y + pad_y, content_width, content_height);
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
    let field_y = content.y + message_h + 1;
    let field_area = Rect::new(content.x, field_y, content.width, capacity);
    let error_row = Rect::new(content.x, field_y + capacity, content.width, 1);
    let footer_row = Rect::new(
        content.x,
        (error_row.y + 1).min(content.bottom().saturating_sub(1)),
        content.width,
        1,
    );
    let mut focused_start = 0;
    let mut focused_end = 0;
    let mut cursor = 0_u16;
    for block in &blocks {
        if block.index == form.index {
            focused_start = cursor;
            focused_end = cursor + block.height;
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
        let end = cursor + block.height;
        cursor = end;
        let visible_start = start.max(offset);
        let visible_end = end.min(offset.saturating_add(capacity));
        if visible_start >= visible_end {
            continue;
        }
        let y = field_area.y + (visible_start - offset);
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
        let line = Line::from(vec![
            Span::styled("! ", Style::new().fg(ink.danger).bold()),
            Span::styled(form.error.as_str(), Style::new().fg(ink.danger)),
        ]);
        label(frame, error_row, line);
    }
    let footer = if form.submitting {
        Line::from(Span::styled(
            " Submitting answer… ",
            Style::new().fg(ink.warning).bold(),
        ))
    } else {
        Line::from(vec![
            Span::styled(
                " Enter ",
                Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
            ),
            Span::styled("accept  ", Style::new().fg(ink.text_secondary)),
            Span::styled(
                " ^D ",
                Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
            ),
            Span::styled("decline  ", Style::new().fg(ink.text_secondary)),
            Span::styled(
                " Esc ",
                Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
            ),
            Span::styled("cancel", Style::new().fg(ink.text_secondary)),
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
                description: Some("Z".repeat(67)),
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
            .draw(|frame| form_view(frame, &form, &app.roles, &mut geometry))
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
        assert!(field_rect.height >= 3);
    }
}
