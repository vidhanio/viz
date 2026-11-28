//! Where an open thread runs in its Git project: the project's own checkout
//! or a linked worktree.

use rune::{El, Icon, Tx, icon, text};
use rune_kit::{Menu, MenuItem, Placement};
use viz_client::protocol::{Project, ThreadId, WorktreeTarget};

use crate::{
    app::Desktop,
    model::{Picker, worktree_label},
    theme::{ICON_SMALL, Size, Theme},
    ui,
    update::{ComposerMsg, Msg, SelectionMsg},
};

/// Element key prefix for the toolbar's checkout menu.
const THREAD_CHECKOUT: &str = "thread-checkout";

/// The open thread's branch in the toolbar, for a Git project; its menu
/// moves the thread between the project checkout and worktrees.
pub fn thread(s: &Desktop, t: &'static Theme, layer: &mut Vec<El>) -> Option<El> {
    let m = &s.model;
    let id = m.selection.selected()?;
    let thread = m.summary(id)?;
    let project = thread
        .project
        .as_deref()
        .and_then(|path| m.cache().project(path))
        .filter(|project| project.git)?;
    let open = m.composer.open_picker == Some(Picker::ThreadCheckout) && m.connected();
    let worktree = thread.worktree.as_ref();
    let branch = worktree.map_or(project.branch.as_deref(), |worktree| {
        worktree.branch.as_deref()
    });
    let label = if worktree.is_some() {
        branch.unwrap_or("Previous worktree")
    } else {
        "Current checkout"
    };
    let glyph = if worktree.is_some() {
        &ui::GIT_BRANCH_PLUS
    } else {
        &ui::GIT_BRANCH
    };
    let disabled = !m.connected() || m.busy();
    let mut trigger = trigger(THREAD_CHECKOUT, label, glyph, open, disabled, t);
    if !disabled {
        trigger = trigger.on_press_tx(toggle(Picker::ThreadCheckout, &project.path));
    }
    let mismatch = worktree.is_none()
        && m.git
            .status
            .as_ref()
            .and_then(|status| status.branch.as_deref())
            != branch;
    let trigger = if m.busy() {
        ui::with_tooltip(trigger, "Stop the thread to move it", None)
    } else if mismatch && m.git.status.is_some() {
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
        .on_close(|s: &mut Desktop| s.dispatch_local(Msg::Composer(ComposerMsg::ClosePicker)))
        .trigger(trigger);
    if open {
        menu = move_items(menu, s, id, project, worktree.map(|w| w.path.as_str()));
    }
    super::branch_picker::mount(s, "thread-checkout-trigger", t, layer);
    Some(menu.build(&t.overlay, layer).min_w(0.0).shrink())
}

fn move_items(
    mut menu: Menu,
    s: &Desktop,
    id: ThreadId,
    project: &Project,
    current: Option<&str>,
) -> Menu {
    let busy = s.model.busy();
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
            .on_select_tx(move |s: &mut Desktop, tx| {
                s.dispatch(
                    Msg::Selection(SelectionMsg::MoveThread {
                        thread: id,
                        worktree: target.clone(),
                    }),
                    tx,
                );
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
            project.branch.as_deref(),
            &ui::GIT_BRANCH,
            current.is_none(),
            WorktreeTarget::Local,
        ))
        .item(
            MenuItem::new("New worktree")
                .icon(&ui::GIT_BRANCH_PLUS)
                .disabled(busy)
                .on_select_tx(|s: &mut Desktop, tx| {
                    s.widgets.git_query = rune::TextEdit::new("");
                    super::dispatch(s, crate::update::GitMsg::NewWorktree, tx);
                    tx.focus_when_shown("git-branch-search", false);
                }),
        );
    if let Some(checkouts) = s.model.checkouts(&project.path) {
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
    move |s: &mut Desktop, tx| {
        s.dispatch(
            Msg::Composer(ComposerMsg::ToggleCheckoutPicker {
                picker,
                project: project.clone(),
            }),
            tx,
        );
    }
}

/// A ghost checkout picker trigger in the thread toolbar.
fn trigger(
    key: &str,
    label: &str,
    glyph: &'static Icon,
    open: bool,
    disabled: bool,
    t: &Theme,
) -> El {
    let ink = if disabled { t.faint } else { t.muted };
    let mut trigger = ui::picker_trigger(format!("{key}-trigger"), open, Size::Default, t)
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
                .group_color(if disabled { ink } else { t.text })
                .a11y_hidden(),
        )
        .child(
            text(label)
                .font(t.ui_medium)
                .color(ink)
                .group_color(if disabled { ink } else { t.text })
                .min_w(0.0)
                .shrink()
                .truncate()
                .a11y_hidden(),
        )
        .child(ui::picker_chevron(open, t))
}
