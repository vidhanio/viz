//! Pure transitions for the unified triage sidebar: shelves, project filter
//! combobox, hover cards, inline rename, and routing into
//! [`super::sidebar_triage`].

use viz_client::protocol::{DraftId, ThreadId, TriageAction, WorktreeTarget};

pub(super) use super::sidebar_triage::open_edit;
use super::{
    NavKey,
    selection::{prepare_draft, select_thread},
    sidebar_triage::{
        apply_triage, commit_inline_rename, handle_filter_key, start_filtered_draft,
        start_inline_rename, submit_edit,
    },
};
use crate::{
    effects::{EditSync, EditTarget, Effect, ServerEffect, ThreadChange},
    model::{
        ContextMenu, ContextMenuTarget, ContextSubmenu, Model, NewThread, ProjectFilter,
        SETTLED_PAGE_SIZE, SidebarEdit, SnoozePreset, UndoTriage, nth_visible_thread,
    },
};

/// Scroll list key of the project filter combobox.
pub const PROJECT_FILTER_LIST: &str = "project-filter-list";
/// Element key of the project filter combobox search input.
pub const PROJECT_FILTER_INPUT: &str = "project-filter-input";
/// Element key of the inline thread title rename input.
pub const INLINE_RENAME_INPUT: &str = "sidebar-inline-rename";

/// Messages emitted by the sidebar view, overlays, and
/// shortcuts.
#[derive(Debug)]
pub enum SidebarMsg {
    /// Start a new draft thread seeded from the active project filter or
    /// current thread's project.
    NewThread,
    /// Start a new draft thread seeded with an explicit project and optional
    /// branch.
    NewThreadIn {
        /// Target project path, or `None` for No project.
        project: Option<String>,
        /// Optional branch name to base a new worktree on when non-default.
        branch: Option<String>,
    },
    /// Reopen a waiting unlaunched thread's draft.
    OpenDraft(DraftId),
    /// Discard an unlaunched thread's draft, open or waiting.
    DiscardDraft(DraftId),
    /// Open or close the Project Filter Combobox.
    ToggleProjectFilter,
    /// Close the Project Filter Combobox.
    CloseProjectFilter,
    /// Project filter search text edited.
    ProjectFilterQueryChanged(String),
    /// The pointer highlighted Project Filter Combobox option `index`.
    ProjectFilterHover(usize),
    /// Keyboard navigation key inside the Project Filter Combobox.
    ProjectFilterKey {
        /// Navigation key.
        key: NavKey,
        /// Current timestamp in Unix ms for counting threads.
        now: i64,
    },
    /// Apply a project filter (`All`, one project path, or `NoProject`).
    SetProjectFilter(ProjectFilter),
    /// Toggle a collapsible triage shelf (`working`, `snoozed`, `settled`).
    ToggleShelf(&'static str),
    /// Reveal the next page of settled threads in the Settled drawer.
    LoadMoreSettled,
    /// Track the thread row currently under the pointer so hover quick actions
    /// swap in without reserving horizontal space on unhovered rows.
    HoverRow(Option<ThreadId>),
    /// Show or hide the delayed right-anchored hover preview card.
    HoverCard(Option<ThreadId>),
    /// Open or close the hover quick-action snooze preset popover for `thread`.
    ToggleSnoozePopover(ThreadId),
    /// Close any open snooze preset popover.
    CloseSnoozePopover,
    /// Open or close the footer environment switcher menu.
    ToggleEnvMenu,
    /// Close the footer environment switcher menu.
    CloseEnvMenu,
    /// Open or close the footer workspace/shortcuts info popover.
    ToggleInfoMenu,
    /// Close the footer workspace/shortcuts info popover.
    CloseInfoMenu,
    /// Open the thread context menu at pointer coordinates `(x, y)`.
    OpenRowMenuAt {
        /// Which thread surface opened the menu.
        target: ContextMenuTarget,
        /// Horizontal pointer coordinate.
        x: f32,
        /// Vertical pointer coordinate.
        y: f32,
    },
    /// Close any open row context menu.
    CloseRowMenu,
    /// Expand or collapse a submenu inside the open thread context menu.
    SetSubmenu(ContextSubmenu, bool),
    /// Apply a lifecycle triage action optimistically with optional 5s undo
    /// toast.
    Triage {
        /// Target thread id.
        thread: ThreadId,
        /// Protocol triage action.
        action: TriageAction,
        /// When `Some`, emits a 5-second bottom undo toast with this title.
        undo_title: Option<&'static str>,
        /// Current wall-clock timestamp in Unix ms.
        now: i64,
    },
    /// Restore a prior lifecycle from a triage undo toast.
    UndoTriage(UndoTriage),
    /// Snooze `thread` using one of the standard presets.
    SnoozePreset {
        /// Target thread id.
        thread: ThreadId,
        /// Chosen preset.
        preset: SnoozePreset,
        /// Current wall-clock timestamp in Unix ms.
        now: i64,
    },
    /// Regenerate `thread`'s title from the harness or conversation.
    RetitleThread(ThreadId),
    /// Fork `thread` from its head and select the forked copy.
    ForkThread(ThreadId),
    /// Copy `value` to the clipboard and surface a short confirmation toast.
    CopyText {
        /// Human-readable label of what was copied.
        label: &'static str,
        /// Plain text copied to the clipboard.
        value: String,
    },
    /// Reassign a thread to another project or detach it.
    MoveThreadToProject {
        /// Target thread id.
        thread: ThreadId,
        /// Destination project path, or `None` for No project.
        project: Option<String>,
    },
    /// Begin inline title editing inside Row 2 of `thread`'s card.
    StartInlineRename(ThreadId),
    /// Inline rename field text changed.
    InlineRenameChanged(String),
    /// Commit the active inline title edit.
    CommitInlineRename,
    /// Cancel the active inline title edit.
    CancelInlineRename,
    /// Open a delete confirmation dialog.
    OpenEdit(SidebarEdit),
    /// Dismiss the active sidebar modal dialog.
    CloseEdit,
    /// Submit the active sidebar modal dialog.
    SubmitEdit,
    /// Open the Add Project palette.
    OpenAddProject,
    /// Open delete confirmation for `thread` if present.
    OpenDeleteThread(ThreadId),
    /// Toggle sidebar open/closed (`Cmd/Ctrl+B`).
    TogglePane,
    /// Jump to the `index`-th (`0`-based) visible thread (`Cmd/Ctrl+1..9`).
    JumpToIndex {
        /// Zero-based position across visible primary shelves.
        index: usize,
        /// Current timestamp in Unix ms.
        now: i64,
    },
    /// Dismiss transient popovers or inline rename on Escape.
    DismissTransient,
}

#[expect(
    clippy::too_many_lines,
    reason = "single exhaustive reducer over sidebar messages"
)]
pub(super) fn update(model: &mut Model, msg: SidebarMsg) -> Vec<Effect> {
    let mut effects = Vec::new();
    match msg {
        SidebarMsg::NewThread => start_filtered_draft(model, &mut effects),
        SidebarMsg::NewThreadIn { project, branch } => {
            model.sidebar.menu = None;
            let resolved = project
                .as_deref()
                .and_then(|path| model.cache().project(path))
                .cloned();
            let mut draft = NewThread::new(resolved.as_ref());
            if let (Some(project), Some(branch)) = (&resolved, branch)
                && project.git
                && project.branch.as_deref() != Some(branch.as_str())
            {
                draft.worktree = Some(WorktreeTarget::New {
                    base: Some(branch),
                    branch: None,
                });
            }
            prepare_draft(model, draft, &mut effects);
        }
        SidebarMsg::OpenDraft(draft) => super::drafts::open(model, draft, &mut effects),
        SidebarMsg::DiscardDraft(draft) => super::drafts::discard(model, draft, &mut effects),
        SidebarMsg::ToggleProjectFilter => {
            if model.sidebar.filter_open {
                close_project_filter(model, &mut effects);
            } else {
                model.sidebar.dismiss_overlays();
                model.sidebar.filter_open = true;
                effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::ProjectFilter)));
                effects.push(Effect::Focus {
                    key: PROJECT_FILTER_INPUT,
                    select_all: false,
                    when_shown: true,
                });
            }
        }
        SidebarMsg::CloseProjectFilter => close_project_filter(model, &mut effects),
        SidebarMsg::ProjectFilterQueryChanged(query) => {
            model.sidebar.filter_query = query;
            model.sidebar.filter_active = 0;
        }
        SidebarMsg::ProjectFilterHover(index) => model.sidebar.filter_active = index,
        SidebarMsg::ProjectFilterKey { key, now } => {
            handle_filter_key(model, key, now, &mut effects);
        }
        SidebarMsg::SetProjectFilter(filter) => {
            model.sidebar.project_filter = filter;
            model.sidebar.menu = None;
            close_project_filter(model, &mut effects);
        }
        SidebarMsg::ToggleShelf(key) => {
            if !model.sidebar.collapsed_shelves.remove(key) {
                model.sidebar.collapsed_shelves.insert(key.to_owned());
            }
            effects.push(Effect::SavePrefs(model.to_prefs()));
        }
        SidebarMsg::LoadMoreSettled => {
            model.sidebar.settled_limit = model
                .sidebar
                .settled_limit
                .saturating_add(SETTLED_PAGE_SIZE);
        }
        SidebarMsg::HoverRow(target) => {
            model.sidebar.hovered_thread = target;
        }
        SidebarMsg::HoverCard(target) => {
            model.sidebar.hover_card = target.filter(|_| !model.sidebar.hover_blocked());
        }
        SidebarMsg::ToggleSnoozePopover(thread) => {
            model.sidebar.hover_card = None;
            model.sidebar.menu = None;
            model.sidebar.snooze_popover = if model.sidebar.snooze_popover == Some(thread) {
                None
            } else {
                Some(thread)
            };
        }
        SidebarMsg::CloseSnoozePopover => model.sidebar.snooze_popover = None,
        SidebarMsg::ToggleEnvMenu => {
            let open = !model.sidebar.env_menu;
            model.sidebar.info_menu = false;
            model.sidebar.env_menu = open;
        }
        SidebarMsg::CloseEnvMenu => model.sidebar.env_menu = false,
        SidebarMsg::ToggleInfoMenu => {
            let open = !model.sidebar.info_menu;
            model.sidebar.env_menu = false;
            model.sidebar.info_menu = open;
        }
        SidebarMsg::CloseInfoMenu => model.sidebar.info_menu = false,
        SidebarMsg::OpenRowMenuAt { target, x, y } => {
            if model.connected() {
                model.sidebar.hover_card = None;
                model.sidebar.snooze_popover = None;
                model.sidebar.menu = Some(ContextMenu::at(target, x, y));
            }
        }
        SidebarMsg::CloseRowMenu => model.sidebar.menu = None,
        SidebarMsg::SetSubmenu(sub, open) => {
            if let Some(menu) = &mut model.sidebar.menu {
                if open {
                    menu.submenu = Some(sub);
                } else if menu.submenu == Some(sub) {
                    menu.submenu = None;
                }
            }
        }
        SidebarMsg::Triage {
            thread,
            action,
            undo_title,
            now,
        } => apply_triage(model, thread, action, undo_title, now, &mut effects),
        SidebarMsg::UndoTriage(undo) => {
            if model.connected() {
                super::selection::apply_thread_change(
                    model,
                    undo.thread,
                    ThreadChange::Triage(TriageAction::Restore {
                        lifecycle: undo.prior,
                    }),
                    &mut effects,
                );
            }
        }
        SidebarMsg::SnoozePreset {
            thread,
            preset,
            now,
        } => apply_triage(
            model,
            thread,
            TriageAction::Snooze {
                until: preset.until_ms(now),
            },
            Some("Thread snoozed"),
            now,
            &mut effects,
        ),
        SidebarMsg::RetitleThread(thread) => {
            model.sidebar.menu = None;
            if model.connected() {
                effects.push(Effect::Server(ServerEffect::Retitle(thread)));
            }
        }
        SidebarMsg::ForkThread(thread) => {
            model.sidebar.menu = None;
            if model.connected() {
                super::timeline::fork(
                    model,
                    viz_client::protocol::ForkThread {
                        thread,
                        point: viz_client::protocol::ForkPoint::Head,
                        worktree: None,
                        harness: None,
                        title: None,
                        request_id: None,
                    },
                    false,
                    &mut effects,
                );
            }
        }
        SidebarMsg::CopyText { label, value } => {
            model.sidebar.menu = None;
            effects.push(Effect::CopyText(value));
            effects.push(Effect::Toast {
                title: format!("{label} copied"),
                detail: None,
                tone: crate::ui::Tone::Neutral,
            });
        }
        SidebarMsg::MoveThreadToProject { thread, project } => {
            model.sidebar.menu = None;
            super::selection::apply_thread_change(
                model,
                thread,
                ThreadChange::Project(project),
                &mut effects,
            );
        }
        SidebarMsg::StartInlineRename(thread) => start_inline_rename(model, thread, &mut effects),
        SidebarMsg::InlineRenameChanged(value) => {
            if let Some(rename) = &mut model.sidebar.inline_rename {
                rename.value = value;
            }
        }
        SidebarMsg::CommitInlineRename => commit_inline_rename(model, &mut effects),
        SidebarMsg::CancelInlineRename => {
            model.sidebar.inline_rename = None;
            model.sidebar.hovered_thread = None;
        }
        SidebarMsg::OpenEdit(edit) => open_edit(model, edit),
        SidebarMsg::CloseEdit => model.sidebar.edit = None,
        SidebarMsg::SubmitEdit => submit_edit(model, &mut effects),
        SidebarMsg::OpenAddProject => effects.extend(super::palette::update(
            model,
            super::PaletteMsg::OpenProject(crate::model::projects::ProjectView::Sources),
        )),
        SidebarMsg::OpenDeleteThread(id) => {
            if model.summary(id).is_some() {
                open_edit(model, SidebarEdit::DeleteThread(id));
            }
        }
        SidebarMsg::TogglePane => {
            model.panels.sidebar.open = !model.panels.sidebar.open;
            if !model.panels.sidebar.open {
                model.sidebar.dismiss_overlays();
            }
            effects.push(Effect::SyncSidebarPane {
                open: Some(model.panels.sidebar.open),
                width: None,
            });
            effects.push(Effect::SavePrefs(model.to_prefs()));
        }
        SidebarMsg::JumpToIndex { index, now } => {
            if let Some(id) = nth_visible_thread(model, index, now) {
                select_thread(model, id, &mut effects);
            }
        }
        SidebarMsg::DismissTransient => {
            model.sidebar.inline_rename = None;
            model.sidebar.hover_card = None;
            model.sidebar.snooze_popover = None;
            model.sidebar.info_menu = false;
            if model.sidebar.filter_open {
                close_project_filter(model, &mut effects);
            }
        }
    }
    effects
}

pub(super) fn close_project_filter(model: &mut Model, effects: &mut Vec<Effect>) {
    model.sidebar.filter_open = false;
    model.sidebar.filter_query.clear();
    model.sidebar.filter_active = 0;
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::ProjectFilter)));
}
