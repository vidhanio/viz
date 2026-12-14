//! Right-hand thread inspector pane: classic staged/unstaged Git changes tree,
//! active plan checklist, subagent controls, live background and cancellable
//! work, context window meter, and
//! workspace metadata.

mod changes;
mod subagents;
mod work;

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit_core::IconButtonVariant;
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
pub fn pane(desktop: &Desktop, theme: &'static Theme, layer: &mut Vec<El>) -> Option<El> {
    let id = desktop.model.selection.selected()?;
    let sections = [
        changes::section(desktop, theme),
        plan(desktop, theme),
        subagents::section(desktop, id, theme, layer),
        work::section(desktop, theme),
        usage(desktop, theme),
        workspace(desktop, theme),
    ];
    let mut body = col().w_full().pb(S12);
    for (index, item) in sections.into_iter().flatten().enumerate() {
        if index > 0 {
            body = body.child(ui::rule(theme).key(format!("inspector-rule-{index}")));
        }
        body = body.child(item);
    }

    let scroll = ui::scroll_viewport("inspector-scroll", ScrollMode::Top, body, theme);

    Some(
        col()
            .key("thread-inspector-pane")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(header(theme))
            .child(ui::rule(theme).key("inspector-header-rule"))
            .child(scroll),
    )
}

fn header(theme: &Theme) -> El {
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
                .font(theme.ui_medium)
                .color(theme.text_strong)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            rune_kit_core::IconButton::new(&ui::CLOSE)
                .help("Close inspector")
                .shortcut(Bind::Inspector.label())
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .on_press(|desktop: &mut Desktop, tx: &mut Tx| desktop.inspector_toggle_pane(tx))
                .build(&theme.kit)
                .key("inspector-close")
                .no_window_drag(),
        )
}

/// Collapsible inspector section with a disclosure header, optional trailing
/// metadata/actions, and body children when open.
#[expect(
    clippy::too_many_arguments,
    reason = "one collapsible section composes its header, body, and open state"
)]
fn collapsible_section(
    desktop: &Desktop,
    fold_key: &str,
    label: &str,
    default_open: bool,
    trailing: Option<El>,
    body: impl IntoIterator<Item = El>,
    theme: &Theme,
) -> El {
    let open = desktop.model.is_fold_open(fold_key, default_open);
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
        theme,
    )
    .label(format!("{label} section"))
    .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
        desktop.timeline_toggle_fold(&toggle_key, default_open, None, Some(tx));
    })
    .child(ui::disclosure_chevron(open, ICON_SMALL, theme))
    .child(
        text(label)
            .font(theme.small_medium)
            .color(theme.muted)
            .group_color(theme.text)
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

#[expect(
    clippy::too_many_lines,
    reason = "the plan inspector renders its steps and progress as one panel"
)]
fn plan(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let transcript = desktop.model.transcript()?;
    let steps = transcript
        .displayed_history()
        .iter()
        .chain(&transcript.acp_partial)
        .rev()
        .find_map(|item| match item {
            TimelineItem::Plan(plan) => match &plan.content {
                PlanContent::Items { entries } if !entries.is_empty() => Some(entries.as_slice()),
                PlanContent::Items { .. } | PlanContent::Markdown { .. } | PlanContent::Removed => {
                    None
                }
            },
            TimelineItem::User(_)
            | TimelineItem::Text { .. }
            | TimelineItem::Thinking { .. }
            | TimelineItem::Tool(_)
            | TimelineItem::Compaction(_)
            | TimelineItem::Media(_)
            | TimelineItem::SessionMessage(_)
            | TimelineItem::Continued { .. }
            | TimelineItem::TurnStatus { .. }
            | TimelineItem::TaskResult(_)
            | TimelineItem::Notice { .. }
            | TimelineItem::TurnEnd(_) => None,
        })?;

    let done = steps
        .iter()
        .filter(|step| step.status == PlanStatus::Completed)
        .count();
    let total = steps.len();
    let count_color = if done == total {
        theme.success
    } else {
        theme.muted
    };
    let trailing = text(format!("{done}/{total}"))
        .font(theme.mono_micro)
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
                PlanStatus::Completed => (
                    icon(&ui::CIRCLE_CHECK, ICON_MD).color(theme.success),
                    theme.muted,
                ),
                PlanStatus::InProgress => (ui::spinner(theme), theme.text),
                PlanStatus::Pending => (
                    icon(&ui::CIRCLE_DASHED, ICON_MD).color(theme.faint),
                    theme.text,
                ),
            };
            let mut item = row()
                .key(format!("inspector-plan-step-{index}"))
                .role("listitem")
                .w_full()
                .gap(S6)
                .items_start()
                .child(ui::lead(mark, theme.small.line_height))
                .child(
                    text(&step.content)
                        .font(theme.small)
                        .color(ink)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
            if step.priority == PlanPriority::High && step.status != PlanStatus::Completed {
                item = item.child(
                    text("High")
                        .font(theme.mono_micro)
                        .color(theme.warning)
                        .pt(S2),
                );
            }
            item
        }));

    Some(collapsible_section(
        desktop,
        "inspector-plan",
        "Plan",
        true,
        Some(trailing),
        [rows],
        theme,
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "the usage inspector renders its token and context figures as one panel"
)]
fn usage(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let usage = desktop.model.thread_state()?.usage.as_ref()?;
    if usage.size == 0 {
        return None;
    }
    let frac = crate::theme::fraction(usage.used, usage.size).clamp(0.0, 1.0);
    let pct = (frac * 100.0).round();
    let (fill_color, pct_color) = if frac >= USAGE_DANGER_FRACTION {
        (theme.danger, theme.danger)
    } else if frac >= USAGE_WARN_FRACTION {
        (theme.warning, theme.warning)
    } else {
        (theme.accent, theme.muted)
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
        .fill(theme.surface_recessed)
        .border(HAIRLINE, theme.hairline)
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
                .font(theme.mono_micro)
                .color(theme.text_secondary)
                .truncate(),
        )
        .child(track);

    Some(collapsible_section(
        desktop,
        "inspector-usage",
        "Context Window",
        true,
        Some(
            text(pct_label)
                .font(theme.mono_micro)
                .color(pct_color)
                .pr(S4),
        ),
        [body],
        theme,
    ))
}

fn workspace(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let state = desktop.model.thread_state()?;
    let path = state.cwd.clone();
    let copy_path = path.clone();
    let copied = desktop.model.timeline.copied_key.as_deref() == Some(COPY_CWD_KEY);
    let copy_glyph = if copied { &ui::CHECK } else { &ui::COPY };
    let copy_color = if copied { theme.success } else { theme.muted };

    let title = if state.worktree.is_some() {
        format!("{} · Worktree", desktop.model.active_env_key())
    } else {
        desktop.model.active_env_key().to_owned()
    };

    let copy_row = ui::list_row("workspace-path", title)
        .subtitle(&path)
        .leading_icon(if state.worktree.is_some() {
            &ui::GIT_BRANCH
        } else {
            &ui::FOLDER
        })
        .trailing(ui::lead(icon(copy_glyph, ICON_MD).color(copy_color), 18.0))
        .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_copy_with_feedback(COPY_CWD_KEY.into(), copy_path.clone(), tx);
        })
        .build(theme);

    let trailing = desktop.model.core.same_host().then(|| {
        let open_path = path.clone();
        rune_kit_core::IconButton::new(&ui::EXTERNAL_LINK)
            .help("Open folder")
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.inspector_open_local_dir(open_path.clone(), tx);
            })
            .build(&theme.kit)
            .key("inspector-open-folder")
    });

    Some(collapsible_section(
        desktop,
        "inspector-workspace",
        "Workspace",
        true,
        trailing,
        [copy_row],
        theme,
    ))
}
