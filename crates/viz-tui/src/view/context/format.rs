//! Pure formatting and glyph helpers for the right Context Panel.

use ratatui::{style::Style, text::Span};
use viz_app::protocol::{HarnessPresence, HarnessProbeState, OptionValue, ThreadStatus, Timer};

use crate::view::text::{Ink, push_text};

pub(super) fn status_glyph(status: ThreadStatus, ink: &Ink) -> Span<'static> {
    let (glyph, color) = match status {
        ThreadStatus::Working => ("●", ink.success),
        ThreadStatus::Steering => ("◆", ink.steer),
        ThreadStatus::WaitingQuestion => ("?", ink.warning),
        ThreadStatus::Idle => ("✓", ink.muted),
        ThreadStatus::Error => ("!", ink.danger),
    };
    Span::styled(
        format!("{glyph} "),
        Style::new()
            .fg(color)
            .add_modifier(ratatui::style::Modifier::BOLD),
    )
}

pub(super) fn presence_spans(presence: HarnessPresence, ink: &Ink) -> Vec<Span<'static>> {
    let (glyph, color) = match presence {
        HarnessPresence::Closed => ("○", ink.muted),
        HarnessPresence::Opening => ("◐", ink.warning),
        HarnessPresence::Ready => ("●", ink.success),
    };
    let label = match presence {
        HarnessPresence::Closed => "Closed",
        HarnessPresence::Opening => "Opening",
        HarnessPresence::Ready => "Ready",
    };
    vec![
        Span::styled(format!("{glyph} "), Style::new().fg(color)),
        Span::styled(label, Style::new().fg(ink.text)),
    ]
}

pub(super) fn probe_spans(state: Option<&HarnessProbeState>, ink: &Ink) -> Vec<Span<'static>> {
    let (label, color, message) = match state {
        None => ("—", ink.muted, None),
        Some(HarnessProbeState::Unprobed) => ("○ Unprobed", ink.muted, None),
        Some(HarnessProbeState::Probing) => ("◐ Probing", ink.warning, None),
        Some(HarnessProbeState::Ready) => ("✓ Ready", ink.success, None),
        Some(HarnessProbeState::Stale { message }) => {
            ("! Stale", ink.warning, Some(message.as_str()))
        }
        Some(HarnessProbeState::NeedsAuth { message }) => {
            ("? NeedsAuth", ink.warning, Some(message.as_str()))
        }
        Some(HarnessProbeState::Unavailable { message }) => {
            ("✗ Unavailable", ink.danger, Some(message.as_str()))
        }
    };
    let mut spans = vec![Span::styled(label, Style::new().fg(color))];
    if let Some(message) = message {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            push_text(
                &mut spans,
                &format!(" — {trimmed}"),
                Style::new().fg(ink.muted),
            );
        }
    }
    spans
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

pub(super) fn format_optional_tokens(tokens: Option<u64>) -> String {
    tokens.map_or_else(|| "—".to_owned(), format_tokens)
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "context meter percentages and bar cells are small UI values"
)]
pub(super) fn ratio_cells(ratio: f32, width: usize) -> usize {
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((clamped * width as f32).round() as usize).min(width)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "context meter percentage is a small UI value"
)]
pub(super) fn ratio_percent(ratio: f32) -> u32 {
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (clamped * 100.0).round() as u32
}

pub(super) fn format_due(due_at: i64) -> String {
    jiff::Timestamp::from_millisecond(due_at).map_or_else(
        |_error| "unknown".to_owned(),
        |timestamp| timestamp.strftime("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

pub(super) fn option_value(value: &OptionValue) -> String {
    match value {
        OptionValue::Select(choice) => choice.clone(),
        OptionValue::Boolean(enabled) => enabled.to_string(),
    }
}

pub(super) fn path_segments(path: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0_usize;
    for (index, character) in path.char_indices() {
        if matches!(character, '/' | '-' | '_') {
            let end = index.saturating_add(character.len_utf8());
            if end > start {
                segments.push(&path[start..end]);
                start = end;
            }
        }
    }
    if start < path.len() {
        segments.push(&path[start..]);
    }
    segments
}

pub(super) fn timer_spans(timer: &Timer, ink: &Ink) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        timer.prompt.clone(),
        Style::new().fg(ink.text),
    )];
    let schedule = timer.recurrence.as_deref().map_or_else(
        || "one-shot".to_owned(),
        |recurrence| format!("cron {recurrence}"),
    );
    push_text(&mut spans, "\n", Style::default());
    push_text(
        &mut spans,
        &format!("{schedule} · {}", format_due(timer.due_at)),
        Style::new().fg(ink.muted),
    );
    spans
}
