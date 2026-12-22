//! Right context panel: only what the open thread actually has to say.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear},
};
use viz_app::{
    FleetState, ThreadContext,
    context::{BotContext, ContextUsage, SubagentSummary},
    protocol::{HarnessProbeState, PlanStatus, ThreadStatus},
};

use super::{
    plan,
    text::{Ink, clip_spans, wrap_spans},
};
use crate::app::Hit;

#[derive(Debug)]
struct PanelRow {
    spans: Vec<Span<'static>>,
    hit: Option<Hit>,
}

struct PanelBuilder<'a> {
    ink: &'a Ink,
    width: usize,
    rows: Vec<PanelRow>,
}

impl PanelBuilder<'_> {
    /// Starts a section, set apart from whatever came before it.
    fn section(&mut self, title: &str) {
        if !self.rows.is_empty() {
            self.rows.push(PanelRow {
                spans: Vec::new(),
                hit: None,
            });
        }
        self.text(title, self.ink.text_strong);
        if let Some(row) = self.rows.last_mut() {
            row.spans = std::mem::take(&mut row.spans)
                .into_iter()
                .map(Span::bold)
                .collect();
        }
    }

    fn text(&mut self, text: &str, color: Color) {
        let span = Span::styled(text.to_owned(), Style::new().fg(color));
        for spans in wrap_spans(&[span], self.width) {
            self.rows.push(PanelRow { spans, hit: None });
        }
    }

    fn usage(&mut self, usage: &ContextUsage) {
        if usage.context_used.is_none() && usage.cost_usd.is_none() {
            return;
        }
        self.section("Context");
        if let Some(used) = usage.context_used {
            self.text(&format!("{} tokens", format_tokens(used)), self.ink.muted);
        }
        if let Some(percent) = percent(usage) {
            let color = match percent {
                85.. => self.ink.danger,
                65.. => self.ink.warning,
                _ => self.ink.muted,
            };
            self.text(&format!("{percent}% used"), color);
        }
        if let Some(cost) = usage.cost_usd {
            self.text(&format!("${cost:.2} spent"), self.ink.muted);
        }
    }

    fn subagents(&mut self, subagents: &[SubagentSummary]) {
        if subagents.is_empty() {
            return;
        }
        self.section("Subagents");
        for child in subagents {
            let ink = self.ink;
            let (glyph, color) = match child.status {
                ThreadStatus::Working => ("●", ink.accent),
                ThreadStatus::Steering => ("●", ink.steer),
                ThreadStatus::WaitingQuestion => ("●", ink.warning),
                ThreadStatus::Error => ("●", ink.danger),
                ThreadStatus::Idle => ("✓", ink.success),
            };
            let mut spans = vec![
                Span::styled(format!("{glyph} "), Style::new().fg(color)),
                Span::styled(child.title.clone(), Style::new().fg(ink.muted)),
            ];
            if let Some(env) = &child.env_badge {
                spans.push(Span::styled(format!(" {env}"), Style::new().fg(ink.faint)));
            }
            self.rows.push(PanelRow {
                spans: clip_spans(&spans, self.width),
                hit: Some(Hit::Open(child.key.clone())),
            });
        }
    }

    fn bot(&mut self, bot: &BotContext) {
        self.section("Bot");
        if bot.discord_connected {
            self.text("Discord connected", self.ink.muted);
        } else {
            self.text("Discord offline", self.ink.warning);
        }
        if let Some(timer) = &bot.next_timer {
            self.text(
                &format!("Next {}", super::workflows::format_reset(timer.due_at)),
                self.ink.muted,
            );
            self.text(&timer.prompt, self.ink.faint);
        }
    }
}

fn build_rows(context: &ThreadContext, title: &str, ink: &Ink, width: usize) -> Vec<PanelRow> {
    let mut panel = PanelBuilder {
        ink,
        width,
        rows: Vec::new(),
    };
    if !title.is_empty() {
        panel.section(title);
    }
    match &context.session.probe_state {
        Some(
            HarnessProbeState::NeedsAuth { message } | HarnessProbeState::Unavailable { message },
        ) => panel.text(message.trim(), ink.danger),
        Some(
            HarnessProbeState::Unprobed
            | HarnessProbeState::Probing
            | HarnessProbeState::Ready
            | HarnessProbeState::Stale { .. },
        )
        | None => {}
    }
    if let Some(usage) = &context.usage {
        panel.usage(usage);
    }
    if context
        .plan
        .iter()
        .any(|entry| entry.status != PlanStatus::Completed)
    {
        panel.section("Todo");
        for line in plan::render_entries(&context.plan, width, ink) {
            panel.rows.push(PanelRow {
                spans: clip_spans(&line.spans, width),
                hit: None,
            });
        }
    }
    panel.subagents(&context.subagents);
    if let Some(bot) = &context.bot {
        panel.bot(bot);
    }
    panel.rows
}

/// Paints the panel into `area` and returns how far it can scroll.
#[expect(
    clippy::too_many_arguments,
    reason = "panel painting takes the frame, projections, palette, scroll offset, and hit sink"
)]
pub(super) fn render_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    context: Option<&ThreadContext>,
    fleet: &FleetState,
    ink: &Ink,
    scroll: usize,
    hits: &mut Vec<(Rect, Hit)>,
) -> usize {
    frame.render_widget(Clear, area);
    frame.render_widget(Block::new().bg(ink.sidebar).fg(ink.text), area);
    let inner = area.inner(Margin::new(2, 1));
    let Some(context) = context.filter(|_| inner.width > 0 && inner.height > 0) else {
        return 0;
    };
    let title = fleet
        .summary(&context.key)
        .map_or("", |summary| summary.title.trim());
    let rows = build_rows(context, title, ink, usize::from(inner.width));
    let viewport = usize::from(inner.height);
    let max_scroll = rows.len().saturating_sub(viewport);
    for (offset, line) in rows
        .into_iter()
        .skip(scroll.min(max_scroll))
        .take(viewport)
        .enumerate()
    {
        let slot = super::row(inner, u16::try_from(offset).unwrap_or(u16::MAX));
        frame.render_widget(Line::from(line.spans), slot);
        hits.extend(line.hit.map(|hit| (slot, hit)));
    }
    max_scroll
}

pub(super) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}.{}M", tokens / 1_000_000, (tokens % 1_000_000) / 100_000)
    } else if tokens >= 1_000 {
        format!("{}.{}k", tokens / 1_000, (tokens % 1_000) / 100)
    } else {
        tokens.to_string()
    }
}

/// How full the context window is.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the ratio is clamped to 0..=1 before it becomes a percentage"
)]
pub(super) fn percent(usage: &ContextUsage) -> Option<u32> {
    let ratio = usage.context_ratio.filter(|ratio| ratio.is_finite())?;
    Some((ratio.clamp(0.0, 1.0) * 100.0).round() as u32)
}

#[cfg(test)]
mod tests;
