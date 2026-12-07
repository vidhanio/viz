//! Live Working header (`"● Working for 14s"`) and Completed Turn Fold
//! (`"Worked for 22m ∨"`).

use rune::{El, col, el, row, text};
use viz_transcript::present::{format_clock_hm, format_duration, format_worked_label};

use super::lane;
use crate::{
    app::Desktop,
    motion,
    state::ProjectedTurn,
    theme::{ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, S12, Theme},
    ui,
};

/// Renders the live Working header (`"● Working for 14s"`) as a direct row of
/// the timeline's flat growth stack.
pub fn live_working_header(desktop: &Desktop, turn: &ProjectedTurn, theme: &Theme) -> El {
    let now = desktop.model.disclosure.tool_clock;
    let compacting = turn.compaction == Some(viz_client::protocol::CompactionStatus::InProgress);
    let elapsed_ms = turn.span.elapsed_ms(now);
    let prefix = if compacting {
        "Compacting for "
    } else if elapsed_ms.is_some() {
        "Working for "
    } else {
        "Working"
    };

    let label_el = elapsed_ms.map_or_else(
        || text(prefix).font(theme.ui).color(theme.muted),
        |ms| {
            let secs = (ms / 1_000).max(0);
            let label = format_duration(ms);
            #[expect(
                clippy::cast_precision_loss,
                reason = "elapsed turn seconds stay well within exact f64 range"
            )]
            let value = secs as f64;
            row()
                .center_y()
                .child(text(prefix).font(theme.ui).color(theme.muted))
                .child(
                    motion::RollingCount::new(
                        format!("{}-elapsed", turn.spec.key),
                        label,
                        value,
                        theme.ui,
                        theme.muted,
                    )
                    .build(&theme.kit),
                )
        },
    );

    let header_row = row()
        .key(format!("{}-working-head", turn.spec.key))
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
                .child(ui::radar(ICON_SMALL, theme.accent, theme))
                .child(label_el),
        );

    lane(
        col()
            .key(format!("{}-working", turn.spec.key))
            .w_full()
            .pb(S2)
            .child(header_row),
    )
}

/// Renders the Completed Turn Fold (`"Worked for 22m ∨"`) header as a direct
/// row of the timeline's flat growth stack.
pub fn completed_fold_header(desktop: &Desktop, turn: &ProjectedTurn, theme: &Theme) -> El {
    let fold_key = turn.fold_key();
    let default_open = turn.fold_default_open();
    let open = desktop.model.is_fold_open(&fold_key, default_open);
    let label = format_worked_label(
        turn.span.duration_ms(),
        turn.work.total_steps,
        turn.worked_state(),
    );
    let clock = turn.span.ended_at.and_then(format_clock_hm);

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
    let mut header = ui::disclosure(base, open, theme)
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
                        .font(theme.ui)
                        .color(theme.muted)
                        .group_color(theme.text)
                        .truncate()
                        .shrink(),
                )
                .child(ui::disclosure_chevron(open, ICON_SMALL, theme)),
        )
        .child(el().grow(1.0).min_w(0.0).a11y_hidden());

    if turn.work.failures > 0 {
        header = header.child(
            text(format!("{} failed", turn.work.failures))
                .key("failures")
                .font(theme.micro)
                .color(theme.danger),
        );
    }
    if let Some(clock) = clock {
        header = header.child(
            text(clock)
                .key("clock")
                .font(theme.micro)
                .color(theme.faint)
                .group_opacity(0.0, 1.0),
        );
    }

    lane(col().key(fold_key).w_full().pb(S2).child(header))
}
