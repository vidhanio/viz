//! Todo checklist lines shared by the transcript and the context panel.

use ratatui::{
    style::{Style, Stylize as _},
    text::{Line, Span},
};
use viz_app::protocol::{PlanEntry, PlanStatus};

use crate::view::text::{Ink, wrap_spans};

const MARKER_WIDTH: usize = 4;

/// Renders a checklist into width-bounded lines.
pub(super) fn render_entries(entries: &[PlanEntry], width: usize, ink: &Ink) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in entries {
        let (marker, color) = match entry.status {
            PlanStatus::Completed => ("[✓] ", ink.faint),
            PlanStatus::InProgress => ("[•] ", ink.warning),
            PlanStatus::Pending => ("[ ] ", ink.muted),
        };
        let content = Span::styled(entry.content.clone(), Style::new().fg(color));
        let wrapped = wrap_spans(&[content], width.saturating_sub(MARKER_WIDTH).max(1));
        for (index, mut spans) in wrapped.into_iter().enumerate() {
            let prefix = if index == 0 { marker } else { "    " };
            spans.insert(0, prefix.fg(color));
            lines.push(Line::from(spans));
        }
    }
    lines
}
