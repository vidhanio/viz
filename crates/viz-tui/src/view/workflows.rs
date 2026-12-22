//! Modal overlays for search, subscription usage, delete confirmation, and
//! inline text prompts.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};
use viz_app::{
    EnvId, FleetState,
    protocol::{SubscriptionUsage, UsageStatus, UsageWindow},
    short_thread_id,
};

use super::{Geometry, Ink, label, panel, row, text::wrap_lines};
use crate::{
    app::Hit,
    dialog::{ConfirmChoice, ConfirmDialog, SearchDialog, SearchHitRow, TextPrompt, UsageDialog},
};

pub(super) fn search(
    frame: &mut Frame<'_>,
    search: &SearchDialog,
    fleet: &FleetState,
    ink: &Ink,
    geometry: &mut Geometry,
    tick: usize,
) {
    const ROWS_PER_HIT: usize = 3;
    let most = usize::from(frame.area().height) * 2 / 3;
    let wanted = (search.hits().len() * ROWS_PER_HIT).clamp(1, most) + 2;
    let Some(area) = panel::open(frame, "Search messages", panel::WIDE, wanted, ink, geometry)
    else {
        return;
    };
    let field = panel::field(search.query(), "", "Search", ink);
    frame.render_widget(field, row(area, 0));
    let list = Rect {
        y: area.y + 2,
        height: area.height.saturating_sub(2),
        ..area
    };
    if search.hits().is_empty() {
        let line = if let Some(error) = search.error().or_else(|| search.warning()) {
            Line::from(error).fg(ink.danger)
        } else if search.loading() {
            Line::from(super::spinner(tick)).fg(ink.muted)
        } else if search.searched() {
            Line::from("No results").fg(ink.muted)
        } else {
            Line::default()
        };
        label(frame, row(list, 0), line);
        return;
    }
    if let Some(warning) = search.warning() {
        label(frame, row(area, 1), Line::from(warning).fg(ink.warning));
    }
    let visible = (usize::from(list.height) / ROWS_PER_HIT).max(1);
    let start = search
        .selected()
        .saturating_sub(visible / 2)
        .min(search.hits().len().saturating_sub(visible));
    let multi_env = fleet.envs().len() > 1;
    for (offset, (index, hit)) in search
        .hits()
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
    {
        let top = u16::try_from(offset * ROWS_PER_HIT).unwrap_or(u16::MAX);
        let slot = Rect {
            x: list.x - 2,
            y: list.y.saturating_add(top),
            width: list.width + 4,
            height: 2,
        }
        .intersection(frame.area());
        let highlighted = index == search.selected();
        let (title, snippet, matched) = if highlighted {
            frame.render_widget(Block::new().bg(ink.accent), slot);
            let style = Style::new().fg(ink.on_accent);
            (style.bold(), style, style.bold().underlined())
        } else {
            (
                Style::new().fg(ink.text_strong),
                Style::new().fg(ink.muted),
                Style::new().fg(ink.accent_text).bold(),
            )
        };
        let mut heading = vec![Span::styled(hit_title(hit), title)];
        if multi_env {
            heading.push(Span::styled(format!("  @{}", hit.env), snippet));
        }
        let text = super::inset(slot, 2);
        label(frame, row(text, 0), Line::from(heading));
        let excerpt = highlight_snippet(&hit.snippet, search.query(), snippet, matched);
        label(frame, row(text, 1), Line::from(excerpt));
        geometry.hits.push((slot, Hit::Pick(index)));
    }
}

fn hit_title(hit: &SearchHitRow) -> String {
    let title = hit.thread_title.trim();
    if title.is_empty() {
        short_thread_id(&hit.thread_id)
    } else {
        title.to_owned()
    }
}

fn clean_snippet(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn highlight_snippet(
    snippet: &str,
    query: &str,
    base: Style,
    matched: Style,
) -> Vec<Span<'static>> {
    let snippet = clean_snippet(snippet);
    if snippet.is_empty() {
        return Vec::new();
    }
    if !snippet.is_ascii() || !query.is_ascii() {
        return vec![Span::styled(snippet, base)];
    }
    let lower = snippet.to_ascii_lowercase();
    let tokens = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    let mut spans = Vec::new();
    let mut plain_start = 0_usize;
    let mut index = 0_usize;
    while index < snippet.len() {
        let next = tokens
            .iter()
            .filter_map(|token| {
                lower[index..]
                    .find(token.as_str())
                    .map(|found| (index + found, token.len()))
            })
            .min_by_key(|(start, _)| *start);
        let Some((start, len)) = next else {
            break;
        };
        if start > plain_start {
            spans.push(Span::styled(snippet[plain_start..start].to_owned(), base));
        }
        spans.push(Span::styled(
            snippet[start..start + len].to_owned(),
            matched,
        ));
        plain_start = start + len;
        index = plain_start;
    }
    if plain_start < snippet.len() {
        spans.push(Span::styled(snippet[plain_start..].to_owned(), base));
    }
    spans
}

/// Usage rows visible at once, above the footer.
pub fn usage_visible_rows(viewport: Rect, content_rows: usize) -> usize {
    usize::from(panel::content_height(viewport, content_rows + 2).saturating_sub(2))
}

pub(super) fn usage(
    frame: &mut Frame<'_>,
    usage: &UsageDialog,
    fleet: &FleetState,
    ink: &Ink,
    geometry: &mut Geometry,
    tick: usize,
) {
    let content_rows = usage.content_rows(fleet);
    let visible = usage_visible_rows(frame.area(), content_rows);
    let Some(area) = panel::open(frame, "Usage", panel::WIDE, content_rows + 2, ink, geometry)
    else {
        return;
    };
    let lines = usage_lines(usage, fleet, ink, usize::from(area.width));
    let scroll = usage.scroll.min(lines.len().saturating_sub(visible));
    for (index, line) in lines.into_iter().skip(scroll).take(visible).enumerate() {
        frame.render_widget(line, row(area, u16::try_from(index).unwrap_or(u16::MAX)));
    }
    let footer = if usage.loading() {
        Line::from(super::spinner(tick)).fg(ink.muted)
    } else {
        Line::from(vec!["r".fg(ink.text), " refresh".fg(ink.muted)])
    };
    frame.render_widget(footer, row(area, area.height.saturating_sub(1)));
}

fn usage_lines(
    usage: &UsageDialog,
    fleet: &FleetState,
    ink: &Ink,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(error) = &usage.error {
        lines.push(Line::from(error.clone()).fg(ink.danger));
    }
    let multi_env = fleet.envs().len() > 1;
    let mut reported = 0_usize;
    for env in fleet.envs() {
        for subscription in env.workspace.subscriptions() {
            reported = reported.saturating_add(1);
            lines.extend(provider_lines(&env.id, subscription, multi_env, ink, width));
            lines.push(Line::default());
        }
    }
    if reported == 0 {
        lines.push(Line::from(Span::styled(
            "No subscriptions",
            Style::new().fg(ink.muted),
        )));
    }
    lines
}

fn provider_lines(
    env: &EnvId,
    subscription: &SubscriptionUsage,
    multi_env: bool,
    ink: &Ink,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut header = vec![Span::styled(
        subscription.provider.display_name().to_owned(),
        Style::new().fg(ink.text_strong).bold(),
    )];
    if let Some(plan) = subscription
        .plan
        .as_deref()
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
    {
        header.push(Span::styled(
            format!("  {plan}"),
            Style::new().fg(ink.muted),
        ));
    }
    if multi_env {
        header.push(Span::styled(
            format!("  @{env}"),
            Style::new().fg(ink.faint),
        ));
    }
    header.push(Span::raw("  "));
    let (label, style) = usage_status(&subscription.status, ink);
    header.push(Span::styled(label, style));
    lines.push(Line::from(header));
    match &subscription.status {
        UsageStatus::Available => {}
        UsageStatus::Stale { message } | UsageStatus::Unavailable { message } => {
            lines.push(Line::from(Span::styled(
                message.trim().to_owned(),
                Style::new().fg(ink.danger),
            )));
        }
        UsageStatus::Unsupported { message } => {
            if let Some(message) = message
                .as_deref()
                .map(str::trim)
                .filter(|message| !message.is_empty())
            {
                lines.push(Line::from(Span::styled(
                    message.to_owned(),
                    Style::new().fg(ink.muted),
                )));
            }
        }
    }
    if subscription.windows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No limits reported",
            Style::new().fg(ink.muted),
        )));
    } else {
        for window in &subscription.windows {
            lines.push(window_line(window, ink, width));
        }
    }
    lines
}

/// Names only the states that explain missing or old numbers.
fn usage_status(status: &UsageStatus, ink: &Ink) -> (&'static str, Style) {
    match status {
        UsageStatus::Available => ("", Style::new()),
        UsageStatus::Stale { .. } => ("stale", Style::new().fg(ink.warning)),
        UsageStatus::Unsupported { .. } => ("not supported", Style::new().fg(ink.muted)),
        UsageStatus::Unavailable { .. } => ("unavailable", Style::new().fg(ink.danger)),
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "usage percentages and bar cells are small UI values"
)]
fn window_line(window: &UsageWindow, ink: &Ink, width: usize) -> Line<'static> {
    let percent = if window.used_percent.is_finite() {
        window.used_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let bar_width = width.saturating_sub(46).clamp(8, 28);
    let filled = ((percent / 100.0) * bar_width as f32).round() as usize;
    let filled = filled.min(bar_width);
    let color = if percent >= 85.0 {
        ink.danger
    } else if percent >= 65.0 {
        ink.warning
    } else {
        ink.accent_text
    };
    let mut spans = vec![
        Span::styled(
            format!("{:<9}", window.label),
            Style::new().fg(ink.text_strong),
        ),
        Span::styled("━".repeat(filled), Style::new().fg(color)),
        Span::styled(
            "━".repeat(bar_width.saturating_sub(filled)),
            Style::new().fg(ink.hairline),
        ),
        Span::styled(
            format!(" {:>5}", format_percent(window.used_percent)),
            Style::new().fg(ink.text_secondary),
        ),
    ];
    if let Some(resets) = window.resets_at {
        spans.push(Span::styled(
            format!("  resets {}", format_reset(resets)),
            Style::new().fg(ink.muted),
        ));
    }
    Line::from(spans)
}

pub(super) fn format_percent(percent: f32) -> String {
    let clamped = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let rounded = (clamped * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < 0.0001 {
        format!("{rounded:.0}%")
    } else {
        format!("{rounded:.1}%")
    }
}

pub(super) fn format_reset(timestamp_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(timestamp_ms).map_or_else(
        |_error| "unknown".to_owned(),
        |timestamp| timestamp.strftime("%b %-d %H:%M UTC").to_string(),
    )
}

pub(super) fn confirm(
    frame: &mut Frame<'_>,
    confirm: &ConfirmDialog,
    ink: &Ink,
    geometry: &mut Geometry,
) {
    let width = usize::from(frame.area().width.saturating_sub(4).min(panel::NARROW))
        .saturating_sub(usize::from(panel::PAD) * 2)
        .max(1);
    let mut lines = wrap_lines(
        &[
            confirm.title.clone().fg(ink.text_strong),
            format!("  @{}", confirm.key.env).fg(ink.faint),
        ],
        width,
    );
    if let Some(worktree) = &confirm.worktree {
        let warning = format!(
            "{worktree} goes too unless it has local changes. Ignored files like .env are lost."
        );
        lines.push(Line::default());
        lines.extend(wrap_lines(&[warning.fg(ink.warning)], width));
    }
    let needed = lines.len() + 2;
    let content = panel::open(
        frame,
        "Delete thread?",
        panel::NARROW,
        needed,
        ink,
        geometry,
    )
    .filter(|area| usize::from(area.height) >= needed && area.width >= 20);
    geometry.form_safe = Some(content.is_some());
    let Some(area) = content else {
        let notice = Rect {
            height: frame.area().height.min(1),
            ..frame.area()
        };
        frame.render_widget(Clear, notice);
        let text = Line::from("Terminal too small, esc to cancel");
        frame.render_widget(text.fg(ink.warning).bg(ink.surface_raised), notice);
        return;
    };
    let buttons = row(area, area.height - 1);
    for (index, line) in lines.into_iter().enumerate() {
        frame.render_widget(line, row(area, u16::try_from(index).unwrap_or(u16::MAX)));
    }
    let mut right = buttons.right();
    for (choice, text) in [
        (ConfirmChoice::Delete, " Delete "),
        (ConfirmChoice::Cancel, " Cancel "),
    ] {
        let style = match (choice == confirm.selected, choice) {
            (false, _) => Style::new().fg(ink.muted),
            (true, ConfirmChoice::Delete) => Style::new().bg(ink.danger).fg(ink.canvas).bold(),
            (true, ConfirmChoice::Cancel) => Style::new().bg(ink.accent).fg(ink.on_accent).bold(),
        };
        right = right.saturating_sub(8);
        let slot = Rect::new(right, buttons.y, 8, 1);
        frame.render_widget(Line::styled(text, style), slot);
        geometry.hits.push((slot, Hit::Confirm(choice)));
        right = right.saturating_sub(1);
    }
}

pub(super) fn prompt(
    frame: &mut Frame<'_>,
    prompt: &TextPrompt,
    ink: &Ink,
    geometry: &mut Geometry,
) {
    let rows = if prompt.error.is_some() { 3 } else { 1 };
    let Some(area) = panel::open(frame, prompt.title, panel::NARROW, rows, ink, geometry) else {
        return;
    };
    let text = prompt.input.text();
    let (before, after) = text.split_at(prompt.input.cursor().min(text.len()));
    // Keep the caret in view when the text outgrows the field.
    let field = panel::field(before, after, prompt.hint, ink);
    let caret = u16::try_from(Line::from(before).width()).unwrap_or(u16::MAX);
    let scroll = caret.saturating_sub(area.width.saturating_sub(1));
    frame.render_widget(Paragraph::new(field).scroll((0, scroll)), row(area, 0));
    if let Some(error) = &prompt.error {
        label(
            frame,
            row(area, 2),
            Line::from(error.as_str()).fg(ink.danger),
        );
    }
}

#[cfg(test)]
mod tests;
