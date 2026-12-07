//! Delegated task outcome delivery cards (`TaskResultRow`) with expandable
//! Markdown detail and drill-down link to the child thread.

use rune::{El, Tx, col, icon, row, text};
use rune_kit::{ButtonVariant, Markdown};
use viz_client::protocol::RunStatus;
use viz_transcript::present::delegation_status;

use crate::{
    app::Desktop,
    motion,
    state::{TaskResultRow, first_non_empty_line},
    theme::{CARD_INSET, HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_CARD, S4, S6, S8, S12, Size, Theme},
    ui,
};

/// Delegated task outcome card delivered back into its parent thread.
pub fn task_result(s: &Desktop, result: &TaskResultRow, t: &Theme) -> El {
    let m = &s.model;
    let fold_key = format!("{}-detail", result.key);
    let has_detail = !result.detail.is_empty();
    let open = has_detail && m.is_fold_open(&fold_key, false);
    let heading = task_result_heading(s, result, fold_key, has_detail, open, t);

    let mut card = col()
        .key("card")
        .w_full()
        .radius(RADIUS_CARD)
        .fill(t.surface)
        .border(HAIRLINE, t.hairline)
        .clip_rounded(RADIUS_CARD)
        .child(heading);

    if open {
        let cwd = s.model.thread_state().map(|st| st.cwd.as_str());
        let prepared = super::markdown::prepare_entity_markdown(&result.detail, &s.model);
        card = card.child(
            col().key("detail").w_full().child(ui::rule(t)).child(
                col().w_full().padding(S12).child(
                    super::markdown::with_entity_pills(
                        Markdown::new(prepared.text.into_owned())
                            .style(t.markdown().body_font(t.ui).text(t.muted).link(t.text))
                            .selectable(true),
                        prepared.tooltips,
                        cwd,
                        t,
                    )
                    .build(&t.kit)
                    .w_full(),
                ),
            ),
        );
    }

    let row_el = col().key(result.key.clone()).w_full().py(S4).child(card);
    if has_detail {
        motion::fold_row(row_el)
    } else {
        row_el.arrives_whole()
    }
}

fn task_result_heading(
    s: &Desktop,
    result: &TaskResultRow,
    fold_key: String,
    has_detail: bool,
    open: bool,
    t: &Theme,
) -> El {
    let task = s
        .model
        .delegated()
        .iter()
        .find(|task| task.legacy_task_ids.contains(&result.task));
    let outcome = result.outcome.as_ref();
    let title = outcome
        .map(|outcome| outcome.title.as_str())
        .filter(|title| !title.is_empty())
        .or_else(|| {
            task.map(|task| task.title.as_str())
                .filter(|title| !title.is_empty())
        })
        .unwrap_or("Delegated task");
    let (word, ink) = match outcome.map(|outcome| outcome.status) {
        Some(RunStatus::Completed) => ("finished", t.success),
        Some(RunStatus::Interrupted) => (delegation_status(RunStatus::Interrupted), t.danger),
        Some(RunStatus::Failed) => (delegation_status(RunStatus::Failed), t.danger),
        Some(RunStatus::Cancelled) => ("was stopped", t.muted),
        Some(status) => (delegation_status(status), t.muted),
        None => ("ended", t.muted),
    };
    let preview = (!open)
        .then(|| first_non_empty_line(&result.detail))
        .flatten();
    let header_key = format!("{}-head", result.key);

    let mut heading = row()
        .key(header_key.clone())
        .label(format!("{title} {word}"))
        .w_full()
        .px(CARD_INSET)
        .py(S8)
        .gap(S6)
        .center_y()
        .child(icon(&ui::INBOX, ICON_MD).color(t.delegated).a11y_hidden())
        .child(
            text(title)
                .font(t.ui_medium)
                .color(t.text)
                .truncate()
                .shrink(),
        )
        .child(text(word).font(t.small_medium).color(ink))
        .child(
            text(preview.unwrap_or_default())
                .font(t.small)
                .color(t.muted)
                .truncate()
                .shrink()
                .grow(1.0)
                .min_w(0.0),
        );

    if has_detail {
        heading = ui::disclosure(heading, open, t)
            .on_press_tx(super::toggle_fold(fold_key, false, Some(header_key)))
            .child(ui::disclosure_chevron(open, ICON_SMALL, t));
    }

    if let Some((child, environment)) = task.filter(|task| task.reachable).and_then(|task| {
        task.open_thread()
            .map(|child| (child, task.environment.clone()))
    }) {
        heading = heading.child(
            rune_kit::Button::new("Open")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
                    s.timeline_open_thread_link(child, Some(environment.clone()), tx);
                })
                .build(&t.kit)
                .key("open"),
        );
    }

    heading
}
