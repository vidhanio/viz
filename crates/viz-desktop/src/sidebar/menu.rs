//! Thread context menu (used from both sidebar cards and the top chat title)
//! on `rune_kit::Menu`, with nested submenus (Snooze,
//! Auto-settle behavior, Move to project, Copy).

use rune::{El, Icon};
use rune_kit::{Menu, MenuEntry, MenuItem};
use viz_client::protocol::{AutoSettle, Project, Shelf, ThreadId, ThreadSummary, TriageAction};

use crate::{
    app::Desktop,
    model::{ContextMenuTarget, ContextSubmenu, ProjectFilter, SidebarEdit, SnoozePreset},
    theme::{S16, Theme},
    ui,
    update::{Msg, SidebarMsg},
};

/// Preferred width of the primary thread context menu (points).
const CONTEXT_MENU_WIDTH: f32 = 208.0;

/// A row that applies `action` to `thread`, offering undo as `undo_title`.
fn triage(
    label: &str,
    thread: ThreadId,
    action: TriageAction,
    undo_title: Option<&'static str>,
    now: i64,
) -> MenuItem {
    MenuItem::new(label).on_select_tx(move |s: &mut Desktop, tx| {
        s.dispatch(
            Msg::Sidebar(SidebarMsg::Triage {
                thread,
                action: action.clone(),
                undo_title,
                now,
            }),
            tx,
        );
    })
}

/// A row that dispatches `msg` when chosen.
fn action(label: impl Into<String>, msg: impl Fn() -> SidebarMsg + 'static) -> MenuItem {
    MenuItem::new(label)
        .on_select_tx(move |s: &mut Desktop, tx| s.dispatch(Msg::Sidebar(msg()), tx))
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
        .on_submenu(move |s: &mut Desktop, open| {
            s.dispatch_local(Msg::Sidebar(SidebarMsg::SetSubmenu(kind, open)));
        })
}

/// Mounts the thread context menu into `layer` when open for `key`.
#[expect(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    reason = "single exhaustive thread context menu definition"
)]
pub(super) fn thread_context_menu(
    s: &Desktop,
    thread: &ThreadSummary,
    target: ContextMenuTarget,
    shelf: Shelf,
    now: i64,
    t: &Theme,
    layer: &mut Vec<El>,
) {
    let m = &s.model;
    let Some(context) = m
        .sidebar
        .menu
        .as_ref()
        .filter(|context| context.target == target && m.connected())
    else {
        return;
    };
    let key = target.key();
    let id = thread.id;
    let open = context.submenu;
    let project = thread
        .project
        .as_deref()
        .and_then(|path| m.cache().project(path));
    let branch = thread
        .worktree
        .as_ref()
        .and_then(|wt| wt.branch.as_deref())
        .or_else(|| project.and_then(|p| p.branch.as_deref()));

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
            if m.sidebar.project_filter == ProjectFilter::Project(project.path.clone()) =>
        {
            ("Clear project filter".to_owned(), ProjectFilter::All)
        }
        Some(project) => (
            format!("Filter by {}", project.name),
            ProjectFilter::Project(project.path.clone()),
        ),
        None if m.sidebar.project_filter == ProjectFilter::NoProject => {
            ("Clear project filter".to_owned(), ProjectFilter::All)
        }
        None => ("Filter by No project".to_owned(), ProjectFilter::NoProject),
    };

    let mut entries = vec![
        MenuEntry::item(
            action(new_label, move || SidebarMsg::NewThreadIn {
                project: new_project.clone(),
                branch: new_branch.clone(),
            })
            .icon(&ui::COMPOSE)
            .disabled(m.selection.new_thread().is_some()),
        ),
        MenuEntry::item(if settled {
            triage("Reopen thread", id, TriageAction::Reopen, None, now).icon(&ui::ROTATE_CCW)
        } else {
            triage(
                "Settle thread",
                id,
                TriageAction::Settle,
                Some("Thread settled"),
                now,
            )
            .icon(&ui::CIRCLE_CHECK)
            .disabled(shelf == Shelf::Working)
        }),
        MenuEntry::item(
            submenu(
                "Snooze",
                &ui::CLOCK,
                ContextSubmenu::Snooze,
                snooze_entries(id, shelf == Shelf::Snoozed, now),
                open,
            )
            .disabled(crate::model::sidebar::awaits_answer(thread)),
        ),
        MenuEntry::Separator,
        MenuEntry::item(
            MenuItem::new("Rename thread")
                .icon(&ui::PENCIL)
                .disabled(shelf == Shelf::Archived)
                .on_select_tx(move |s: &mut Desktop, tx| {
                    if !s.widgets.sidebar_pane.is_open() {
                        s.dispatch(Msg::Sidebar(SidebarMsg::TogglePane), tx);
                    }
                    s.dispatch(Msg::Sidebar(SidebarMsg::StartInlineRename(id)), tx);
                }),
        ),
        MenuEntry::item(
            action("Regenerate title", move || SidebarMsg::RetitleThread(id)).icon(&ui::REFRESH_CW),
        ),
        MenuEntry::item(if unread {
            triage("Mark read", id, TriageAction::MarkRead, None, now).icon(&ui::MAIL_OPEN)
        } else {
            triage("Mark unread", id, TriageAction::MarkUnread, None, now).icon(&ui::MAIL)
        }),
        MenuEntry::item(
            MenuItem::new(filter_label)
                .icon(&ui::LIST_FILTER)
                .on_select_tx(move |s: &mut Desktop, tx| {
                    tx.instant();
                    s.dispatch(
                        Msg::Sidebar(SidebarMsg::SetProjectFilter(target_filter.clone())),
                        tx,
                    );
                }),
        ),
        MenuEntry::item(submenu(
            "Auto-settle behavior",
            &ui::TIMER,
            ContextSubmenu::AutoSettle,
            auto_settle_entries(id, thread.lifecycle.auto_settle, now),
            open,
        )),
        MenuEntry::item(
            action("Fork thread", move || SidebarMsg::ForkThread(id)).icon(&ui::GIT_FORK),
        ),
        MenuEntry::Separator,
    ];

    if m.cache().has_projects() || thread.project.is_some() {
        let destinations = std::iter::once(destination(thread, None))
            .chain(
                m.cache()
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
                triage("Unarchive thread", id, TriageAction::Unarchive, None, now)
            } else {
                triage(
                    "Archive thread",
                    id,
                    TriageAction::Archive,
                    Some("Thread archived"),
                    now,
                )
            }
            .icon(&ui::ARCHIVE),
        ),
        MenuEntry::item(
            action("Delete", move || SidebarMsg::OpenDeleteThread(id))
                .icon(&ui::TRASH)
                .danger(true),
        ),
    ]);
    if let Some(worktree) = &thread.worktree {
        let shared = shares_worktree(m, id, &worktree.path);
        let mut item = action("Delete with worktree", move || {
            SidebarMsg::OpenEdit(SidebarEdit::DeleteWithWorktree(id))
        })
        .icon(&ui::TRASH)
        .danger(true)
        .disabled(shared);
        if shared {
            item = item.description("Another thread uses this worktree");
        }
        entries.push(MenuEntry::item(item));
    }

    let close = |s: &mut Desktop| s.dispatch_local(Msg::Sidebar(SidebarMsg::CloseRowMenu));
    let (x, y) = context.point;
    let mut menu = Menu::new(format!("{key}-context"))
        .label("Thread actions")
        .open(true)
        .at(x, y)
        .min_width(root_menu_width(m.panels.viewport()[0]))
        .on_close(close);
    for entry in entries {
        menu = match entry {
            MenuEntry::Item(item) => menu.item(*item),
            MenuEntry::Separator => menu.separator(),
            MenuEntry::Label(label) => menu.group_label(label),
        };
    }
    let anchor = menu.build(&t.overlay, layer);
    layer.push(anchor.absolute(x, y).size(0.0, 0.0));
}

/// Whether a thread other than `thread` runs in the worktree at `path`.
///
/// Paths compare as [`std::path::Path`]s, so `/w/a/` and `/w//a` match `/w/a`.
/// Offering "Delete with worktree" there led through the confirmation dialog
/// to a server rejection (the worktree is still in use) instead of saying so
/// up front.
fn shares_worktree(m: &crate::model::Model, thread: ThreadId, path: &str) -> bool {
    let path = std::path::Path::new(path);
    m.cache().threads().any(|other| {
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

fn snooze_entries(thread: ThreadId, snoozed: bool, now: i64) -> Vec<MenuEntry> {
    let mut entries: Vec<MenuEntry> = SnoozePreset::ALL
        .into_iter()
        .map(|preset| {
            MenuEntry::item(action(preset.label(), move || SidebarMsg::SnoozePreset {
                thread,
                preset,
                now: crate::model::time::now_ms(),
            }))
        })
        .collect();
    if snoozed {
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::item(triage(
            "Unsnooze",
            thread,
            TriageAction::Wake,
            None,
            now,
        )));
    }
    entries
}

fn auto_settle_entries(thread: ThreadId, current: AutoSettle, now: i64) -> Vec<MenuEntry> {
    [
        ("Default", AutoSettle::Follow),
        ("Never auto-settle", AutoSettle::Never),
    ]
    .into_iter()
    .map(|(label, mode)| {
        MenuEntry::item(
            triage(label, thread, TriageAction::AutoSettle { mode }, None, now)
                .checked(current == mode),
        )
    })
    .collect()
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
        Some(MenuEntry::item(action(label, move || {
            SidebarMsg::CopyText {
                label: what,
                value: value.clone(),
            }
        })))
    })
    .collect()
}

fn destination(thread: &ThreadSummary, project: Option<&Project>) -> MenuItem {
    let id = thread.id;
    let current = thread.project.as_deref() == project.map(|project| project.path.as_str());
    let project_id = project.map(|project| project.path.clone());
    action(
        project.map_or("No project", |project| project.name.as_str()),
        move || SidebarMsg::MoveThreadToProject {
            thread: id,
            project: project_id.clone(),
        },
    )
    .checked(current)
    .disabled(current)
}
