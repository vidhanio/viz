//! Where an open thread runs in its Git project: the project's own checkout
//! or a linked worktree.

use rune::{El, Icon, Tx, icon, text};
use rune_kit_core::{Menu, MenuItem, Placement};
use viz_client::protocol::{Project, ThreadId, WorktreeTarget};

use crate::{
    app::Desktop,
    state::{Picker, worktree_label},
    theme::{ICON_SMALL, Size, Theme},
    ui,
};

/// Element key prefix for the toolbar's checkout menu.
const THREAD_CHECKOUT: &str = "thread-checkout";

/// The open thread's branch in the toolbar, for a Git project; its menu
/// moves the thread between the project checkout and worktrees.
#[expect(
    clippy::too_many_lines,
    reason = "the Git toolbar composes its branch, diff, and status controls as one row"
)]
pub fn thread(desktop: &Desktop, theme: &'static Theme, layer: &mut Vec<El>) -> Option<El> {
    let model = &desktop.model;
    let id = model.selection.selected()?;
    let thread = model.summary(id)?;
    let project = thread
        .project
        .as_deref()
        .and_then(|path| model.core.workspace().project(path))?;
    let head = thread
        .worktree
        .as_ref()
        .map_or(&project.head, |worktree| &worktree.head);
    if let Some(warning) = viz_transcript::present::checkout_warning(head) {
        return Some(text(warning).color(theme.danger));
    }
    if !project.head.is_git() {
        return None;
    }
    let open = model.composer.open_picker == Some(Picker::ThreadCheckout) && model.connected();
    let worktree = thread.worktree.as_ref();
    let branch = head.branch();
    let current_branch = model
        .git
        .status
        .as_ref()
        .and_then(|status| status.branch.as_deref());
    let label = current_branch.or(branch).unwrap_or_else(|| {
        if worktree.is_some() {
            "Previous worktree"
        } else {
            "Current checkout"
        }
    });
    let glyph = if worktree.is_some() {
        &ui::GIT_BRANCH_PLUS
    } else {
        &ui::GIT_BRANCH
    };
    let state = if !model.connected() || model.busy() {
        TriggerState::Disabled
    } else if open {
        TriggerState::Open
    } else {
        TriggerState::Closed
    };
    let mut trigger = trigger(THREAD_CHECKOUT, label, glyph, state, theme);
    if state != TriggerState::Disabled {
        trigger = trigger.on_press(toggle(Picker::ThreadCheckout, &project.path));
    }
    let mismatch = worktree.is_none() && current_branch != branch;
    let trigger = if model.busy() {
        ui::with_tooltip(trigger, "Stop the thread to move it", None)
    } else if mismatch && model.git.status.is_some() {
        ui::with_tooltip(
            trigger,
            "The checkout branch changed outside this thread",
            None,
        )
    } else {
        trigger
    };
    let mut menu = Menu::new(format!("{THREAD_CHECKOUT}-menu"))
        .placement(Placement::Bottom)
        .min_width(ui::MENU_WIDTH)
        .open(open)
        .on_close(|desktop: &mut Desktop| desktop.composer_close_picker(None))
        .trigger(trigger);
    if open {
        menu = move_items(
            menu,
            desktop,
            id,
            project,
            worktree.map(|worktree| worktree.path.as_str()),
        );
    }
    super::branch_picker::mount(desktop, "thread-checkout-trigger", theme, layer);
    Some(menu.build(&theme.overlay, layer).min_w(0.0).shrink())
}

fn move_items(
    mut menu: Menu,
    desktop: &Desktop,
    id: ThreadId,
    project: &Project,
    current: Option<&str>,
) -> Menu {
    let busy = desktop.model.busy();
    let action = |label: &str,
                  detail: Option<&str>,
                  glyph: &'static Icon,
                  here: bool,
                  target: WorktreeTarget| {
        let mut item = MenuItem::new(label).icon(glyph);
        if let Some(detail) = detail {
            item = item.description(detail);
        }
        item.checked(here)
            .disabled(here || busy)
            .on_select_tx(move |desktop: &mut Desktop, tx| {
                desktop.move_thread(id, target.clone(), tx);
            })
    };
    menu = menu.group_label(if busy {
        "Stop the thread to move it"
    } else {
        "Move thread to"
    });
    menu = menu
        .item(action(
            "Current checkout",
            project.head.branch(),
            &ui::GIT_BRANCH,
            current.is_none(),
            WorktreeTarget::Local,
        ))
        .item(
            MenuItem::new("New worktree")
                .icon(&ui::GIT_BRANCH_PLUS)
                .disabled(busy)
                .on_select_tx(|desktop: &mut Desktop, tx| {
                    desktop.git_new_worktree(tx);
                }),
        );
    if let Some(checkouts) = desktop.model.checkouts(&project.path) {
        for worktree in checkouts.worktrees.iter().filter(|worktree| !worktree.main) {
            menu = menu.item(action(
                &worktree_label(Some(checkouts), &worktree.path),
                None,
                &ui::GIT_BRANCH,
                current == Some(worktree.path.as_str()),
                WorktreeTarget::Existing {
                    path: worktree.path.clone(),
                },
            ));
        }
    }
    menu
}

/// Opens or closes `picker`, loading `project`'s checkouts on open.
fn toggle(picker: Picker, project: &str) -> impl Fn(&mut Desktop, &mut Tx) + 'static {
    let project = project.to_owned();
    move |desktop: &mut Desktop, tx| {
        desktop.composer_toggle_checkout_picker(picker, project.clone(), tx);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TriggerState {
    Disabled,
    Closed,
    Open,
}

/// A ghost checkout picker trigger in the thread toolbar.
fn trigger(key: &str, label: &str, glyph: &'static Icon, state: TriggerState, theme: &Theme) -> El {
    let disabled = state == TriggerState::Disabled;
    let open = state == TriggerState::Open;
    let ink = if disabled { theme.faint } else { theme.muted };
    let mut trigger = ui::picker_trigger(format!("{key}-trigger"), open, Size::Default, theme)
        .label(format!("Checkout: {label}"))
        .disabled(disabled)
        .focusable(!disabled)
        .max_w(ui::MODEL_TRIGGER_MAX);
    if disabled {
        trigger = trigger.hover(rune::Color::TRANSPARENT);
    }
    trigger
        .child(
            icon(glyph, ICON_SMALL)
                .color(ink)
                .group_color(if disabled { ink } else { theme.text })
                .a11y_hidden(),
        )
        .child(
            text(label)
                .font(theme.ui_medium)
                .color(ink)
                .group_color(if disabled { ink } else { theme.text })
                .min_w(0.0)
                .shrink()
                .truncate()
                .a11y_hidden(),
        )
        .child(ui::picker_chevron(open, theme))
}
