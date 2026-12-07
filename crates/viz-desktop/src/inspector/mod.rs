//! Right-hand thread inspector pane: classic staged/unstaged Git changes tree,
//! active plan checklist, subagent controls, context window meter, and
//! workspace metadata.

mod changes;
mod subagents;

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::IconButtonVariant;
use viz_client::protocol::{PlanContent, PlanPriority, PlanStatus};
use viz_transcript::present::format_tokens;

use crate::{
    app::Desktop,
    keymap::Bind,
    state::TimelineItem,
    theme::{
        HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_PILL, RADIUS_SM, S2, S4, S6, S8, S12, S24, Size,
        Theme,
    },
    ui::{self, ScrollMode},
};

/// Element key of the toolbar button toggling the right-hand inspector pane.
pub const ANCHOR: &str = "thread-details-trigger";

const COPY_CWD_KEY: &str = "inspector-copy-cwd";
const USAGE_WARN_FRACTION: f32 = 0.75;
const USAGE_DANGER_FRACTION: f32 = 0.90;

/// Renders the trailing inspector pane whenever a thread is selected so
/// `SplitView::inspector` can animate open/close and resize smoothly.
pub fn pane(s: &Desktop, t: &'static Theme, layer: &mut Vec<El>) -> Option<El> {
    let id = s.model.selection.selected()?;
    let sections = [
        changes::section(s, t),
        plan(s, t),
        subagents::section(s, id, t, layer),
        usage(s, t),
        workspace(s, t),
    ];
    let mut body = col().w_full().pb(S12);
    for (index, item) in sections.into_iter().flatten().enumerate() {
        if index > 0 {
            body = body.child(ui::rule(t).key(format!("inspector-rule-{index}")));
        }
        body = body.child(item);
    }

    let scroll = ui::scroll_viewport("inspector-scroll", ScrollMode::Top, body, t);

    Some(
        col()
            .key("thread-inspector-pane")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(header(t))
            .child(ui::rule(t).key("inspector-header-rule"))
            .child(scroll),
    )
}

fn header(t: &Theme) -> El {
    row()
        .key("inspector-header")
        .w_full()
        .h(crate::header::CHAT_HEADER_HEIGHT + HAIRLINE)
        .px(S12)
        .gap(S8)
        .center_y()
        .window_drag()
        .child(
            text("Inspector")
                .font(t.ui_medium)
                .color(t.text_strong)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            rune_kit::IconButton::new(&ui::CLOSE)
                .help("Close inspector")
                .shortcut(Bind::Inspector.label())
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .on_press_tx(|s: &mut Desktop, tx| s.inspector_toggle_pane(tx))
                .build(&t.kit)
                .key("inspector-close")
                .no_window_drag(),
        )
}

/// Collapsible inspector section with a disclosure header, optional trailing
/// metadata/actions, and body children when open.
fn collapsible_section(
    s: &Desktop,
    fold_key: &str,
    label: &str,
    default_open: bool,
    trailing: Option<El>,
    body: impl IntoIterator<Item = El>,
    t: &Theme,
) -> El {
    let open = s.model.is_fold_open(fold_key, default_open);
    let toggle_key = fold_key.to_owned();
    let header_trigger = ui::disclosure(
        row()
            .key(format!("{fold_key}-toggle"))
            .h(S24)
            .px(S4)
            .gap(S4)
            .center_y()
            .radius(RADIUS_SM)
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        open,
        t,
    )
    .label(format!("{label} section"))
    .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
        s.timeline_toggle_fold(&toggle_key, default_open, None, Some(tx));
    })
    .child(ui::disclosure_chevron(open, ICON_SMALL, t))
    .child(
        text(label)
            .font(t.small_medium)
            .color(t.muted)
            .group_color(t.text)
            .truncate()
            .shrink()
            .min_w(0.0),
    );

    let header_row = row()
        .key(format!("{fold_key}-header"))
        .w_full()
        .gap(S4)
        .center_y()
        .child(header_trigger)
        .children(trailing);

    let mut root = col()
        .key(fold_key.to_owned())
        .w_full()
        .px(S8)
        .py(S8)
        .gap(S4)
        .child(header_row);

    if open {
        root = root.children(body);
    }
    root
}

fn plan(s: &Desktop, t: &Theme) -> Option<El> {
    let transcript = s.model.transcript()?;
    let steps = transcript
        .displayed_history()
        .iter()
        .chain(&transcript.acp_partial)
        .rev()
        .find_map(|item| match item {
            TimelineItem::Plan(plan) => match &plan.content {
                PlanContent::Items { entries } if !entries.is_empty() => Some(entries.as_slice()),
                _ => None,
            },
            _ => None,
        })?;

    let done = steps
        .iter()
        .filter(|step| step.status == PlanStatus::Completed)
        .count();
    let total = steps.len();
    let count_color = if done == total { t.success } else { t.muted };
    let trailing = text(format!("{done}/{total}"))
        .font(t.mono_micro)
        .color(count_color)
        .pr(S4);

    let rows = col()
        .key("inspector-plan-steps")
        .role("list")
        .w_full()
        .px(S4)
        .gap(S6)
        .children(steps.iter().enumerate().map(|(index, step)| {
            let (mark, ink) = match step.status {
                PlanStatus::Completed => {
                    (icon(&ui::CIRCLE_CHECK, ICON_MD).color(t.success), t.muted)
                }
                PlanStatus::InProgress => (ui::spinner(t), t.text),
                PlanStatus::Pending => (icon(&ui::CIRCLE_DASHED, ICON_MD).color(t.faint), t.text),
            };
            let mut item = row()
                .key(format!("inspector-plan-step-{index}"))
                .role("listitem")
                .w_full()
                .gap(S6)
                .items_start()
                .child(ui::lead(mark, t.small.line_height))
                .child(
                    text(&step.content)
                        .font(t.small)
                        .color(ink)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
            if step.priority == PlanPriority::High && step.status != PlanStatus::Completed {
                item = item.child(text("High").font(t.mono_micro).color(t.warning).pt(S2));
            }
            item
        }));

    Some(collapsible_section(
        s,
        "inspector-plan",
        "Plan",
        true,
        Some(trailing),
        [rows],
        t,
    ))
}

fn usage(s: &Desktop, t: &Theme) -> Option<El> {
    let usage = s.model.thread_state()?.usage.as_ref()?;
    if usage.size == 0 {
        return None;
    }
    let frac = crate::theme::fraction(usage.used, usage.size).clamp(0.0, 1.0);
    let pct = (frac * 100.0).round();
    let (fill_color, pct_color) = if frac >= USAGE_DANGER_FRACTION {
        (t.danger, t.danger)
    } else if frac >= USAGE_WARN_FRACTION {
        (t.warning, t.warning)
    } else {
        (t.accent, t.muted)
    };
    let label = format!(
        "{} / {} tokens",
        format_tokens(usage.used),
        format_tokens(usage.size)
    );
    let pct_label = format!("{pct:.0}%");
    let track = row()
        .key("inspector-usage-track")
        .role("progressbar")
        .label(format!("Context window: {label} ({pct_label})"))
        .w_full()
        .h(S6)
        .radius(RADIUS_PILL)
        .fill(t.surface_recessed)
        .border(HAIRLINE, t.hairline)
        .clip_rounded(RADIUS_PILL)
        .child(
            el().key("inspector-usage-fill")
                .h_full()
                .w_frac(frac)
                .radius(RADIUS_PILL)
                .fill(fill_color)
                .a11y_hidden(),
        );

    let body = col()
        .key("inspector-usage-body")
        .w_full()
        .px(S6)
        .py(S4)
        .gap(S6)
        .child(
            text(label)
                .font(t.mono_micro)
                .color(t.text_secondary)
                .truncate(),
        )
        .child(track);

    Some(collapsible_section(
        s,
        "inspector-usage",
        "Context Window",
        true,
        Some(text(pct_label).font(t.mono_micro).color(pct_color).pr(S4)),
        [body],
        t,
    ))
}

fn workspace(s: &Desktop, t: &Theme) -> Option<El> {
    let state = s.model.thread_state()?;
    let path = state.cwd.clone();
    let copy_path = path.clone();
    let copied = s.model.timeline.copied_key.as_deref() == Some(COPY_CWD_KEY);
    let copy_glyph = if copied { &ui::CHECK } else { &ui::COPY };
    let copy_color = if copied { t.success } else { t.muted };

    let title = if state.worktree.is_some() {
        format!("{} · Worktree", s.model.active_env_key())
    } else {
        s.model.active_env_key().to_owned()
    };

    let copy_row = ui::list_row("workspace-path", title)
        .subtitle(&path)
        .leading_icon(if state.worktree.is_some() {
            &ui::GIT_BRANCH
        } else {
            &ui::FOLDER
        })
        .trailing(ui::lead(icon(copy_glyph, ICON_MD).color(copy_color), 18.0))
        .on_press_tx(move |s: &mut Desktop, tx| {
            s.timeline_copy_with_feedback(COPY_CWD_KEY.into(), copy_path.clone(), tx);
        })
        .build(t);

    let trailing = s.model.connection.live.local_host.then(|| {
        let open_path = path.clone();
        rune_kit::IconButton::new(&ui::EXTERNAL_LINK)
            .help("Open folder")
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press_tx(move |s: &mut Desktop, tx| {
                s.inspector_open_local_dir(open_path.clone(), tx);
            })
            .build(&t.kit)
            .key("inspector-open-folder")
    });

    Some(collapsible_section(
        s,
        "inspector-workspace",
        "Workspace",
        true,
        trailing,
        [copy_row],
        t,
    ))
}
