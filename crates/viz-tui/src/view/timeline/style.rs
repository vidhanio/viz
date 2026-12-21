//! Tool-kind/status visual vocabulary and header alignment helpers for the
//! transcript timeline.

use ratatui::{
    style::{Color, Style},
    text::Span,
};
use viz_app::protocol::{ToolKind, ToolStatus, TurnOutcome};

use crate::view::text::{Ink, clip_spans, push_text, width_of};

#[derive(Debug, Clone, Copy)]
pub(super) struct KindLook {
    pub(super) glyph: &'static str,
    pub(super) label: &'static str,
    pub(super) color: Color,
}

pub(super) const fn kind_look(kind: ToolKind, ink: &Ink) -> KindLook {
    match kind {
        ToolKind::Read => KindLook {
            glyph: "▤",
            label: "Read",
            color: ink.info,
        },
        ToolKind::Edit => KindLook {
            glyph: "✎",
            label: "Edit",
            color: ink.warning,
        },
        ToolKind::Write => KindLook {
            glyph: "✚",
            label: "Write",
            color: ink.success,
        },
        ToolKind::Bash => KindLook {
            glyph: "❯",
            label: "Bash",
            color: ink.delegated,
        },
        ToolKind::Search => KindLook {
            glyph: "⌕",
            label: "Search",
            color: ink.accent_text,
        },
        ToolKind::Fetch => KindLook {
            glyph: "↯",
            label: "Fetch",
            color: ink.info,
        },
        ToolKind::Plan => KindLook {
            glyph: "☰",
            label: "Plan",
            color: ink.accent_text,
        },
        ToolKind::Other => KindLook {
            glyph: "◇",
            label: "Tool",
            color: ink.muted,
        },
    }
}

pub(super) const fn tool_status(
    status: ToolStatus,
    ink: &Ink,
) -> (&'static str, &'static str, Color) {
    match status {
        ToolStatus::Running => ("●", "running", ink.steer),
        ToolStatus::Completed => ("✓", "done", ink.success),
        ToolStatus::Failed => ("✗", "error", ink.danger),
    }
}

pub(super) const fn outcome_status(
    outcome: TurnOutcome,
    ink: &Ink,
) -> (&'static str, &'static str, Color) {
    match outcome {
        TurnOutcome::Completed => ("✓", "completed", ink.success),
        TurnOutcome::Failed => ("✗", "failed", ink.danger),
        TurnOutcome::Cancelled => ("○", "cancelled", ink.muted),
        TurnOutcome::Interrupted => ("!", "interrupted", ink.warning),
    }
}

pub(super) fn fill_style(background: Option<Color>) -> Style {
    background.map_or_else(Style::default, |color| Style::new().bg(color))
}

pub(super) fn bar(style: Style) -> Span<'static> {
    Span::styled("▎ ", style)
}

pub(super) fn align_header(
    left: &[Span<'static>],
    right: Vec<Span<'static>>,
    width: usize,
    background: Option<Color>,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let right_width = width_of(&right);
    if right_width == 0 {
        return clip_spans(left, width);
    }
    if right_width >= width {
        return clip_spans(&right, width);
    }
    let left_budget = width.saturating_sub(right_width).saturating_sub(1);
    let left_clipped = clip_spans(left, left_budget);
    let left_width = width_of(&left_clipped);
    let mut spans = left_clipped;
    let fill = width.saturating_sub(left_width).saturating_sub(right_width);
    if fill > 0 {
        push_text(&mut spans, &" ".repeat(fill), fill_style(background));
    }
    spans.extend(right);
    clip_spans(&spans, width)
}
