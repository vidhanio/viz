//! Thread context menu (used from both sidebar cards and the top chat title)
//! on `rune_kit::Menu`, with nested submenus (Move to project, Copy).

use rune::{El, Icon};
use rune_kit::{Menu, MenuEntry, MenuItem};
use viz_client::{
    protocol::{Project, ThreadId, ThreadSummary, TriageAction},
    triage::{Shelf, ThreadTriage as _},
};

use crate::{
    app::Desktop,
    state::{ContextMenuTarget, ContextSubmenu, ProjectFilter, SidebarEdit},
    theme::{S16, Theme},
    ui,
};

/// Preferred width of the primary thread context menu (points).
const CONTEXT_MENU_WIDTH: f32 = 208.0;

/// A row that applies `action` to `thread`, offering undo as `undo_title`.
fn triage(
    label: &str,
    thread: ThreadId,
    action: TriageAction,
    undo_title: Option<&'static str>,
) -> MenuItem {
    MenuItem::new(label).on_select_tx(move |desktop: &mut Desktop, tx| {
        desktop.sidebar_triage(thread, action.clone(), undo_title, tx);
    })
}

/// A row that manages the open state of `kind`'s nested `entries`.
fn submenu(
    label: &str,
    glyph: &'static Icon,
    kind: ContextSubmenu,
    entries: Vec<MenuEntry>,
    open: Option<ContextSubmenu>,
) -> MenuItem {
    MenuItem::new(label)
        .icon(glyph)
        .submenu(entries, open == Some(kind))
        .on_submenu(move |desktop: &mut Desktop, open| {
            desktop.sidebar_set_submenu(kind, open);
        })
}

/// Mounts the thread context menu into `layer` when open for `key`.
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "single exhaustive thread context menu definition"
)]
pub(super) fn thread_context_menu(
    desktop: &Desktop,
    thread: &ThreadSummary,
    target: ContextMenuTarget,
    window_width: f32,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let shelf = thread.shelf();
    let model = &desktop.model;
    let Some(context) = model
        .sidebar
        .menu
        .as_ref()
        .filter(|context| context.target == target && model.connected())
    else {
        return;
    };
    let key = target.key();
    let id = thread.id;
    let open = context.submenu;
    let project = thread
        .project
        .as_deref()
        .and_then(|path| model.core.workspace().project(path));
    let branch = thread
        .worktree
        .as_ref()
        .and_then(|wt| wt.head.branch())
        .or_else(|| project.and_then(|project| project.head.branch()));

    let new_label = match (branch, project) {
        (Some(branch), _) => format!("New thread on {branch}"),
        (None, Some(project)) => format!("New thread in {}", project.name),
        (None, None) => "New thread".to_owned(),
    };
    let new_project = thread.project.clone();
    let new_branch = branch.map(str::to_owned);
    let settled = shelf == Shelf::Settled;
    let unread = thread.lifecycle.unread;
    let archived = thread.lifecycle.archived;

    let (filter_label, target_filter) = match project {
        Some(project)
            if model.sidebar.project_filter == ProjectFilter::Project(project.path.clone()) =>
        {
            ("Clear project filter".to_owned(), ProjectFilter::All)
        }
        Some(project) => (
            format!("Filter by {}", project.name),
            ProjectFilter::Project(project.path.clone()),
        ),
        None if model.sidebar.project_filter == ProjectFilter::NoProject => {
            ("Clear project filter".to_owned(), ProjectFilter::All)
        }
        None => ("Filter by No project".to_owned(), ProjectFilter::NoProject),
    };

    let mut entries = vec![
        MenuEntry::item(
            MenuItem::new(new_label)
                .on_select_tx(move |desktop: &mut Desktop, tx| {
                    desktop.sidebar_new_thread_in(new_project.as_deref(), new_branch.clone(), tx);
                })
                .icon(&ui::COMPOSE)
                .disabled(model.selection.new_thread().is_some()),
        ),
        MenuEntry::item(if settled {
            triage("Reopen thread", id, TriageAction::Reopen, None).icon(&ui::ROTATE_CCW)
        } else {
            triage(
                "Settle thread",
                id,
                TriageAction::Settle,
                Some("Thread settled"),
            )
            .icon(&ui::CIRCLE_CHECK)
            .disabled(shelf == Shelf::Working)
        }),
        MenuEntry::Separator,
        MenuEntry::item(
            MenuItem::new("Rename thread")
                .icon(&ui::PENCIL)
                .disabled(shelf == Shelf::Archived)
                .on_select_tx(move |desktop: &mut Desktop, tx| {
                    if !desktop.widgets.sidebar_pane.is_open() {
                        desktop.sidebar_toggle_pane(tx);
                    }
                    desktop.sidebar_start_inline_rename(id, tx);
                }),
        ),
        MenuEntry::item(
            MenuItem::new("Regenerate title")
                .on_select_tx(move |desktop: &mut Desktop, tx| {
                    desktop.sidebar_retitle_thread(id, tx);
                })
                .icon(&ui::REFRESH_CW),
        ),
        MenuEntry::item(if unread {
            triage("Mark read", id, TriageAction::MarkRead, None).icon(&ui::MAIL_OPEN)
        } else {
            triage("Mark unread", id, TriageAction::MarkUnread, None).icon(&ui::MAIL)
        }),
        MenuEntry::item(
            MenuItem::new(filter_label)
                .icon(&ui::LIST_FILTER)
                .on_select_tx(move |desktop: &mut Desktop, tx| {
                    tx.instant();
                    desktop.sidebar_set_project_filter(target_filter.clone(), tx);
                }),
        ),
        MenuEntry::Separator,
    ];

    if model.core.workspace().has_projects() || thread.project.is_some() {
        let destinations = std::iter::once(destination(thread, None))
            .chain(
                model
                    .core
                    .workspace()
                    .projects()
                    .map(|project| destination(thread, Some(project))),
            )
            .map(MenuEntry::item)
            .collect();
        entries.push(MenuEntry::item(
            submenu(
                "Move to project",
                &ui::FOLDER,
                ContextSubmenu::MoveToProject,
                destinations,
                open,
            )
            .disabled(thread.worktree.is_some()),
        ));
    }

    entries.extend([
        MenuEntry::item(submenu(
            "Copy",
            &ui::COPY,
            ContextSubmenu::Copy,
            copy_entries(thread, branch),
            open,
        )),
        MenuEntry::Separator,
        MenuEntry::item(
            if archived {
                triage("Unarchive thread", id, TriageAction::Unarchive, None)
            } else {
                triage(
                    "Archive thread",
                    id,
                    TriageAction::Archive,
                    Some("Thread archived"),
                )
            }
            .icon(&ui::ARCHIVE),
        ),
        MenuEntry::item(
            MenuItem::new("Delete")
                .on_select_tx(move |desktop: &mut Desktop, tx| {
                    desktop.sidebar_open_delete_thread(id, tx);
                })
                .icon(&ui::TRASH)
                .danger(true),
        ),
    ]);
    if let Some(worktree) = &thread.worktree {
        let shared = shares_worktree(model, id, &worktree.path);
        let mut item = MenuItem::new("Delete with worktree")
            .on_select_tx(move |desktop: &mut Desktop, tx| {
                desktop.sidebar_open_edit(SidebarEdit::DeleteWithWorktree(id), Some(tx));
            })
            .icon(&ui::TRASH)
            .danger(true)
            .disabled(shared);
        if shared {
            item = item.description("Another thread uses this worktree");
        }
        entries.push(MenuEntry::item(item));
    }

    let close = |desktop: &mut Desktop| desktop.sidebar_close_row_menu();
    let (x, y) = context.point;
    let mut menu = Menu::new(format!("{key}-context"))
        .label("Thread actions")
        .open(true)
        .at(x, y)
        .min_width(root_menu_width(window_width))
        .on_close(close);
    for entry in entries {
        menu = match entry {
            MenuEntry::Item(item) => menu.item(*item),
            MenuEntry::Separator => menu.separator(),
            MenuEntry::Label(label) => menu.group_label(label),
            MenuEntry::Custom(row) => menu.custom(row),
        };
    }
    let anchor = menu.build(&theme.overlay, layer);
    layer.push(anchor.absolute(x, y).size(0.0, 0.0));
}

/// Whether a thread other than `thread` runs in the worktree at `path`.
///
/// Paths compare as [`std::path::Path`]s, so `/w/a/` and `/w//a` match `/w/a`.
/// Offering "Delete with worktree" there led through the confirmation dialog
/// to a server rejection (the worktree is still in use) instead of saying so
/// up front.
fn shares_worktree(model: &crate::state::Model, thread: ThreadId, path: &str) -> bool {
    let path = std::path::Path::new(path);
    model.core.workspace().threads().any(|other| {
        other.id != thread
            && other
                .worktree
                .as_ref()
                .is_some_and(|worktree| std::path::Path::new(&worktree.path) == path)
    })
}

/// Leaves room for a submenu on narrow windows even when the root is centered.
fn root_menu_width(viewport_width: f32) -> f32 {
    CONTEXT_MENU_WIDTH.min((viewport_width - S16).max(0.0) * 0.6)
}

fn copy_entries(thread: &ThreadSummary, branch: Option<&str>) -> Vec<MenuEntry> {
    [
        ("Copy thread ID", "Thread ID", Some(thread.id.to_string())),
        ("Copy branch name", "Branch name", branch.map(str::to_owned)),
        (
            "Copy worktree path",
            "Worktree path",
            thread.worktree.as_ref().map(|wt| wt.path.clone()),
        ),
    ]
    .into_iter()
    .filter_map(|(label, what, value)| {
        let value = value?;
        Some(MenuEntry::item(MenuItem::new(label).on_select_tx(
            move |desktop: &mut Desktop, tx| desktop.sidebar_copy_text(what, value.clone(), tx),
        )))
    })
    .collect()
}

fn destination(thread: &ThreadSummary, project: Option<&Project>) -> MenuItem {
    let id = thread.id;
    let current = thread.project.as_deref() == project.map(|project| project.path.as_str());
    let project_id = project.map(|project| project.path.clone());
    MenuItem::new(project.map_or("No project", |project| project.name.as_str()))
        .on_select_tx(move |desktop: &mut Desktop, tx| {
            desktop.sidebar_move_thread_to_project(id, project_id.clone(), tx);
        })
        .checked(current)
        .disabled(current)
}
