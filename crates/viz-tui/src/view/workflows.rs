//! Modal overlays for search, subscription usage, delete confirmation, and
//! inline text prompts.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Modifier, Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear},
};
use viz_app::{
    EnvId, FleetState,
    protocol::{SubscriptionUsage, UsageStatus, UsageWindow},
    short_thread_id,
};

use super::{Geometry, Ink, label, row, text::wrap_spans};
use crate::{
    app::Hit,
    dialog::{ConfirmChoice, ConfirmDialog, SearchDialog, SearchHitRow, TextPrompt, UsageDialog},
};

fn modal_area(frame: &Frame<'_>, max_width: u16, height: u16) -> Rect {
    let width = frame.area().width.saturating_sub(4).min(max_width);
    let height = frame.area().height.saturating_sub(2).min(height);
    Rect::new(
        (frame.area().width.saturating_sub(width)) / 2,
        (frame.area().height.saturating_sub(height)) / 2,
        width,
        height,
    )
}

fn modal_block<'a>(title: &'a str, ink: &Ink) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {title} ").bold().fg(ink.accent_text))
        .border_style(ink.border_control)
        .fg(ink.text)
        .bg(ink.surface_raised)
}

pub(super) fn match_count(count: usize) -> String {
    if count == 1 {
        "1 match ".to_owned()
    } else {
        format!("{count} matches ")
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "search overlay paints query, status, snippet hits, highlighting, and footer together"
)]
pub(super) fn search(
    frame: &mut Frame<'_>,
    search: &SearchDialog,
    fleet: &FleetState,
    ink: &Ink,
    geometry: &mut Geometry,
) {
    let extra = u16::try_from(search.hits().len().saturating_mul(2)).unwrap_or(u16::MAX);
    let desired = 8_u16.saturating_add(extra);
    let area = modal_area(frame, 96, desired);
    if area.width < 8 || area.height < 8 {
        return;
    }
    let block = modal_block("Search transcripts", ink);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    if inner.width == 0 || inner.height < 4 {
        return;
    }
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let query_row = row(inner, 0);
    frame.render_widget(Block::new().bg(ink.surface_recessed), query_row);
    let right = if search.loading() {
        Line::from("searching… ").fg(ink.warning)
    } else if search.error().is_some() {
        Line::from("error ").fg(ink.danger)
    } else if search.searched() {
        Line::from(match_count(search.hits().len())).fg(ink.muted)
    } else {
        Line::from("")
    };
    super::pair(
        frame,
        query_row,
        Line::from(format!(" ⌕  {}▏", search.query())).fg(ink.accent_text),
        right,
    );
    let status_row = row(inner, 1);
    if let Some(error) = search.error() {
        label(
            frame,
            status_row,
            Line::from(vec![
                Span::styled("! ", Style::new().fg(ink.danger).bold()),
                Span::styled(error.to_owned(), Style::new().fg(ink.danger)),
            ]),
        );
    } else if let Some(warning) = search.warning() {
        label(
            frame,
            status_row,
            Line::from(vec![
                Span::styled("! ", Style::new().fg(ink.warning).bold()),
                Span::styled(warning.to_owned(), Style::new().fg(ink.warning)),
            ]),
        );
    } else if search.query().trim().is_empty() {
        let envs = fleet
            .envs()
            .iter()
            .filter(|env| env.is_connected())
            .map(|env| format!("@{}", env.id))
            .collect::<Vec<_>>()
            .join(", ");
        let hint = if envs.is_empty() {
            "No connected environments".to_owned()
        } else {
            format!("Type to search across {envs}")
        };
        label(frame, status_row, Line::from(hint).fg(ink.muted));
    } else if search.loading() && search.hits().is_empty() {
        label(
            frame,
            status_row,
            Line::from("◐ Searching…").fg(ink.warning),
        );
    } else if search.searched() && search.hits().is_empty() {
        label(frame, status_row, Line::from("No matches").fg(ink.muted));
    }
    let list_height = usize::from(inner.height.saturating_sub(4));
    let per_item = 2_usize;
    let visible = (list_height / per_item).max(1);
    let selected = search.selected();
    let start = selected.saturating_sub(visible / 2);
    let multi_env = fleet.envs().len() > 1;
    let list_top = inner.y.saturating_add(3);
    for (offset, index) in (start..search.hits().len()).take(visible).enumerate() {
        let Some(hit) = search.hits().get(index) else {
            break;
        };
        let active = index == selected;
        let title_slot = Rect::new(
            inner.x,
            list_top.saturating_add(u16::try_from(offset * per_item).unwrap_or(u16::MAX)),
            inner.width,
            1,
        );
        let snippet_slot = Rect::new(inner.x, title_slot.y.saturating_add(1), inner.width, 1);
        if active {
            frame.render_widget(Block::new().bg(ink.selected), title_slot);
            frame.render_widget(Block::new().bg(ink.selected), snippet_slot);
        } else {
            frame.render_widget(Block::new().bg(ink.surface_raised), title_slot);
            frame.render_widget(Block::new().bg(ink.surface_raised), snippet_slot);
        }
        let title = hit_title(hit);
        let mut title_spans = vec![
            Span::styled(
                if active { "› " } else { "  " },
                Style::new().fg(ink.accent_text).bold(),
            ),
            Span::styled(
                title,
                Style::new()
                    .fg(if active {
                        ink.accent_text
                    } else {
                        ink.text_strong
                    })
                    .bold(),
            ),
        ];
        if multi_env {
            title_spans.push(Span::styled(
                format!(" @{} ", hit.env),
                Style::new().fg(ink.info).bg(ink.chip_fill),
            ));
        }
        label(frame, title_slot, Line::from(title_spans));
        let snippet_style = Style::new().fg(if active {
            ink.text_strong
        } else {
            ink.text_secondary
        });
        let match_style = Style::new()
            .fg(ink.accent_text)
            .add_modifier(Modifier::BOLD);
        let mut snippet_spans = vec![Span::styled("  ", snippet_style)];
        snippet_spans.extend(highlight_snippet(
            &hit.snippet,
            search.query(),
            snippet_style,
            match_style,
        ));
        label(frame, snippet_slot, Line::from(snippet_spans));
        geometry.hits.push((title_slot, Hit::Pick(index)));
        geometry.hits.push((snippet_slot, Hit::Pick(index)));
    }
    let footer = Line::from("↑ ↓ navigate    Enter jump    Esc close").fg(ink.muted);
    label(frame, row(inner, inner.height.saturating_sub(1)), footer);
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

pub fn usage_area_height(viewport: Rect, content_rows: usize) -> u16 {
    if viewport.width < 8 || viewport.height < 8 {
        return 0;
    }
    let desired = u16::try_from(content_rows.saturating_add(5)).unwrap_or(u16::MAX);
    desired.max(6).min(viewport.height.saturating_sub(2))
}

pub fn usage_visible_rows(viewport: Rect, content_rows: usize) -> usize {
    let height = usage_area_height(viewport, content_rows);
    if height < 6 {
        return content_rows;
    }
    usize::from(height.saturating_sub(4).saturating_sub(1))
}

pub(super) fn usage(frame: &mut Frame<'_>, usage: &UsageDialog, fleet: &FleetState, ink: &Ink) {
    let content_rows = usage.content_rows(fleet);
    let height = usage_area_height(frame.area(), content_rows);
    if height == 0 {
        return;
    }
    let area = modal_area(frame, 96, height);
    if area.width < 8 || area.height < 6 {
        return;
    }
    let block = modal_block("Subscription usage", ink);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    if inner.width == 0 || inner.height < 2 {
        return;
    }
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let lines = usage_lines(usage, fleet, ink, usize::from(inner.width));
    let visible_height = usize::from(inner.height.saturating_sub(1));
    let max_scroll = lines.len().saturating_sub(visible_height);
    let scroll = usage.scroll.min(max_scroll);
    for (index, line) in lines.iter().skip(scroll).take(visible_height).enumerate() {
        frame.render_widget(
            line.clone(),
            row(inner, u16::try_from(index).unwrap_or(u16::MAX)),
        );
    }
    label(
        frame,
        row(inner, inner.height.saturating_sub(1)),
        Line::from("r refresh    ↑↓ scroll    Esc close").fg(ink.muted),
    );
}

fn usage_lines(
    usage: &UsageDialog,
    fleet: &FleetState,
    ink: &Ink,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if usage.loading() {
        lines.push(Line::from(Span::styled(
            "◐ Refreshing usage…",
            Style::new().fg(ink.warning).bold(),
        )));
    }
    if let Some(error) = &usage.error {
        lines.push(Line::from(vec![
            Span::styled("! ", Style::new().fg(ink.danger).bold()),
            Span::styled(error.clone(), Style::new().fg(ink.danger)),
        ]));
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
            "No subscription providers configured.",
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
            format!(" · {plan}"),
            Style::new().fg(ink.text_secondary),
        ));
    }
    if multi_env {
        header.push(Span::styled(
            format!("  @{env} "),
            Style::new().fg(ink.info).bg(ink.chip_fill),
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
                format!("  ! {}", message.trim()),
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
                    format!("  · {message}"),
                    Style::new().fg(ink.muted),
                )));
            }
        }
    }
    if subscription.windows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no usage windows reported",
            Style::new().fg(ink.muted),
        )));
    } else {
        for window in &subscription.windows {
            lines.push(window_line(window, ink, width));
        }
    }
    lines
}

fn usage_status(status: &UsageStatus, ink: &Ink) -> (String, Style) {
    match status {
        UsageStatus::Available => ("✓ Available".into(), Style::new().fg(ink.success).bold()),
        UsageStatus::Stale { .. } => ("! Stale".into(), Style::new().fg(ink.warning).bold()),
        UsageStatus::Unsupported { .. } => {
            ("— Unsupported".into(), Style::new().fg(ink.muted).bold())
        }
        UsageStatus::Unavailable { .. } => {
            ("✗ Unavailable".into(), Style::new().fg(ink.danger).bold())
        }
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
            format!("  {:<9}", window.label),
            Style::new().fg(ink.text_strong),
        ),
        Span::styled("█".repeat(filled), Style::new().fg(color)),
        Span::styled(
            "░".repeat(bar_width.saturating_sub(filled)),
            Style::new().fg(ink.faint),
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
        |timestamp| timestamp.strftime("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "confirmation modal lays out title, warning, wrapped body, buttons, and footer together"
)]
pub(super) fn confirm(
    frame: &mut Frame<'_>,
    confirm: &ConfirmDialog,
    ink: &Ink,
    geometry: &mut Geometry,
) {
    let viewport = frame.area();
    let max_width = 76_u16;
    let width = viewport.width.saturating_sub(4).min(max_width);
    if width < 8 || viewport.height < 6 {
        geometry.form_safe = Some(false);
        return;
    }
    let content_width = width.saturating_sub(6).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let title = format!("Delete \"{}\"?", confirm.title);
    for line in wrap_spans(
        &[Span::styled(title, Style::new().fg(ink.text_strong).bold())],
        usize::from(content_width),
    ) {
        lines.push(Line::from(line));
    }
    let identity = format!(
        "@{}  ·  thread {}",
        confirm.key.env,
        short_thread_id(&confirm.key.id)
    );
    for line in wrap_spans(
        &[Span::styled(identity, Style::new().fg(ink.muted))],
        usize::from(content_width),
    ) {
        lines.push(Line::from(line));
    }
    for line in wrap_spans(
        &[Span::styled(
            "This permanently deletes the transcript and attachments.",
            Style::new().fg(ink.text_secondary),
        )],
        usize::from(content_width),
    ) {
        lines.push(Line::from(line));
    }
    if let Some(worktree) = &confirm.worktree {
        lines.push(Line::default());
        for line in wrap_spans(
            &[
                Span::styled("! ", Style::new().fg(ink.warning).bold()),
                Span::styled(
                    format!("Isolated managed worktree: {worktree}"),
                    Style::new().fg(ink.warning).bold(),
                ),
            ],
            usize::from(content_width),
        ) {
            lines.push(Line::from(line));
        }
        for line in wrap_spans(
            &[Span::styled(
                "Deleting removes it when clean; local changes keep the worktree.",
                Style::new().fg(ink.muted),
            )],
            usize::from(content_width),
        ) {
            lines.push(Line::from(line));
        }
        for line in wrap_spans(
            &[Span::styled(
                "Ignored files such as .env inside the worktree will be removed.",
                Style::new().fg(ink.warning),
            )],
            usize::from(content_width),
        ) {
            lines.push(Line::from(line));
        }
    }
    lines.push(Line::default());
    let buttons_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let required_inner = buttons_row.saturating_add(2);
    let desired_height = required_inner.saturating_add(4);
    let height = desired_height.min(viewport.height.saturating_sub(2)).max(6);
    let area = modal_area(frame, max_width, height);
    if area.width < 4 || area.height < 4 {
        geometry.form_safe = Some(false);
        return;
    }
    frame.render_widget(Clear, area);
    let block = modal_block("Delete thread", ink);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        geometry.form_safe = Some(false);
        return;
    }
    let long_footer = "y/Enter confirm    Esc/n cancel    ←→ focus";
    let short_footer = "Esc/n cancel";
    let footer = if Line::from(long_footer).width() <= usize::from(inner.width) {
        long_footer
    } else if Line::from(short_footer).width() <= usize::from(inner.width) {
        short_footer
    } else {
        ""
    };
    let buttons_width = 30_u16;
    let safe = inner.width >= buttons_width
        && inner.height >= required_inner
        && buttons_row < inner.height.saturating_sub(1)
        && !footer.is_empty();
    geometry.form_safe = Some(safe);
    if !safe {
        label(
            frame,
            row(inner, 0),
            Line::from("terminal too small — Esc/n cancel").fg(ink.warning),
        );
        return;
    }
    for (index, line) in lines.into_iter().enumerate() {
        frame.render_widget(line, row(inner, u16::try_from(index).unwrap_or(u16::MAX)));
    }
    let buttons_y = inner.y.saturating_add(buttons_row);
    let delete_rect = Rect::new(inner.x, buttons_y, 14, 1);
    let cancel_rect = Rect::new(inner.x.saturating_add(16), buttons_y, 14, 1);
    geometry
        .hits
        .push((delete_rect, Hit::Confirm(ConfirmChoice::Delete)));
    geometry
        .hits
        .push((cancel_rect, Hit::Confirm(ConfirmChoice::Cancel)));
    let buttons = confirm_buttons(confirm, ink);
    label(frame, row(inner, buttons_row), buttons);
    label(
        frame,
        row(inner, inner.height.saturating_sub(1)),
        Line::from(footer).fg(ink.muted),
    );
}

fn confirm_buttons(confirm: &ConfirmDialog, ink: &Ink) -> Line<'static> {
    let delete_style = if confirm.confirmed() {
        Style::new().bg(ink.danger).fg(ink.canvas).bold()
    } else {
        Style::new().bg(ink.chip_fill).fg(ink.text_secondary)
    };
    let cancel_style = if confirm.confirmed() {
        Style::new().bg(ink.chip_fill).fg(ink.text_secondary)
    } else {
        Style::new().bg(ink.accent).fg(ink.on_accent).bold()
    };
    Line::from(vec![
        Span::styled("  [ Delete ]  ", delete_style),
        Span::raw("  "),
        Span::styled("  [ Cancel ]  ", cancel_style),
    ])
}

pub(super) fn prompt(frame: &mut Frame<'_>, prompt: &TextPrompt, ink: &Ink) {
    let height = if prompt.error.is_some() { 9 } else { 8 };
    let area = modal_area(frame, 72, height);
    if area.width < 4 || area.height < 4 {
        return;
    }
    let block = modal_block(prompt.title, ink);
    let inner = block.inner(area).inner(Margin::new(2, 1));
    if inner.width == 0 || inner.height < 4 {
        return;
    }
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    label(frame, row(inner, 0), Line::from(prompt.hint).fg(ink.muted));
    let input_slot = row(inner, 1);
    frame.render_widget(Block::new().bg(ink.surface_recessed), input_slot);
    let text = prompt.input.text();
    let cursor = prompt.input.cursor().min(text.len());
    let before = text.get(..cursor).unwrap_or_default();
    let after = text.get(cursor..).unwrap_or_default();
    let input = Line::from(vec![
        Span::styled(before.to_owned(), Style::new().fg(ink.text_strong)),
        Span::styled("▌", Style::new().fg(ink.accent_text)),
        Span::styled(after.to_owned(), Style::new().fg(ink.text_strong)),
    ]);
    label(frame, input_slot, input);
    if let Some(error) = &prompt.error {
        label(
            frame,
            row(inner, 2),
            Line::from(vec![
                Span::styled("! ", Style::new().fg(ink.danger).bold()),
                Span::styled(error.clone(), Style::new().fg(ink.danger)),
            ]),
        );
    }
    label(
        frame,
        row(inner, inner.height.saturating_sub(1)),
        Line::from("Enter accept    Esc cancel").fg(ink.muted),
    );
}

#[cfg(test)]
mod tests;
