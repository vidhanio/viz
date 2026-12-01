//! Live Working header and Completed Turn Fold (`"Worked for 22m ∨  ○ 6/6
//! steps"`), matching the stacked nested step-counter timeline pattern.

use rune::{El, col, el, row, text};
use rune_kit::ProgressCircle;
use viz_client::present::{format_worked_label, plural};

use super::lane;
use crate::{
    app::Desktop,
    model::{TimelineItem, ToolBadge, TurnView, format_clock_hm, format_turn_duration},
    motion,
    theme::{ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, S12, Theme, fraction},
    ui,
};

/// Whether a work-log entry is still actively streaming or running.
pub const fn is_live_work_item(item: &TimelineItem, streaming: bool) -> bool {
    streaming
        || matches!(
            item,
            TimelineItem::Tool(tool) if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running)
        )
}

/// Compact circular progress indicator + `done/total steps` counter shown
/// beside the turn fold header.
fn step_counter(settled: usize, total: usize, t: &Theme) -> Option<El> {
    if total == 0 {
        return None;
    }
    let progress = fraction(settled as u64, total as u64);
    let label = format!("{settled}/{total} {}", plural(total, "step", "steps"));
    Some(
        row()
            .gap(S4)
            .center_y()
            .child(
                ProgressCircle::new(progress)
                    .size(ICON_SMALL)
                    .label(label.clone())
                    .build(&t.k),
            )
            .child(text(label).font(t.small).color(t.muted)),
    )
}

/// Renders the live Working header (`"● Working for 14s   ○ 3/5 steps"`) as a
/// direct row of the timeline's flat growth stack.
pub fn live_working_header(s: &Desktop, turn: &TurnView<'_>, t: &Theme) -> El {
    let now = s.model.disclosure.tool_clock;
    let compacting = turn.compaction == Some(viz_client::protocol::CompactionStatus::InProgress);
    let elapsed_ms = turn.elapsed_ms(now);
    let prefix = if compacting {
        "Compacting for "
    } else if elapsed_ms.is_some() {
        "Working for "
    } else {
        "Working"
    };

    let label_el = elapsed_ms.map_or_else(
        || text(prefix).font(t.ui).color(t.muted),
        |ms| {
            let secs = (ms / 1_000).max(0);
            let label = format_turn_duration(ms);
            #[expect(
                clippy::cast_precision_loss,
                reason = "elapsed turn seconds stay well within exact f64 range"
            )]
            let value = secs as f64;
            row()
                .center_y()
                .child(text(prefix).font(t.ui).color(t.muted))
                .child(motion::rolling_count(
                    format!("{}-elapsed", turn.key),
                    label,
                    value,
                    t.ui,
                    t.muted,
                    false,
                    &t.k,
                ))
        },
    );

    let mut header_row = row()
        .key(format!("{}-working-head", turn.key))
        .role("status")
        .label(if compacting { "Compacting" } else { "Working" })
        .w_full()
        .px(S4)
        .pt(S4)
        .pb(S4)
        .gap(S8)
        .center_y()
        .radius(RADIUS_SM)
        .child(
            row()
                .gap(S6)
                .center_y()
                .child(ui::radar(ICON_SMALL, t.accent, t))
                .child(label_el),
        );

    if let Some(counter) = step_counter(turn.work.settled_steps, turn.work.total_steps, t) {
        header_row = header_row.child(counter);
    }

    lane(
        col()
            .key(format!("{}-working", turn.key))
            .w_full()
            .pb(S2)
            .child(header_row),
    )
}

/// Renders the Completed Turn Fold (`"Worked for 22m ∨   ○ 6/6 steps"`) header
/// as a direct row of the timeline's flat growth stack.
pub fn completed_fold_header(s: &Desktop, turn: &TurnView<'_>, t: &Theme) -> El {
    let m = &s.model;
    let fold_key = turn.fold_key();
    let default_open = turn.interrupted || turn.work.failures > 0;
    let open = m.is_fold_open(&fold_key, default_open);

    let label = format_worked_label(
        turn.duration_ms(),
        turn.work.total_steps,
        turn.work.only_thought,
        turn.interrupted,
        turn.continued,
    );
    let clock = turn.ended_at.and_then(format_clock_hm);

    let header_key = format!("{fold_key}-header");
    let toggle_key = fold_key.clone();
    let anchor = header_key.clone();

    let base = row()
        .key(header_key)
        .w_full()
        .px(S4)
        .pt(S6)
        .pb(S4)
        .gap(S12)
        .center_y()
        .radius(RADIUS_SM);
    let mut header = ui::disclosure(base, open, t)
        .hover(rune::Color::TRANSPARENT)
        .label(label.clone())
        .on_press_tx(super::toggle_fold(toggle_key, default_open, Some(anchor)))
        .child(
            row()
                .gap(S4)
                .center_y()
                .shrink()
                .min_w(0.0)
                .child(
                    text(label)
                        .font(t.ui)
                        .color(t.muted)
                        .group_color(t.text)
                        .truncate()
                        .shrink(),
                )
                .child(ui::disclosure_chevron(open, ICON_SMALL, t)),
        );

    if let Some(counter) = step_counter(turn.work.settled_steps, turn.work.total_steps, t) {
        header = header.child(counter);
    }

    header = header.child(el().grow(1.0).min_w(0.0).a11y_hidden());

    if turn.work.failures > 0 {
        header = header.child(
            text(format!("{} failed", turn.work.failures))
                .font(t.micro)
                .color(t.danger),
        );
    }
    if let Some(clock) = clock {
        header = header.child(
            text(clock)
                .font(t.micro)
                .color(t.faint)
                .group_opacity(0.0, 1.0),
        );
    }

    lane(col().key(fold_key).w_full().pb(S2).child(header))
}
