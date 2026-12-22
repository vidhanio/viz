//! The prompt: input, attachment chips, the model line, and the footer.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear},
};
use unicode_width::UnicodeWidthStr;
use viz_app::{EnvState, FleetState, ThreadContext, ThreadKey, protocol::ThreadStatus};

use super::{Ink, Render, context::format_tokens, label, pair, row, spinner};
use crate::{
    App,
    app::{Armed, Focus, Hit},
    attach::{AttachmentMeta, format_size},
    keymap::Command,
    threads::basename,
};

const MAX_INPUT_ROWS: u16 = 8;
/// Columns taken by the accent bar and the padding on both sides.
const GUTTER: u16 = 5;

fn pending_attachments(render: Render<'_>) -> Vec<AttachmentMeta> {
    render
        .drafts
        .attachments(&render.app.current_target())
        .iter()
        .map(AttachmentMeta::from_input)
        .collect()
}

impl App {
    /// Rows the prompt wants at `width`: padding, input, and the model line.
    pub(super) fn composer_height(&self, width: u16, render: Render<'_>) -> u16 {
        let mut measured = self.composer.clone();
        let input = measured
            .measure(width.saturating_sub(GUTTER).max(1))
            .preferred_rows
            .clamp(1, MAX_INPUT_ROWS);
        let extras = u16::from(!pending_attachments(render).is_empty())
            + u16::from(self.question_waiting(render.fleet)) * 2;
        input + extras + 4
    }

    pub(super) fn composer_card(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        render: Render<'_>,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        if area.width <= GUTTER || area.height == 0 {
            return;
        }
        let ink = &self.roles;
        let fleet = render.fleet;
        hits.push((area, Hit::Composer));
        let question = self
            .question_waiting(fleet)
            .then(|| self.pending_question(fleet))
            .flatten();
        let bar = if question.is_some() {
            ink.warning
        } else if self.busy(fleet) {
            ink.steer
        } else {
            ink.accent
        };
        frame.render_widget(Clear, area);
        // Too short for the full shape: drop the padding, keep the input.
        let roomy = area.height >= 5;
        let shell = Rect {
            height: area.height - u16::from(roomy),
            ..area
        };
        frame.render_widget(Block::new().bg(ink.surface), shell);
        for offset in 0..shell.height {
            frame.render_widget("┃".fg(bar), Rect::new(area.x, area.y + offset, 1, 1));
        }
        if roomy {
            let edge = Rect::new(area.x, area.bottom() - 1, area.width, 1);
            frame.render_widget(Block::new().bg(ink.canvas), edge);
            frame.render_widget(
                Line::from(vec![
                    "╹".fg(bar),
                    "▀".repeat(usize::from(area.width - 1)).fg(ink.surface),
                ]),
                edge,
            );
        }
        let inner = Rect {
            x: area.x + 3,
            y: area.y + u16::from(roomy),
            width: area.width - GUTTER,
            height: shell.height.saturating_sub(u16::from(roomy)),
        };
        let mut top = 0;
        if let Some((_, question)) = question
            && inner.height > 3
        {
            let banner = row(inner, 0);
            // Enter sends whatever has been typed instead.
            let cue = if self.composer.is_empty() {
                "enter to answer"
            } else {
                "ctrl+x a to answer"
            };
            pair(
                frame,
                banner,
                Line::from(question.message().replace('\n', " ")).fg(ink.text_strong),
                Line::from(cue).fg(ink.warning),
            );
            hits.push((banner, Hit::Question));
            top = 2;
        }
        let attachments = pending_attachments(render);
        let meta = row(inner, inner.height.saturating_sub(1));
        let below = 1 + u16::from(roomy) + u16::from(!attachments.is_empty());
        let input = Rect {
            y: inner.y + top,
            height: inner.height.saturating_sub(top + below).max(1),
            ..inner
        };
        self.input(frame, input.intersection(inner), fleet);
        if inner.height > 1 {
            frame.render_widget(self.model_spans(fleet), meta);
            hits.push((
                meta,
                Hit::Run(Command::Shared(viz_app::actions::Action::OpenModelPicker)),
            ));
        }
        if !attachments.is_empty() && inner.height > 2 {
            render_chips(
                frame,
                row(inner, inner.height - below),
                &attachments,
                ink,
                hits,
            );
        }
    }

    fn input(&self, frame: &mut Frame<'_>, area: Rect, fleet: &FleetState) {
        let ink = &self.roles;
        let mut input = self.composer.clone();
        input.set_style(Style::new().fg(ink.text_strong).bg(ink.surface));
        input.set_cursor_line_style(Style::new().bg(ink.surface));
        let focused = self.focus == Focus::Composer && self.dialogs.top().is_none();
        input.set_cursor_style(if focused {
            Style::new().fg(ink.surface).bg(ink.text_strong)
        } else {
            Style::new().fg(ink.text).bg(ink.surface)
        });
        let placeholder = if self.active().is_none() {
            "Ask anything…"
        } else if self.busy(fleet) {
            "Steer…"
        } else {
            ""
        };
        if focused && self.composer.is_empty() {
            // The caret sits on the placeholder instead of pushing it aside.
            frame.render_widget(super::panel::field("", "", placeholder, ink), row(area, 0));
            return;
        }
        frame.render_widget(&input, area);
    }

    fn model_spans(&self, fleet: &FleetState) -> Line<'static> {
        let ink = &self.roles;
        let Some(line) = self.model_line(&self.current_target(), fleet) else {
            return Line::default();
        };
        let mut spans = vec![
            line.model.fg(ink.text),
            "  ".into(),
            line.harness.fg(ink.muted),
        ];
        if let Some(thinking) = line.thinking {
            spans.push(" · ".fg(ink.faint));
            spans.push(thinking.fg(ink.warning));
        }
        Line::from(spans)
    }

    /// The line under the prompt: what is running or where this is, and what
    /// it has cost so far.
    pub(super) fn footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        context: Option<&ThreadContext>,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        if area.is_empty() {
            return;
        }
        let ink = &self.roles;
        let mut left = if self.busy(fleet) {
            let hint = if self.armed == Armed::Interrupt {
                "again to interrupt".fg(ink.steer)
            } else {
                "interrupt".fg(ink.muted)
            };
            let mut spans = vec![
                spinner(self.frame).fg(ink.steer),
                "  esc ".fg(ink.text),
                hint,
            ];
            if self.active_steering(fleet) {
                spans.push("   steering".fg(ink.steer));
            }
            spans
        } else if self.launching.is_some() {
            vec![spinner(self.frame).fg(ink.accent)]
        } else {
            vec![self.place(fleet).fg(ink.muted)]
        };
        if !fleet.env(&self.env).is_some_and(EnvState::is_connected) {
            left.push(format!("  @{} offline", self.env).fg(ink.danger));
        } else if fleet.envs().len() > 1 {
            left.push(format!("  @{}", self.env).fg(ink.faint));
        }
        let mut right = Vec::new();
        if let Some(context) = context {
            let running = context
                .subagents
                .iter()
                .filter(|child| {
                    matches!(child.status, ThreadStatus::Working | ThreadStatus::Steering)
                })
                .count();
            if running > 0 {
                right.push(format!("◉ {running}   ").fg(ink.delegated));
            }
            right.extend(usage_summary(context).map(|usage| format!("{usage}   ").fg(ink.muted)));
        }
        right.push("ctrl+p".fg(ink.text));
        right.push(" commands".fg(ink.muted));
        pair(frame, area, Line::from(left), Line::from(right));
        let palette = Rect {
            x: area.right().saturating_sub(15).max(area.x),
            width: area.width.min(15),
            ..area
        };
        hits.push((
            palette,
            Hit::Run(Command::Shared(
                viz_app::actions::Action::OpenCommandPalette,
            )),
        ));
    }

    /// Short name of the directory in play.
    fn place(&self, fleet: &FleetState) -> String {
        let Some(summary) = self.active().and_then(|key| Self::summary(fleet, key)) else {
            return tilde(self.new_thread_cwd(fleet));
        };
        match &summary.worktree {
            Some(worktree) => format!("{}:{}", basename(&summary.repo), basename(worktree)),
            None => tilde(&summary.cwd),
        }
    }

    pub(super) fn thread_dot(&self, key: &ThreadKey, fleet: &FleetState) -> Span<'static> {
        fleet.summary(key).map_or_else(
            || " ".into(),
            |summary| self.status_dot(summary.status, summary.unread),
        )
    }
}

/// `96.0k (48%) · $0.42`, with whichever parts are known.
fn usage_summary(context: &ThreadContext) -> Option<String> {
    let usage = context.usage.as_ref()?;
    let tokens = usage
        .context_used
        .map(|used| match super::context::percent(usage) {
            Some(percent) => format!("{} ({percent}%)", format_tokens(used)),
            None => format_tokens(used),
        });
    let cost = usage.cost_usd.map(|cost| format!("${cost:.2}"));
    let parts = [tokens, cost].into_iter().flatten().collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Abbreviates a home directory the way a shell prompt does.
pub(super) fn tilde(path: &str) -> String {
    for root in ["/home/", "/Users/"] {
        if let Some(rest) = path.strip_prefix(root) {
            return rest
                .split_once('/')
                .map_or_else(|| "~".to_owned(), |(_, rest)| format!("~/{rest}"));
        }
    }
    path.to_owned()
}

fn render_chips(
    frame: &mut Frame<'_>,
    area: Rect,
    attachments: &[AttachmentMeta],
    ink: &Ink,
    hits: &mut Vec<(Rect, Hit)>,
) {
    let mut x = area.x;
    for (index, attachment) in attachments.iter().enumerate() {
        let remaining = area.right().saturating_sub(x);
        if remaining == 0 {
            break;
        }
        let text = format!(" {} {} ", attachment.name, format_size(attachment.size));
        let width = u16::try_from(UnicodeWidthStr::width(text.as_str()))
            .unwrap_or(u16::MAX)
            .min(remaining);
        let slot = Rect::new(x, area.y, width, 1);
        label(
            frame,
            slot,
            Line::from(text.bg(ink.chip_fill).fg(ink.text_secondary)),
        );
        hits.push((slot, Hit::Detach(index)));
        x = x.saturating_add(width).saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::tilde;

    #[test]
    fn home_directories_abbreviate() {
        assert_eq!(tilde("/home/sam/work/viz"), "~/work/viz");
        assert_eq!(tilde("/Users/sam"), "~");
        assert_eq!(tilde("/srv/viz"), "/srv/viz");
    }
}
