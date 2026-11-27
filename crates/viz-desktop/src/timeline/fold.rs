//! Live Working header and Completed Turn Fold (`"Worked for 5s >"`), driven
//! by zero-bounce critically-damped springs from [`crate::motion`].

use rune::{El, col, el, row, text};

use super::lane;
use crate::{
    app::Desktop,
    model::{
        TimelineItem, ToolBadge, TurnView, format_clock_hm, format_turn_duration,
        work_group_summary,
    },
    motion,
    theme::{ICON_MD, ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, Theme},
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

/// Renders the live Working header as a direct row of the timeline's flat
/// growth stack.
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

    let header_row = row()
        .key(format!("{}-working-head", turn.key))
        .role("status")
        .label(if compacting { "Compacting" } else { "Working" })
        .w_full()
        .px(S4)
        .pt(S4)
        .pb(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM)
        .child(ui::radar(ICON_SMALL, t.accent, t))
        .child(label_el);

    lane(
        col()
            .key(format!("{}-working", turn.key))
            .w_full()
            .pb(S6)
            .child(header_row)
            .child(ui::rule(t).key("working-rule")),
    )
}

/// Renders the collapsible earlier-steps disclosure trigger for a live turn as
/// a direct row of the timeline's flat growth stack.
pub fn live_earlier_header(s: &Desktop, turn: &TurnView<'_>, t: &Theme) -> El {
    let fold_key = format!("{}-live-earlier", turn.key);
    let open = s.model.is_fold_open(&fold_key, false);
    let settled: Vec<(&TimelineItem, bool)> = turn
        .work
        .iter()
        .copied()
        .filter(|&(item, streaming)| !is_live_work_item(item, streaming))
        .collect();
    let summary = work_group_summary(&settled);
    let header_key = format!("{fold_key}-head");
    let toggle_key = fold_key.clone();
    let anchor = header_key.clone();
    let base = row()
        .key(header_key)
        .w_full()
        .min_h(crate::theme::S24)
        .px(S4)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    let trigger = ui::disclosure(base, open, t)
        .label(summary.clone())
        .on_press_tx(super::toggle_fold(toggle_key, false, Some(anchor)))
        .child(
            text(summary)
                .font(t.small)
                .color(t.muted)
                .group_color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(ui::disclosure_chevron(open, ICON_SMALL, t));

    lane(col().key(fold_key).w_full().pb(S2).child(trigger))
}

/// Renders the hairline-underlined Completed Turn Fold (`"Worked for 5s >"`)
/// header as a direct row of the timeline's flat growth stack.
pub fn completed_fold_header(s: &Desktop, turn: &TurnView<'_>, t: &Theme) -> El {
    let m = &s.model;
    let fold_key = turn.fold_key();
    let default_open = turn.interrupted;
    let open = m.is_fold_open(&fold_key, default_open);

    let label = fold_label(turn);
    let failures = turn
        .work
        .iter()
        .filter(|(item, _)| matches!(item, TimelineItem::Tool(tool) if tool.status == ToolBadge::Failed))
        .count();
    let clock = turn.ended_at.and_then(format_clock_hm);

    let header_key = format!("{fold_key}-header");
    let toggle_key = fold_key.clone();
    let anchor = header_key.clone();

    let base = row()
        .key(header_key)
        .w_full()
        .px(S4)
        .pt(S4)
        .pb(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    let mut header = ui::disclosure(base, open, t)
        .hover(rune::Color::TRANSPARENT)
        .label(label.clone())
        .on_press_tx(super::toggle_fold(toggle_key, default_open, Some(anchor)))
        .child(
            text(label)
                .font(t.ui)
                .color(t.muted)
                .group_color(t.text)
                .truncate()
                .shrink(),
        )
        .child(ui::disclosure_chevron(open, ICON_MD, t))
        .child(el().grow(1.0).min_w(0.0).a11y_hidden());

    if failures > 0 {
        header = header.child(
            text(format!("{failures} failed"))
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

    lane(
        col()
            .key(fold_key)
            .w_full()
            .pb(S6)
            .child(header)
            .child(ui::rule(t).key("fold-rule")),
    )
}

fn fold_label(turn: &TurnView<'_>) -> String {
    let only_thought = turn
        .work
        .iter()
        .all(|(item, _)| matches!(item, TimelineItem::Thinking { .. }));
    let duration = turn
        .duration_ms()
        .filter(|&ms| ms >= 500)
        .map(format_turn_duration);
    if turn.interrupted {
        return duration.map_or_else(
            || "You stopped".to_owned(),
            |dur| format!("You stopped after {dur}"),
        );
    }
    if turn.continued {
        return duration.map_or_else(
            || "Continued".to_owned(),
            |dur| format!("Continued for {dur}"),
        );
    }
    if only_thought {
        return duration.map_or_else(|| "Thought".to_owned(), |dur| format!("Thought for {dur}"));
    }
    duration.map_or_else(
        || {
            let count = turn.work.len();
            format!(
                "Worked · {count} {}",
                crate::model::plural(count, "step", "steps")
            )
        },
        |dur| format!("Worked for {dur}"),
    )
}
