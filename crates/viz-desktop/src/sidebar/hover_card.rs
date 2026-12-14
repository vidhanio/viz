//! Shared centered, animated thread hover preview card built on
//! [`rune_kit_core::HoverCard`] for both left sidebar thread cards and right
//! subagent cards.

use rune::{El, Icon, col, icon, row, text};
use rune_kit_core::{HoverCard, Placement};
use viz_client::protocol::{ThreadStatus, ThreadSummary};

use crate::{
    app::Desktop,
    state::thread_title,
    theme::{ICON_MD, S4, S6, S8, S12, Theme},
    ui,
};

/// Fixed width of the floating hover preview card (points).
const HOVER_CARD_WIDTH: f32 = 248.0;

/// Wraps `trigger` in a center-aligned, animated [`rune_kit_core::HoverCard`]
/// positioned on `placement` (`Placement::Right` for the left sidebar,
/// `Placement::Left` for the right subagent panel).
#[expect(
    clippy::too_many_arguments,
    reason = "the hover card wraps one anchor with its metadata, placement, and delay"
)]
pub fn wrap_hover_card(
    key: impl Into<String>,
    trigger: El,
    placement: Placement,
    open: bool,
    body: impl FnOnce() -> El,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let mut card = HoverCard::new(key)
        .trigger(trigger)
        .placement(placement)
        .open(open);
    if open {
        card = card.child(body().a11y_hidden());
    }
    card.build(&theme.overlay, layer)
}

/// Shared title, standing, and metadata body for a hovered thread card.
pub fn thread_preview(desktop: &Desktop, thread: &ThreadSummary, theme: &Theme) -> El {
    let project = thread
        .project
        .as_deref()
        .and_then(|path| desktop.model.core.workspace().project(path));
    let standing = match thread.status {
        ThreadStatus::Working => Some(("Working", theme.accent)),
        ThreadStatus::Failed => Some(("Failed", theme.danger)),
        ThreadStatus::Idle => None,
    };
    let mut header = col().w_full().gap(S4).child(
        text(thread_title(thread))
            .font(theme.panel_row)
            .color(theme.text_strong)
            .wrap()
            .max_lines(3)
            .w_full(),
    );
    if let Some((word, ink)) = standing {
        header = header.child(
            row()
                .gap(S6)
                .center_y()
                .child(ui::dot(ink))
                .child(text(word).font(theme.small).color(ink)),
        );
    }
    col()
        .w(HOVER_CARD_WIDTH)
        .padding(S12)
        .gap(S8)
        .child(header)
        .child(ui::rule(theme))
        .child(hover_metadata(desktop, thread, project, theme))
}

#[expect(
    clippy::too_many_lines,
    reason = "hover metadata composes its title, status, and timing rows"
)]
fn hover_metadata(
    desktop: &Desktop,
    thread: &ThreadSummary,
    project: Option<&viz_client::protocol::Project>,
    theme: &Theme,
) -> El {
    let model = &desktop.model;
    let env_name = thread
        .parent_environment
        .as_deref()
        .unwrap_or_else(|| model.active_env_key());
    let is_remote = thread
        .parent_environment
        .as_deref()
        .is_some_and(|env| env != model.active_env_key())
        || model
            .core
            .environments()
            .iter()
            .find(|env| env.id == env_name)
            .is_some_and(|env| env.status != viz_client::protocol::EnvironmentStatus::Local);
    let branch = thread
        .worktree
        .as_ref()
        .and_then(|wt| wt.head.branch())
        .or_else(|| project.and_then(|project| project.head.branch()));

    let mut meta = col().w_full().gap(5.0);
    meta = meta.child(
        row()
            .w_full()
            .gap(S6)
            .center_y()
            .child(ui::project_mark(project, ICON_MD, theme))
            .child(
                text(project.map_or("No project", |project| project.name.as_str()))
                    .font(theme.small)
                    .color(theme.muted)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
            ),
    );
    meta = meta.child(meta_row(
        if is_remote { &ui::SERVER } else { &ui::MONITOR },
        if is_remote { theme.info } else { theme.faint },
        env_name,
        theme,
    ));
    if let Some(branch) = branch {
        let label = if thread.worktree.is_some() {
            format!("{branch} · worktree")
        } else {
            branch.to_owned()
        };
        meta = meta.child(meta_row(&ui::GIT_BRANCH, theme.faint, &label, theme));
    }
    let model_label = model_summary(thread);
    meta = meta.child(meta_row(
        ui::harness_icon(&thread.harness),
        theme.muted,
        &model_label,
        theme,
    ));
    if thread.waiting_on > 0 {
        let label = if thread.waiting_on == 1 {
            "1 delegated task running".to_owned()
        } else {
            format!("{} delegated tasks running", thread.waiting_on)
        };
        meta = meta.child(meta_row(&ui::AGENT, theme.delegated, &label, theme));
    }
    meta
}

fn meta_row(glyph: &'static Icon, ink: rune::Color, label: &str, theme: &Theme) -> El {
    row()
        .w_full()
        .gap(S6)
        .center_y()
        .child(icon(glyph, 13.0).color(ink).a11y_hidden())
        .child(
            text(label)
                .font(theme.small)
                .color(theme.muted)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
}

fn model_summary(thread: &ThreadSummary) -> String {
    let thinking = thread.thinking.as_deref().map(crate::state::thinking_label);
    match (thread.model.as_deref(), thinking) {
        (Some(model), Some(thinking)) => format!("{model} · {thinking}"),
        (Some(model), None) => model.to_owned(),
        (None, Some(thinking)) => format!("{} · {thinking}", thread.harness_name),
        (None, None) => thread.harness_name.clone(),
    }
}
