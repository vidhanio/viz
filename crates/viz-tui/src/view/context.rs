//! Full right Context Panel: plan, subagents, context/cost meter, session
//! settings/presence/probe state, and read-only bot status.

mod format;

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Modifier, Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Borders, Clear},
};
use unicode_width::UnicodeWidthStr;
use viz_app::{
    FleetState, ThreadContext,
    brand::Brand,
    context::{BotContext, ContextUsage, SubagentSummary},
    protocol::ThreadStatus,
    theme::Appearance,
};

use self::format::{
    format_optional_tokens, format_tokens, option_value, path_segments, presence_spans,
    probe_spans, ratio_cells, ratio_percent, status_glyph, timer_spans,
};
use super::{
    plan,
    text::{Ink, clip_spans, push_text, width_of, wrap_spans},
};
use crate::{app::Hit, images::Images};

const LABEL_WIDTH: usize = 10;
const BRAND_SLOT_WIDTH: usize = 3;

#[derive(Debug, Clone, Copy)]
struct BrandSlot {
    brand: Brand,
    offset: u16,
}

#[derive(Debug)]
struct PanelRow {
    spans: Vec<Span<'static>>,
    brand: Option<BrandSlot>,
    hit: Option<Hit>,
}

struct PanelBuilder<'a> {
    ink: &'a Ink,
    images: &'a Images,
    appearance: Appearance,
    width: usize,
    rows: Vec<PanelRow>,
}

impl<'a> PanelBuilder<'a> {
    const fn new(ink: &'a Ink, images: &'a Images, appearance: Appearance, width: usize) -> Self {
        Self {
            ink,
            images,
            appearance,
            width,
            rows: Vec::new(),
        }
    }

    const fn label_width(&self) -> usize {
        if self.width >= 15 { LABEL_WIDTH } else { 0 }
    }

    fn push(&mut self, spans: Vec<Span<'static>>, brand: Option<BrandSlot>, hit: Option<Hit>) {
        self.rows.push(PanelRow { spans, brand, hit });
    }

    fn blank(&mut self) {
        self.push(Vec::new(), None, None);
    }

    fn heading(&mut self, label: &str) {
        let mut spans = Vec::new();
        push_text(
            &mut spans,
            label,
            Style::new().fg(self.ink.muted).add_modifier(Modifier::BOLD),
        );
        self.push(clip_spans(&spans, self.width), None, None);
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "click targets are cloned across every wrapped visual row"
    )]
    fn wrapped(&mut self, spans: &[Span<'static>], hit: Option<Hit>) {
        if self.width == 0 {
            return;
        }
        let lines = wrap_spans(spans, self.width);
        for line in lines {
            self.push(clip_spans(&line, self.width), None, hit.clone());
        }
    }

    fn plain_row(&mut self, text: &str, style: Style) {
        let spans = vec![Span::styled(text.to_owned(), style)];
        self.wrapped(&spans, None);
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "panel row helpers receive owned span clusters and click targets"
    )]
    fn item(&mut self, prefix: Vec<Span<'static>>, content: Vec<Span<'static>>, hit: Option<Hit>) {
        if self.width == 0 {
            return;
        }
        let prefix_width = width_of(&prefix).max(1);
        let content_width = self.width.saturating_sub(prefix_width).max(1);
        let wrapped = wrap_spans(&content, content_width);
        for (index, line) in wrapped.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                spans.extend(prefix.clone());
            } else {
                push_text(&mut spans, &" ".repeat(prefix_width), Style::default());
            }
            spans.extend(line);
            self.push(clip_spans(&spans, self.width), None, hit.clone());
        }
    }

    fn kv(&mut self, label: &str, value: Vec<Span<'static>>, brand: Option<Brand>) {
        if self.width == 0 {
            return;
        }
        let label_width = self.label_width();
        if label_width == 0 {
            let mut spans = Vec::new();
            push_text(
                &mut spans,
                &format!("{label}: "),
                Style::new().fg(self.ink.muted),
            );
            spans.extend(self.brand_prefix(brand));
            spans.extend(value);
            self.wrapped(&spans, None);
            return;
        }
        let label_column = label_width + 1;
        let brand_prefix = self.brand_prefix(brand);
        let brand_width = if brand.is_some() { BRAND_SLOT_WIDTH } else { 0 };
        let value_width = self.width.saturating_sub(label_column + brand_width).max(1);
        let wrapped = wrap_spans(&value, value_width);
        let slot = brand.and_then(|brand| {
            self.images
                .brand_protocol(brand, self.appearance)
                .map(|_| BrandSlot {
                    brand,
                    offset: u16::try_from(label_column).unwrap_or(u16::MAX),
                })
        });
        for (index, line) in wrapped.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                let label_span = vec![Span::styled(
                    format!("{label:<label_column$}"),
                    Style::new().fg(self.ink.muted),
                )];
                spans.extend(clip_spans(&label_span, label_column));
                spans.extend(brand_prefix.clone());
                spans.extend(line);
                self.push(clip_spans(&spans, self.width), slot, None);
            } else {
                push_text(
                    &mut spans,
                    &" ".repeat(label_column + brand_width),
                    Style::default(),
                );
                spans.extend(line);
                self.push(clip_spans(&spans, self.width), None, None);
            }
        }
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "path wrapping packs path segments and splits oversized segments in one pass"
    )]
    fn kv_path(&mut self, label: &str, path: &str) {
        if self.width == 0 || path.is_empty() {
            return;
        }
        let label_width = self.label_width();
        if label_width == 0 {
            self.kv(
                label,
                vec![Span::styled(
                    path.to_owned(),
                    Style::new().fg(self.ink.text_secondary),
                )],
                None,
            );
            return;
        }
        let label_column = label_width + 1;
        let value_width = self.width.saturating_sub(label_column).max(1);
        let style = Style::new().fg(self.ink.text_secondary);
        let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
        let mut current: Vec<Span<'static>> = Vec::new();
        let mut current_width = 0_usize;
        for segment in path_segments(path) {
            let segment_width = UnicodeWidthStr::width(segment);
            if current_width > 0 && current_width.saturating_add(segment_width) > value_width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            if segment_width > value_width {
                let wrapped = wrap_spans(&[Span::styled(segment.to_owned(), style)], value_width);
                for (index, line) in wrapped.into_iter().enumerate() {
                    if index > 0 {
                        lines.push(std::mem::take(&mut current));
                    }
                    current = line;
                    current_width = width_of(&current);
                }
                continue;
            }
            push_text(&mut current, segment, style);
            current_width = current_width.saturating_add(segment_width);
        }
        if !current.is_empty() || lines.is_empty() {
            lines.push(current);
        }
        for (index, line) in lines.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                let label_span = vec![Span::styled(
                    format!("{label:<label_column$}"),
                    Style::new().fg(self.ink.muted),
                )];
                spans.extend(clip_spans(&label_span, label_column));
            } else {
                push_text(&mut spans, &" ".repeat(label_column), Style::default());
            }
            spans.extend(line);
            self.push(clip_spans(&spans, self.width), None, None);
        }
    }

    fn brand_prefix(&self, brand: Option<Brand>) -> Vec<Span<'static>> {
        let Some(brand) = brand else {
            return Vec::new();
        };
        if self.images.brand_protocol(brand, self.appearance).is_some() {
            vec![Span::styled(" ".repeat(BRAND_SLOT_WIDTH), Style::default())]
        } else {
            let glyph = Images::brand_glyph(brand);
            vec![Span::styled(
                format!("{glyph}  "),
                Style::new()
                    .fg(self.ink.accent_text)
                    .add_modifier(Modifier::BOLD),
            )]
        }
    }
}

fn build_plan(builder: &mut PanelBuilder<'_>, context: &ThreadContext) {
    let (done, total) = context.plan_counts();
    let mut heading = Vec::new();
    push_text(
        &mut heading,
        "PLAN",
        Style::new()
            .fg(builder.ink.muted)
            .add_modifier(Modifier::BOLD),
    );
    push_text(
        &mut heading,
        &format!("  {done}/{total}"),
        Style::new().fg(builder.ink.text_secondary),
    );
    builder.push(clip_spans(&heading, builder.width), None, None);
    if context.plan.is_empty() {
        builder.plain_row("No plan yet", Style::new().fg(builder.ink.faint));
    } else {
        for line in plan::render_entries(&context.plan, builder.width, builder.ink) {
            builder.push(line.spans, None, None);
        }
    }
    builder.blank();
}

fn build_subagents(builder: &mut PanelBuilder<'_>, subagents: &[SubagentSummary]) {
    builder.heading("SUBAGENTS");
    if subagents.is_empty() {
        builder.plain_row("No subagents", Style::new().fg(builder.ink.faint));
    }
    for child in subagents {
        let prefix = vec![status_glyph(child.status, builder.ink)];
        let mut content = vec![Span::styled(
            child.title.clone(),
            Style::new().fg(builder.ink.text_strong),
        )];
        if let Some(badge) = &child.env_badge {
            content.push(Span::styled(
                format!(" {badge} "),
                Style::new().fg(builder.ink.info).bg(builder.ink.chip_fill),
            ));
        }
        builder.item(prefix, content, Some(Hit::Open(child.key.clone())));
    }
    builder.blank();
}

fn usage_bar_row(builder: &mut PanelBuilder<'_>, ratio: f32) {
    let ink = builder.ink;
    let bar_width = builder.width.saturating_sub(5).max(1);
    let filled = ratio_cells(ratio, bar_width);
    let color = if ratio >= 0.85 {
        ink.danger
    } else if ratio >= 0.65 {
        ink.warning
    } else {
        ink.accent_text
    };
    let mut spans = Vec::new();
    push_text(&mut spans, &"█".repeat(filled), Style::new().fg(color));
    push_text(
        &mut spans,
        &"░".repeat(bar_width.saturating_sub(filled)),
        Style::new().fg(ink.faint),
    );
    push_text(
        &mut spans,
        &format!(" {:>3}%", ratio_percent(ratio)),
        Style::new().fg(ink.text_secondary),
    );
    builder.push(clip_spans(&spans, builder.width), None, None);
}

fn build_usage(builder: &mut PanelBuilder<'_>, usage: Option<&ContextUsage>) {
    builder.heading("CONTEXT & COST");
    if let Some(usage) = usage {
        if let Some(ratio) = usage.context_ratio {
            usage_bar_row(builder, ratio);
        }
        let window = match (usage.context_used, usage.context_size) {
            (Some(used), Some(size)) => {
                format!("{} / {} tokens", format_tokens(used), format_tokens(size))
            }
            (Some(used), None) => format!("{} tokens", format_tokens(used)),
            _ => "Context window unknown".to_owned(),
        };
        builder.plain_row(&window, Style::new().fg(builder.ink.text_secondary));

        let mut tokens = Vec::new();
        for (index, (label, value)) in [
            ("in", format_optional_tokens(usage.input_tokens)),
            ("out", format_optional_tokens(usage.output_tokens)),
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                push_text(&mut tokens, "  ·  ", Style::new().fg(builder.ink.faint));
            }
            push_text(
                &mut tokens,
                &format!("{label} "),
                Style::new().fg(builder.ink.muted),
            );
            push_text(&mut tokens, &value, Style::new().fg(builder.ink.text));
        }
        builder.wrapped(&tokens, None);
        let mut cached = Vec::new();
        push_text(&mut cached, "cached ", Style::new().fg(builder.ink.muted));
        push_text(
            &mut cached,
            &format_optional_tokens(usage.cached_read_tokens),
            Style::new().fg(builder.ink.text),
        );
        builder.wrapped(&cached, None);

        let cost = usage
            .cost_usd
            .map_or_else(|| "—".to_owned(), |cost| format!("${cost:.4}"));
        let mut cost_spans = Vec::new();
        push_text(
            &mut cost_spans,
            "Cost  ",
            Style::new().fg(builder.ink.muted),
        );
        push_text(
            &mut cost_spans,
            &cost,
            Style::new().fg(builder.ink.text_strong),
        );
        builder.wrapped(&cost_spans, None);
    } else {
        builder.plain_row("No usage yet", Style::new().fg(builder.ink.faint));
    }
    builder.blank();
}

#[expect(
    clippy::too_many_lines,
    reason = "session projects status, harness brand, presence, probe, settings, and paths together"
)]
fn build_session(builder: &mut PanelBuilder<'_>, fleet: &FleetState, context: &ThreadContext) {
    builder.heading("SESSION");
    let session = &context.session;
    let ink = builder.ink;
    let status = status_label(context.status);
    builder.kv(
        "Status",
        vec![Span::styled(status, Style::new().fg(ink.text))],
        None,
    );
    let brand = session.harness.as_deref().and_then(Brand::for_harness);
    let harness_name = session.harness_info.as_ref().map_or_else(
        || session.harness.clone().unwrap_or_else(|| "default".into()),
        |info| info.name.clone(),
    );
    builder.kv(
        "Harness",
        vec![Span::styled(harness_name, Style::new().fg(ink.text))],
        brand,
    );
    builder.kv("Presence", presence_spans(session.presence, ink), None);
    builder.kv(
        "Probe",
        probe_spans(session.probe_state.as_ref(), ink),
        None,
    );
    builder.kv(
        "Model",
        vec![Span::styled(
            session
                .settings
                .model
                .clone()
                .unwrap_or_else(|| "default".into()),
            Style::new().fg(ink.text),
        )],
        None,
    );
    builder.kv(
        "Thinking",
        vec![Span::styled(
            session
                .settings
                .thinking
                .clone()
                .unwrap_or_else(|| "auto".into()),
            Style::new().fg(ink.text),
        )],
        None,
    );
    let options = if session.settings.options.is_empty() {
        "—".to_owned()
    } else {
        session
            .settings
            .options
            .iter()
            .map(|(key, value)| format!("{key}={}", option_value(value)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    builder.kv(
        "Options",
        vec![Span::styled(options, Style::new().fg(ink.text))],
        None,
    );
    builder.plain_row("Ctrl+P  /model  /thinking", Style::new().fg(ink.muted));
    let cwd = fleet
        .thread(&context.key)
        .map(|view| view.detail().summary.cwd.clone())
        .or_else(|| {
            fleet
                .summary(&context.key)
                .map(|summary| summary.cwd.clone())
        })
        .unwrap_or_default();
    if !cwd.is_empty() {
        builder.kv_path("Cwd", &cwd);
    }
    if let Some(worktree) = &session.worktree {
        builder.kv_path("Worktree", worktree);
    }
    builder.blank();
}

const fn status_label(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::WaitingQuestion => "Needs input",
        ThreadStatus::Idle => "Idle",
        ThreadStatus::Working => "Working",
        ThreadStatus::Steering => "Steering",
        ThreadStatus::Error => "Error",
    }
}

fn build_bot(builder: &mut PanelBuilder<'_>, bot: &BotContext) {
    builder.heading("BOT");
    let ink = builder.ink;
    let name = if bot.name == bot.handle {
        bot.name.clone()
    } else {
        format!("{} ({})", bot.name, bot.handle)
    };
    builder.kv(
        "Name",
        vec![Span::styled(
            name,
            Style::new()
                .fg(ink.text_strong)
                .add_modifier(Modifier::BOLD),
        )],
        None,
    );
    let (glyph, label, color) = if bot.discord_connected {
        ("●", "online", ink.success)
    } else {
        ("○", "offline", ink.muted)
    };
    builder.kv(
        "Discord",
        vec![
            Span::styled(format!("{glyph} "), Style::new().fg(color)),
            Span::styled(label, Style::new().fg(ink.text)),
        ],
        None,
    );
    builder.kv_path("Home", &bot.home_folder);
    let next_timer = bot.next_timer.as_ref().map_or_else(
        || vec![Span::styled("—".to_owned(), Style::new().fg(ink.muted))],
        |timer| timer_spans(timer, ink),
    );
    builder.kv("Next timer", next_timer, None);
    builder.blank();
}

#[expect(
    clippy::too_many_arguments,
    reason = "panel projection takes explicit context, fleet, image cache, appearance, ink, and width"
)]
fn build_rows(
    context: Option<&ThreadContext>,
    fleet: &FleetState,
    images: &Images,
    appearance: Appearance,
    ink: &Ink,
    width: usize,
) -> Vec<PanelRow> {
    let mut builder = PanelBuilder::new(ink, images, appearance, width);
    if width == 0 {
        return Vec::new();
    }
    let Some(context) = context else {
        builder.wrapped(
            &[Span::styled(
                "CONTEXT",
                Style::new()
                    .fg(ink.accent_text)
                    .add_modifier(Modifier::BOLD),
            )],
            None,
        );
        builder.blank();
        builder.plain_row("No session selected", Style::new().fg(ink.muted));
        return builder.rows;
    };
    builder.wrapped(
        &[Span::styled(
            "CONTEXT",
            Style::new()
                .fg(ink.accent_text)
                .add_modifier(Modifier::BOLD),
        )],
        None,
    );
    builder.blank();
    build_plan(&mut builder, context);
    build_subagents(&mut builder, &context.subagents);
    build_usage(&mut builder, context.usage.as_ref());
    build_session(&mut builder, fleet, context);
    if let Some(bot) = &context.bot {
        build_bot(&mut builder, bot);
    }
    while builder.rows.last().is_some_and(|row| row.spans.is_empty()) {
        let _ = builder.rows.pop();
    }
    builder.rows
}

/// Paints the right Context Panel with `ink` into `area`.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "panel rendering takes explicit frame, area, context, fleet, image cache, appearance, ink, and hit sink"
)]
pub(super) fn render_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    context: Option<&ThreadContext>,
    fleet: &FleetState,
    images: &Images,
    appearance: Appearance,
    ink: &Ink,
    scroll: usize,
    hits: &mut Vec<(Rect, Hit)>,
) -> usize {
    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::new()
            .borders(Borders::LEFT)
            .border_style(ink.hairline)
            .bg(ink.sidebar)
            .fg(ink.text),
        area,
    );
    let inner = area.inner(Margin::new(2, 0));
    if inner.width == 0 || inner.height == 0 {
        return 0;
    }
    let mut content_width = inner.width;
    let mut rows = build_rows(
        context,
        fleet,
        images,
        appearance,
        ink,
        usize::from(content_width),
    );
    let viewport = usize::from(inner.height);
    let overflow = rows.len() > viewport;
    if overflow && inner.width >= 2 {
        content_width = inner.width.saturating_sub(1);
        rows = build_rows(
            context,
            fleet,
            images,
            appearance,
            ink,
            usize::from(content_width),
        );
    }
    let max_scroll = rows.len().saturating_sub(viewport);
    let scroll = scroll.min(max_scroll);
    for (visible_index, row) in rows.iter().skip(scroll).take(viewport).enumerate() {
        let Ok(offset) = u16::try_from(visible_index) else {
            break;
        };
        let y = inner.y.saturating_add(offset);
        let slot = Rect::new(inner.x, y, content_width, 1);
        if !row.spans.is_empty() {
            frame.render_widget(Line::from(row.spans.clone()), slot);
        }
        if let Some(brand) = row.brand
            && let Some(protocol) = images.brand_protocol(brand.brand, appearance)
        {
            let size = protocol.size();
            let available = inner.right().saturating_sub(inner.x + brand.offset);
            let width = size.width.min(available);
            let height = size.height.min(1);
            if width > 0 && height > 0 {
                frame.render_widget(
                    ratatui_image::Image::new(protocol).allow_clipping(true),
                    Rect::new(inner.x + brand.offset, y, width, height),
                );
            }
        }
        if let Some(hit) = &row.hit {
            hits.push((slot, hit.clone()));
        }
    }
    if overflow && inner.width >= 2 && max_scroll > 0 {
        let bar_x = inner.x.saturating_add(content_width);
        let height = viewport;
        let thumb_len = ((height.saturating_mul(height)) / rows.len().max(1))
            .max(1)
            .min(height);
        let thumb_start = scroll
            .saturating_mul(height.saturating_sub(thumb_len))
            .checked_div(max_scroll)
            .unwrap_or(0);
        for offset in 0..height {
            let (symbol, style) =
                if offset >= thumb_start && offset < thumb_start.saturating_add(thumb_len) {
                    ("┃", Style::new().fg(ink.muted))
                } else {
                    ("│", Style::new().fg(ink.hairline))
                };
            let Ok(row_offset) = u16::try_from(offset) else {
                break;
            };
            frame.render_widget(
                Line::from(Span::styled(symbol, style)),
                Rect::new(bar_x, inner.y.saturating_add(row_offset), 1, 1),
            );
        }
    }
    max_scroll
}

#[cfg(test)]
mod tests;
