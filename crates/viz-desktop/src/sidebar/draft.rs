//! Unlaunched thread draft cards and empty/loading primary shelf states.

use rune::{Align, El, col, icon, row, text};
use rune_kit_core::IconButtonVariant;

use crate::{
    app::Desktop,
    state::{DraftPreview, Link, ProjectFilter},
    theme::{HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_CARD, S4, S6, S8, S10, S16, Size, Theme},
    ui,
};

/// Dashed-border card at the top of the triage shelves for an unlaunched
/// thread's draft: filled while open in the composer, pressable otherwise.
#[expect(
    clippy::too_many_lines,
    reason = "one draft card composes its text, target, and actions"
)]
pub(super) fn draft_card(desktop: &Desktop, draft: &DraftPreview, theme: &Theme) -> El {
    let project = draft
        .project_path
        .as_deref()
        .and_then(|path| desktop.model.core.workspace().project(path));
    let project_name = project.map_or("No project", |project| project.name.as_str());
    let id = draft.id;
    let mut card = col()
        .key(format!("draft-{id}"))
        .role("treeitem")
        .label(format!("Draft: {}", draft.title))
        .w_full()
        .px(S10)
        .py(S8)
        .gap(3.0)
        .radius(RADIUS_CARD)
        .fill(if draft.open {
            theme.selected
        } else {
            rune::Color::TRANSPARENT
        })
        .border(HAIRLINE, theme.border_dashed)
        .border_dash(4.0, 3.0)
        .hover_group()
        .child(
            row()
                .w_full()
                .h(18.0)
                .gap(S6)
                .center_y()
                .child(ui::project_mark(project, ICON_MD, theme))
                .child(
                    text(project_name)
                        .font(theme.small)
                        .color(theme.muted)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(
                    rune_kit_core::IconButton::new(&ui::CLOSE)
                        .help("Discard draft")
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(Size::Tiny.kit())
                        .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                            desktop.discard_draft(id, tx);
                        })
                        .build(&theme.kit)
                        .key("discard-draft"),
                ),
        )
        .child(
            row()
                .w_full()
                .min_h(19.0)
                .gap(S6)
                .center_y()
                .a11y_hidden()
                .child(icon(&ui::COMPOSE, ICON_SMALL).color(theme.accent_text))
                .child(
                    text(&draft.title)
                        .font(theme.panel_row)
                        .color(theme.text_strong)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        );
    if draft.branch.is_some() || draft.harness_id.is_some() {
        let mut meta = row().w_full().h(16.0).gap(S6).center_y().a11y_hidden();
        if let Some(branch) = &draft.branch {
            meta = meta.child(
                text(branch)
                    .font(theme.small)
                    .color(theme.faint)
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            );
        } else {
            meta = meta.child(rune::spacer());
        }
        if let (Some(id), Some(name)) = (&draft.harness_id, &draft.harness_name) {
            meta = meta.child(
                icon(ui::harness_icon(id), ICON_MD)
                    .color(theme.text)
                    .help(name),
            );
        }
        card = card.child(meta);
    }
    if !draft.open {
        card = card
            .hover(theme.hover_wash)
            .press(theme.pressed_wash)
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.open_draft(id, tx);
            });
    }
    card
}

/// Loading skeleton or quiet empty state shown when no primary shelves contain
/// threads.
#[expect(
    clippy::too_many_lines,
    reason = "the empty sidebar state composes its illustration, copy, and primary action"
)]
pub(super) fn empty_primary_state(desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    if matches!(model.core.link(), Link::Connecting) && model.core.workspace().thread_count() == 0 {
        return col()
            .key("sidebar-loading")
            .w_full()
            .px(S4)
            .py(S8)
            .child(ui::skeleton_rows("sidebar-skeleton", 4, 56.0, theme));
    }
    if matches!(model.core.link(), Link::Failed(_)) && model.core.workspace().thread_count() == 0 {
        return col()
            .key("sidebar-offline")
            .role("status")
            .w_full()
            .px(S16)
            .py(32.0)
            .items_center()
            .child(
                text("Offline")
                    .font(theme.small)
                    .color(theme.faint)
                    .align(Align::Center),
            );
    }
    let (message, action) = match &model.sidebar.project_filter {
        ProjectFilter::All => (
            "No active threads".to_owned(),
            model.connected().then(|| {
                rune_kit_core::Button::new("Start a new thread")
                    .variant(rune_kit_core::ButtonVariant::Ghost)
                    .control_size(Size::Micro.kit())
                    .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
                        desktop.sidebar_new_thread(tx);
                    })
                    .build(&theme.kit)
            }),
        ),
        ProjectFilter::NoProject(_) => (
            "No threads without a project".to_owned(),
            Some(clear_filter_button(theme)),
        ),
        ProjectFilter::Project(owner, path) => {
            let name = model
                .core
                .replica(owner)
                .project(path)
                .map_or(path.as_str(), |project| project.name.as_str());
            (
                format!("No threads in {name}"),
                Some(clear_filter_button(theme)),
            )
        }
    };
    col()
        .key("sidebar-empty")
        .role("status")
        .w_full()
        .px(S16)
        .py(32.0)
        .gap(S6)
        .items_center()
        .child(
            text(message)
                .font(theme.small)
                .color(theme.faint)
                .align(Align::Center)
                .wrap(),
        )
        .children(action)
}

fn clear_filter_button(theme: &Theme) -> El {
    rune_kit_core::Button::new("Clear filter")
        .variant(rune_kit_core::ButtonVariant::Ghost)
        .control_size(Size::Micro.kit())
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            tx.instant();
            desktop.sidebar_set_project_filter(ProjectFilter::All, tx);
        })
        .build(&theme.kit)
}
