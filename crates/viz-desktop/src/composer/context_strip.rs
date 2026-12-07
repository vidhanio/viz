//! Home screen bottom Context Strip: environment selector, Git worktree mode
//! selector, and branch / base-ref selector.

use rune::{Color, El, Icon, icon, row, text};
use rune_kit::{Menu, MenuItem, Placement};
use viz_client::protocol::{EnvironmentStatus, Project, WorktreeTarget};

use super::branch_picker;
use crate::{
    app::Desktop,
    motion,
    state::{Checkouts, NewThread, Picker, worktree_label},
    theme::{HAIRLINE, ICON_SMALL, RADIUS_SM, S4, S6, S8, S24, S28, Theme},
    ui,
};

const ENV_POPOVER_WIDTH: f32 = 224.0;
const MODE_POPOVER_WIDTH: f32 = 256.0;
const COMPACT_STRIP_WIDTH: f32 = 460.0;

/// Single-line metadata strip rendered directly underneath the composer card on
/// the Home / draft screen.
pub fn home_strip(desktop: &Desktop, compact_width: f32, theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    let compact = compact_width < COMPACT_STRIP_WIDTH;
    let mut left = row().key("context-left").gap(S4).center_y().min_w(0.0);

    if should_show_env(desktop) {
        left = left.child(env_selector(desktop, compact, theme, layer));
    }

    if let Some(project) = model.project().filter(|project| project.git) {
        let draft = model.selection.new_thread();
        left = left
            .child(worktree_mode_selector(
                desktop, draft, project, compact, theme, layer,
            ))
            .child(branch_picker::selector(
                desktop, draft, project, compact, theme, layer,
            ));
    }

    row()
        .key("home-context-strip")
        .w_full()
        .min_h(S28)
        .px(S8)
        .pt(S8)
        .gap(S4)
        .center_y()
        .child(left)
}

fn should_show_env(desktop: &Desktop) -> bool {
    let model = &desktop.model;
    model.connection.environments.len() >= 2
        || model
            .connection
            .environment
            .as_deref()
            .is_some_and(|env| !model.is_local_env(env))
}

/// Shared low-chroma context-strip pill trigger (`24px` height, `12px` icon,
/// subtle hover wash).
#[expect(
    clippy::too_many_arguments,
    reason = "context strip pill trigger configures icon, optional label, state, and chevron"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "one context-strip pill composes its icon, value, and interaction state"
)]
pub(super) fn strip_pill(
    key: &'static str,
    a11y_label: &str,
    glyph: &'static Icon,
    label: Option<&str>,
    open: bool,
    disabled: bool,
    show_chevron: bool,
    theme: &Theme,
) -> El {
    let ink = if open { theme.text } else { theme.muted };
    let fill = if open {
        theme.hover_wash
    } else {
        Color::TRANSPARENT
    };
    let mut trigger = row()
        .key(key)
        .role("combobox")
        .label(a11y_label)
        .help(a11y_label)
        .expanded(open)
        .h(S24)
        .px(S6)
        .gap(5.0)
        .center_y()
        .radius(RADIUS_SM)
        .fill(fill)
        .disabled(disabled)
        .focusable(!disabled)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent);
    if !disabled {
        trigger = trigger
            .hover_group()
            .hover(theme.hover_wash)
            .press(theme.pressed_wash)
            .press_scale(motion::PRESS_SCALE);
    }
    trigger = trigger.child(
        icon(glyph, ICON_SMALL)
            .color(ink)
            .group_color(theme.text)
            .a11y_hidden(),
    );
    if let Some(label) = label {
        trigger = trigger.child(
            text(label)
                .font(theme.small)
                .color(ink)
                .group_color(theme.text)
                .max_w(168.0)
                .shrink()
                .truncate()
                .a11y_hidden(),
        );
    }
    if show_chevron {
        trigger = trigger.child(
            motion::chevron(&ui::CHEVRON_OPEN, ICON_SMALL, open, std::f32::consts::PI)
                .key("chevron")
                .color(ink)
                .group_color(theme.text)
                .a11y_hidden(),
        );
    }
    trigger
}

fn env_selector(desktop: &Desktop, compact: bool, theme: &Theme, layer: &mut Vec<El>) -> El {
    const TRIGGER: &str = "home-env-trigger";
    let model = &desktop.model;
    let open = model.composer.open_picker == Some(Picker::HomeEnv);
    let current = model.active_env_key();
    let is_local = model.is_local_env(current);
    let display = if is_local { "This device" } else { current };
    let glyph = if is_local { &ui::LAPTOP } else { &ui::SERVER };
    let trigger = strip_pill(
        TRIGGER,
        &format!("Environment: {display}"),
        glyph,
        (!compact).then_some(display),
        open,
        false,
        true,
        theme,
    )
    .on_press(|desktop: &mut Desktop| {
        desktop.composer_toggle_picker(Picker::HomeEnv, None);
    });
    let items = model.connection.environments.iter().map(|env| {
        let offline = env.status == EnvironmentStatus::Unreachable;
        let name = if env.status == EnvironmentStatus::Local {
            "This device"
        } else {
            env.id.as_str()
        };
        let glyph = if env.status == EnvironmentStatus::Local {
            &ui::LAPTOP
        } else {
            &ui::SERVER
        };
        let target = env.id.clone();
        let mut item = MenuItem::new(name)
            .icon(glyph)
            .checked(current == env.id)
            .disabled(offline)
            .on_select_tx(move |desktop: &mut Desktop, tx| {
                desktop.composer_close_picker(Some(tx));
                desktop.open_in_environment(target.clone(), None, Some(tx));
            });
        if offline {
            item = item.badge("Offline");
        }
        item
    });
    ui::menu_items(Menu::new("home-env"), items)
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopStart)
        .min_width(ENV_POPOVER_WIDTH)
        .on_close(close_picker)
        .build(&theme.overlay, layer)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one worktree selector composes its mode picker and base-ref control"
)]
fn worktree_mode_selector(
    desktop: &Desktop,
    draft: Option<&NewThread>,
    project: &Project,
    compact: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    const TRIGGER: &str = "draft-checkout-trigger";
    let model = &desktop.model;
    let sending = model.launch_sending();
    let open = model.composer.open_picker == Some(Picker::DraftCheckout) && !sending;
    let checkouts = model.checkouts(&project.path);
    // An untouched draft shows what the server will launch: the project's
    // default checkout.
    let current = project
        .settings
        .checkout(draft.and_then(|draft| draft.launch.worktree.as_ref()));
    let (label, glyph) = match &current {
        WorktreeTarget::Local => ("Current checkout".to_owned(), &ui::FOLDER),
        WorktreeTarget::New { .. } => ("New worktree".to_owned(), &ui::GIT_BRANCH),
        WorktreeTarget::Existing { path } => {
            let branch = worktree_label(checkouts, path);
            (format!("Current worktree ({branch})"), &ui::GIT_BRANCH)
        }
    };
    let path = project.path.clone();
    let trigger = strip_pill(
        TRIGGER,
        &format!("Checkout mode: {label}"),
        glyph,
        (!compact).then_some(label.as_str()),
        open,
        sending,
        true,
        theme,
    )
    .on_press_tx(move |desktop: &mut Desktop, tx| {
        desktop.composer_toggle_checkout_picker(Picker::DraftCheckout, path.clone(), tx);
    });
    ui::menu_items(Menu::new("draft-checkout"), mode_items(checkouts, &current))
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopStart)
        .min_width(MODE_POPOVER_WIDTH)
        .on_close(close_picker)
        .build(&theme.overlay, layer)
}

/// The checkout menu's items: current checkout, new worktree, then each
/// existing non-main worktree. Choosing one records it explicitly, so a
/// project default no longer applies.
fn mode_items(checkouts: Option<&Checkouts>, current: &WorktreeTarget) -> Vec<MenuItem> {
    let mut items = vec![
        mode_item(
            "Current checkout",
            "Work directly in the project folder",
            &ui::FOLDER,
            matches!(current, WorktreeTarget::Local),
            WorktreeTarget::Local,
        ),
        mode_item(
            "New worktree",
            "Isolate changes on a new branch",
            &ui::GIT_BRANCH,
            matches!(current, WorktreeTarget::New { .. }),
            WorktreeTarget::New {
                base: None,
                branch: None,
            },
        ),
    ];
    if let Some(checkouts) = checkouts {
        for worktree in checkouts.worktrees.iter().filter(|worktree| !worktree.main) {
            let name = worktree_label(Some(checkouts), &worktree.path);
            let active = matches!(
                current,
                WorktreeTarget::Existing { path } if path == &worktree.path
            );
            items.push(mode_item(
                &format!("Previous worktree ({name})"),
                "Reuse existing worktree",
                &ui::GIT_BRANCH,
                active,
                WorktreeTarget::Existing {
                    path: worktree.path.clone(),
                },
            ));
        }
    }
    items
}

fn mode_item(
    title: &str,
    description: &str,
    glyph: &'static Icon,
    selected: bool,
    target: WorktreeTarget,
) -> MenuItem {
    MenuItem::new(title)
        .description(description)
        .icon(glyph)
        .checked(selected)
        .on_select_tx(move |desktop: &mut Desktop, tx| {
            desktop.choose_draft_worktree(target.clone(), tx);
        })
}

/// Closes whichever context strip popover is open.
pub(super) fn close_picker(desktop: &mut Desktop) {
    desktop.composer_close_picker(None);
}
