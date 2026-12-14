//! Inspector live-work section: what the harness keeps running in the
//! background, and the terminals and tool calls the user can cancel one by
//! one without stopping the turn.

use rune::{El, Tx, row, text};
use rune_kit_core::IconButtonVariant;
use viz_client::protocol::WorkItem;
use viz_transcript::present::{WorkRow, live_work, live_work_heading};

use super::collapsible_section;
use crate::{
    app::Desktop,
    theme::{S4, Size, Theme},
    ui,
};

pub(super) fn section(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let state = desktop.model.thread_state()?;
    let rows = live_work(state);
    if rows.is_empty() {
        return None;
    }
    let trailing = text(live_work_heading(&rows))
        .font(theme.mono_micro)
        .color(theme.faint)
        .pr(S4);
    let body: Vec<El> = rows
        .iter()
        .enumerate()
        .map(|(index, work)| work_row(desktop, work, index, theme))
        .collect();
    Some(collapsible_section(
        desktop,
        "inspector-work",
        "Live work",
        true,
        Some(trailing),
        body,
        theme,
    ))
}

fn work_row(desktop: &Desktop, work: &WorkRow<'_>, index: usize, theme: &Theme) -> El {
    let key = format!("inspector-work-{index}");
    let glyph = match work.item {
        WorkItem::Terminal { .. } => &ui::TERMINAL,
        WorkItem::ToolCall { .. } => &ui::WRENCH,
        WorkItem::Subagent { .. } => &ui::BOT,
    };
    let mut trailing = row().gap(S4).center_y();
    if work.background {
        trailing = trailing.child(
            text("Background")
                .key("background")
                .font(theme.micro)
                .color(theme.muted),
        );
    }
    if work.cancellable && desktop.model.connected() {
        let item = work.item.clone();
        trailing = trailing.child(
            rune_kit_core::IconButton::new(&ui::STOP)
                .help("Cancel without stopping the turn")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_cancel_work(item.clone(), tx);
                })
                .build(&theme.kit)
                .key(format!("{key}-cancel")),
        );
    }
    ui::list_row(&key, work.label.clone())
        .leading_icon(glyph)
        .trailing(trailing)
        .build(theme)
}
