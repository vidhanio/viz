//! Composer card: input, pending attachment chips, session/new-thread meta,
//! and action keycaps.

use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Rect,
    },
    style::{Style, Stylize as _},
    text::{Line, Span, Text},
    widgets::{Block, Clear},
};
use unicode_width::UnicodeWidthStr;
use viz_app::{Drafts, FleetState, ThreadContext};

use super::{Ink, inset, label, pair};
use crate::{
    App,
    app::{Focus, Hit},
    attach::{AttachmentMeta, format_size},
    pickers::{effective_harness, effective_model},
};

pub(super) fn has_pending_attachments(app: &App, drafts: &Drafts) -> bool {
    app.active().map_or_else(
        || !drafts.new_attachments(&app.env).is_empty(),
        |key| !drafts.attachments(key).is_empty(),
    )
}

fn pending_attachment_meta(app: &App, drafts: &Drafts) -> Vec<AttachmentMeta> {
    let inputs = app.active().map_or_else(
        || drafts.new_attachments(&app.env),
        |key| drafts.attachments(key),
    );
    inputs.iter().map(AttachmentMeta::from_input).collect()
}

impl App {
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "layout measures independent attachment-chip and question-banner rows"
    )]
    pub(super) fn chat_areas(
        &self,
        lane: Rect,
        has_attachments: bool,
        question_waiting: bool,
    ) -> (Rect, Rect, Rect) {
        let composer_width = lane.width.saturating_sub(4).max(1);
        let mut measured = self.composer.clone();
        let input_rows = measured.measure(composer_width).preferred_rows.clamp(1, 6);
        let desired = input_rows
            .saturating_add(3)
            .saturating_add(u16::from(has_attachments))
            .saturating_add(u16::from(question_waiting));
        let max_composer = lane.height.saturating_sub(1).min(desired);
        let composer_height = desired.min(max_composer).min(lane.height);
        let timeline_height = lane
            .height
            .saturating_sub(composer_height)
            .saturating_sub(1);
        let timeline = Rect::new(lane.x, lane.y, lane.width, timeline_height);
        let composer = Rect::new(
            lane.x,
            lane.y + timeline_height,
            lane.width,
            composer_height,
        );
        let gap = Rect::new(
            lane.x,
            lane.y + timeline_height + composer_height,
            lane.width,
            lane.height
                .saturating_sub(timeline_height + composer_height)
                .min(1),
        );
        (timeline, composer, gap)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "composer card paints input, attachment chips, session meta, and keycaps together"
    )]
    pub(super) fn composer_card(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        drafts: &Drafts,
        context: Option<&ThreadContext>,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let ink = &self.roles;
        let busy = self.busy(fleet);
        let steering = self.active_steering(fleet);
        let question_waiting = self.question_waiting(fleet);
        let question_pending = self.pending_question(fleet).is_some();
        let border = if busy { ink.steer } else { ink.border_control };
        let title = if steering {
            " ◆ Steering "
        } else if busy {
            " Steer "
        } else {
            " Prompt "
        };
        let block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .title(title)
            .border_style(border)
            .bg(ink.surface);
        frame.render_widget(Clear, area);
        let inner = inset(block.inner(area), 1);
        let attachments = pending_attachment_meta(self, drafts);
        let chips_height = u16::from(!attachments.is_empty());
        let banner_height = u16::from(question_waiting);
        let [banner, input, chips, meta] = Layout::vertical([
            Length(banner_height),
            Min(0),
            Length(chips_height),
            Length(1),
        ])
        .areas(inner);
        frame.render_widget(block, area);
        if question_waiting && banner.height > 0 && banner.width > 0 {
            frame.render_widget(Block::new().bg(ink.surface), banner);
            label(
                frame,
                banner,
                Line::from("? Question waiting — press Alt+Q to answer")
                    .fg(ink.warning)
                    .bold(),
            );
            hits.push((banner, Hit::Question));
        }
        if input.height > 0 && input.width > 0 {
            let mut styled = self.composer.clone();
            styled.set_style(Style::new().fg(ink.text).bg(ink.surface));
            styled.set_cursor_line_style(Style::new().bg(ink.surface));
            let focused = self.focus == Focus::Composer && self.dialogs.top().is_none();
            styled.set_cursor_style(if focused {
                Style::new()
                    .fg(if busy { ink.on_steer } else { ink.on_accent })
                    .bg(if busy { ink.steer } else { ink.accent })
            } else {
                Style::new().fg(ink.text).bg(ink.surface)
            });
            let placeholder = if self.active().is_none() {
                "Start a thread — type a prompt and press Enter"
            } else if question_waiting {
                "Answer the question above, or type a follow-up…"
            } else if question_pending {
                "Question waiting — Alt+Q"
            } else if busy {
                "Steer the running turn…"
            } else {
                "Type a message…"
            };
            styled.set_styled_placeholder(Text::from(Line::from(Span::styled(
                placeholder.to_owned(),
                Style::new().fg(ink.faint).bg(ink.surface),
            ))));
            frame.render_widget(&styled, input);
        }
        if !attachments.is_empty() && chips.height > 0 {
            render_chips(frame, chips, &attachments, ink, hits);
        }
        let mut parts = Vec::new();
        if let Some(context) = context {
            let session = &context.session;
            parts.push(
                format!(
                    "{} · {} · {}  ",
                    session.harness.as_deref().unwrap_or("default"),
                    session.settings.model.as_deref().unwrap_or("default"),
                    session.settings.thinking.as_deref().unwrap_or("auto")
                )
                .fg(ink.text_secondary),
            );
            parts.push(
                format!(" {:?} ", session.presence)
                    .fg(ink.info)
                    .bg(ink.chip_fill),
            );
        } else {
            let pending = self.pending_new_settings(&self.env);
            let harnesses = fleet
                .env(&self.env)
                .map_or(&[][..], |state| state.workspace.harnesses());
            let harness = effective_harness(harnesses, pending.harness.as_deref());
            let harness_name = pending
                .harness
                .as_deref()
                .or_else(|| harness.map(|info| info.id.as_str()))
                .unwrap_or("default");
            let model = effective_model(harness, pending.model.as_deref())
                .unwrap_or_else(|| "default".to_owned());
            let thinking = pending.thinking.as_deref().unwrap_or("auto");
            parts.push(
                format!("new thread · {harness_name} · {model} · {thinking}  ")
                    .fg(ink.text_secondary),
            );
        }
        let action_ink = if busy { ink.steer } else { ink.accent_text };
        pair(
            frame,
            meta,
            Line::from(parts),
            Line::from(vec![
                keycap(" Enter ", ink),
                if busy { " steer  " } else { " send  " }.fg(action_ink),
                keycap(" Ctrl+P ", ink),
                "  ".into(),
                keycap(" F1 ", ink),
            ]),
        );
    }
}

fn keycap(text: &'static str, ink: &Ink) -> Span<'static> {
    Span::styled(text, Style::new().bg(ink.chip_fill).fg(ink.text_secondary))
}

fn render_chips(
    frame: &mut Frame<'_>,
    area: Rect,
    attachments: &[AttachmentMeta],
    ink: &Ink,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let mut x = area.x;
    let end = area.right();
    for (index, attachment) in attachments.iter().enumerate() {
        if x >= end {
            break;
        }
        let text = format!(
            "[📎 {} · {}]",
            attachment.name,
            format_size(attachment.size)
        );
        let width = u16::try_from(UnicodeWidthStr::width(text.as_str())).unwrap_or(u16::MAX);
        let remaining = end.saturating_sub(x);
        if remaining == 0 {
            break;
        }
        let chip_width = width.min(remaining);
        let slot = Rect::new(x, area.y, chip_width, 1);
        let line = Line::from(Span::styled(
            text,
            Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
        ));
        label(frame, slot, line);
        hits.push((slot, Hit::Detach(index)));
        x = x.saturating_add(chip_width).saturating_add(1);
    }
}
