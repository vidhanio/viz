//! Direct sidebar actions: shelves, project filter combobox, hover cards,
//! context menus, inline rename, triage with undo toasts, and thread deletion.

use rune::Tx;
use viz_client::{
    core::{Msg, directory::Request},
    protocol::{DeleteThread, Patch, ThreadId, TriageAction, UpdateThread, WorktreeTarget},
    triage::{Shelf, ThreadTriage as _},
};

use crate::{
    app::Desktop,
    state::{
        ContextMenu, ContextMenuTarget, ContextSubmenu, FooterMenu, InlineRename, NewThread,
        ProjectFilter, SETTLED_PAGE_SIZE, SidebarEdit, UndoTriage, project_filter_options,
        step_index, thread_title,
    },
    ui::NavKey,
};

/// Scroll list key of the project filter combobox.
pub const PROJECT_FILTER_LIST: &str = "project-filter-list";
/// Element key of the project filter combobox search input.
pub const PROJECT_FILTER_INPUT: &str = "project-filter-input";
/// Element key of the inline thread title rename input.
pub const INLINE_RENAME_INPUT: &str = "sidebar-inline-rename";

/// Auto-dismiss timeout for triage undo toasts (seconds).
const UNDO_TOAST_SECS: f64 = 5.0;

impl Desktop {
    /// Starts a new draft thread seeded from the active project filter or
    /// current thread's project, else placed where the desktop started.
    pub fn sidebar_new_thread(&mut self, tx: &mut Tx) {
        let draft = match &self.model.sidebar.project_filter {
            ProjectFilter::Project(owner, path) => {
                NewThread::new(self.model.core.replica(owner).project(path))
            }
            ProjectFilter::NoProject(_) => NewThread::new(None),
            ProjectFilter::All => self.model.project().map_or_else(
                || self.model.draft_here(),
                |project| NewThread::new(Some(project)),
            ),
        };
        self.prepare_draft(draft, Some(tx));
    }

    /// Starts a new draft thread seeded with an explicit project and optional
    /// base branch.
    pub fn sidebar_new_thread_in(
        &mut self,
        project: Option<&str>,
        branch: Option<String>,
        tx: &mut Tx,
    ) {
        self.model.sidebar.menu = None;
        let resolved = project
            .and_then(|path| self.model.core.workspace().project(path))
            .cloned();
        let mut draft = NewThread::new(resolved.as_ref());
        if let (Some(project), Some(branch)) = (&resolved, branch)
            && project.head.is_git()
            && project.head.branch() != Some(branch.as_str())
        {
            draft.launch.worktree = Some(WorktreeTarget::New {
                base: Some(branch),
                branch: None,
            });
        }
        self.prepare_draft(draft, Some(tx));
    }

    pub fn sidebar_toggle_project_filter(&mut self, tx: &mut Tx) {
        if self.model.sidebar.filter_open {
            self.sidebar_close_project_filter(Some(tx));
        } else {
            self.model.sidebar.dismiss_overlays();
            self.model.sidebar.filter_open = true;
            self.widgets.project_filter_query.clear();
            tx.focus_when_shown(PROJECT_FILTER_INPUT, false);
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn sidebar_close_project_filter(&mut self, tx: Option<&mut Tx>) {
        self.model.sidebar.filter_open = false;
        self.model.sidebar.filter_query.clear();
        self.model.sidebar.filter_active = 0;
        self.widgets.project_filter_query.clear();
        self.finish_mutation(tx, true);
    }

    pub fn sidebar_project_filter_query(&mut self, query: String, tx: &mut Tx) {
        self.model.sidebar.filter_query = query;
        self.model.sidebar.filter_active = 0;
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_project_filter_hover(&mut self, index: usize) {
        self.model.sidebar.filter_active = index;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_project_filter_key(&mut self, key: NavKey, tx: &mut Tx) {
        let options = project_filter_options(&self.model);
        match key {
            NavKey::Escape => self.sidebar_close_project_filter(Some(tx)),
            NavKey::Down | NavKey::Up => {
                let current = Some(self.model.sidebar.filter_active);
                if let Some(next) = step_index(current, options.len(), key == NavKey::Down) {
                    self.model.sidebar.filter_active = next;
                    self.finish_mutation(Some(tx), true);
                }
            }
            NavKey::Enter => {
                let idx = self
                    .model
                    .sidebar
                    .filter_active
                    .min(options.len().saturating_sub(1));
                if let Some(chosen) = options.get(idx) {
                    self.model.sidebar.project_filter = chosen.filter.clone();
                    self.sidebar_close_project_filter(Some(tx));
                    self.sync_sidebar_outline();
                }
            }
            NavKey::Left | NavKey::Right | NavKey::Tab => {}
        }
    }

    pub fn sidebar_set_project_filter(&mut self, filter: ProjectFilter, tx: &mut Tx) {
        self.model.sidebar.project_filter = filter;
        self.model.sidebar.menu = None;
        self.model.sidebar.filter_open = false;
        self.model.sidebar.filter_query.clear();
        self.model.sidebar.filter_active = 0;
        self.widgets.project_filter_query.clear();
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_toggle_shelf(&mut self, key: &'static str, tx: &mut Tx) {
        if !self.model.sidebar.collapsed_shelves.remove(key) {
            self.model.sidebar.collapsed_shelves.insert(key.to_owned());
        }
        self.save_prefs();
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_load_more_settled(&mut self) {
        self.model.sidebar.settled_limit = self
            .model
            .sidebar
            .settled_limit
            .saturating_add(SETTLED_PAGE_SIZE);
        self.finish_mutation(None, false);
    }

    pub fn sidebar_hover_card(&mut self, target: Option<ThreadId>, tx: Option<&mut Tx>) {
        self.model.sidebar.hover_card = target.filter(|_| !self.model.sidebar.hover_blocked());
        self.finish_mutation(tx, true);
    }

    /// Opens `menu`, or closes it when it is already open.
    pub fn sidebar_toggle_footer_menu(&mut self, menu: FooterMenu, tx: Option<&mut Tx>) {
        let footer_menu = &mut self.model.sidebar.footer_menu;
        *footer_menu = (*footer_menu != Some(menu)).then_some(menu);
        if *footer_menu == Some(FooterMenu::Environments) {
            self.spawn_rpc(
                |live| async move { live.environments().await },
                |desktop, tx, result| match result {
                    Ok(roster) => desktop.model.core.refresh_environments(roster),
                    Err(error) => desktop.show_toast(
                        tx,
                        "Couldn’t list environments",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Warning,
                    ),
                },
            );
        }
        self.finish_mutation(tx, true);
    }

    pub fn sidebar_close_footer_menu(&mut self) {
        self.model.sidebar.footer_menu = None;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_open_row_menu_at(&mut self, target: ContextMenuTarget, x: f32, y: f32) {
        if self.model.connected() {
            self.model.sidebar.hover_card = None;
            self.model.sidebar.menu = Some(ContextMenu::at(target, x, y));
            self.finish_mutation(None, true);
        }
    }

    pub fn sidebar_close_row_menu(&mut self) {
        self.model.sidebar.menu = None;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_set_submenu(&mut self, sub: ContextSubmenu, open: bool) {
        if let Some(menu) = &mut self.model.sidebar.menu {
            if open {
                menu.submenu = Some(sub);
            } else if menu.submenu == Some(sub) {
                menu.submenu = None;
            }
            self.finish_mutation(None, true);
        }
    }

    /// Applies a lifecycle triage action directly over `viz-client`, with
    /// optional 5-second undo toast and next-thread selection on settle.
    pub fn sidebar_triage(
        &mut self,
        thread: ThreadId,
        action: TriageAction,
        undo_title: Option<&'static str>,
        tx: &mut Tx,
    ) {
        self.model.sidebar.menu = None;
        self.model.sidebar.hover_card = None;
        if !self.model.connected() {
            self.finish_mutation(Some(tx), true);
            return;
        }
        let next = (action == TriageAction::Settle && self.model.core.thread() == Some(thread))
            .then(|| {
                self.widgets
                    .sidebar_outline
                    .neighbor_of(&(self.model.core.owner().clone(), thread))
            });
        let on_triage = move |desktop: &mut Self, id, prior, tx: &mut Tx| {
            if let Some(next) = &next
                && desktop.model.core.thread() == Some(id)
            {
                match next
                    .as_ref()
                    .filter(|(owner, id)| desktop.model.core.replica(owner).summary(*id).is_some())
                    .map(|(_, id)| *id)
                {
                    Some(id) => desktop.select_thread(id, Some(tx)),
                    None => desktop.clear_selection(),
                }
            }
            if let Some(title) = undo_title {
                desktop.offer_undo(id, prior, title, tx);
            }
        };
        let msg = Msg::Directory(Request::triage(thread, action));
        for effect in self.model.core.update(msg) {
            if let viz_client::core::Effect::DirectoryJob(
                viz_client::core::directory::DirectoryEffect::Run(job),
            ) = effect
            {
                self.run_directory(job, Some(tx), on_triage.clone());
            } else {
                self.apply_effect(effect, Some(tx));
            }
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_undo_triage(&mut self, undo: UndoTriage, tx: &mut Tx) {
        self.update_core(
            Msg::Directory(Request::triage(
                undo.thread,
                TriageAction::Restore {
                    lifecycle: undo.prior,
                },
            )),
            Some(tx),
        );
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_retitle_thread(&mut self, thread: ThreadId, tx: &mut Tx) {
        self.model.sidebar.menu = None;
        self.update_core(
            Msg::Directory(Request::Update(UpdateThread {
                thread,
                title: Patch::Clear,
                project: Patch::Keep,
            })),
            Some(tx),
        );
        self.finish_mutation(Some(tx), true);
    }

    fn offer_undo(
        &mut self,
        thread: ThreadId,
        prior: viz_client::protocol::Lifecycle,
        title: &str,
        tx: &mut Tx,
    ) {
        let detail = self
            .model
            .summary(thread)
            .map(|summary| thread_title(summary).to_owned());
        self.show_undo_toast(
            tx,
            title.to_owned(),
            detail,
            UndoTriage { thread, prior },
            UNDO_TOAST_SECS,
        );
    }

    pub fn sidebar_copy_text(&mut self, label: &'static str, value: String, tx: &mut Tx) {
        self.model.sidebar.menu = None;
        tx.copy(value);
        self.show_toast(
            tx,
            format!("{label} copied"),
            None,
            crate::ui::Tone::Neutral,
        );
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_move_thread_to_project(
        &mut self,
        thread: ThreadId,
        project: Option<String>,
        tx: &mut Tx,
    ) {
        self.model.sidebar.menu = None;
        self.update_thread_project(thread, project, tx);
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_start_inline_rename(&mut self, thread: ThreadId, tx: &mut Tx) {
        self.model.sidebar.menu = None;
        self.model.sidebar.hover_card = None;
        if !self.model.connected() {
            self.finish_mutation(Some(tx), true);
            return;
        }
        let Some(summary) = self.model.summary(thread).cloned() else {
            self.finish_mutation(Some(tx), true);
            return;
        };
        let current_shelf = summary.shelf();
        if current_shelf == Shelf::Archived {
            self.finish_mutation(Some(tx), true);
            return;
        }
        self.widgets.sidebar_pane.set_open(true);
        if !self.model.sidebar.project_filter.accepts(
            summary.project.as_deref(),
            self.model.core.owner(),
            &self.model.core,
        ) {
            self.model.sidebar.project_filter = ProjectFilter::All;
        }
        match current_shelf {
            Shelf::Working => {
                self.model.sidebar.collapsed_shelves.remove("working");
            }
            Shelf::Settled => {
                self.model.sidebar.collapsed_shelves.remove("settled");
                let total = self.model.core.workspace().threads().count();
                self.model.sidebar.settled_limit = self.model.sidebar.settled_limit.max(total);
            }
            Shelf::Active | Shelf::Archived => {}
        }
        let title = summary.title;
        self.model.sidebar.inline_rename = Some(InlineRename {
            thread,
            value: title.clone(),
        });
        self.widgets.inline_rename.replace_text(&title);
        self.widgets.inline_rename.set_selection(0, title.len());
        tx.focus_when_shown(INLINE_RENAME_INPUT, false);
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_inline_rename_changed(&mut self, value: String, tx: &mut Tx) {
        if let Some(rename) = &mut self.model.sidebar.inline_rename {
            rename.value = value;
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_commit_inline_rename(&mut self, tx: &mut Tx) {
        let Some(rename) = self.model.sidebar.inline_rename.take() else {
            return;
        };
        let trimmed = rename.value.trim().to_owned();
        if !trimmed.is_empty()
            && self.model.connected()
            && self
                .model
                .summary(rename.thread)
                .is_some_and(|summary| summary.title != trimmed)
        {
            self.update_thread_title(rename.thread, trimmed, tx);
        }
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_cancel_inline_rename(&mut self, tx: &mut Tx) {
        self.model.sidebar.inline_rename = None;
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_open_edit(&mut self, edit: SidebarEdit, tx: Option<&mut Tx>) {
        if !self.model.connected() {
            return;
        }
        self.model.sidebar.menu = None;
        self.model.sidebar.hover_card = None;
        self.model.sidebar.edit = Some(edit);
        self.finish_mutation(tx, true);
    }

    pub fn sidebar_close_edit(&mut self) {
        self.model.sidebar.edit = None;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_submit_edit(&mut self, tx: &mut Tx) {
        if !self.model.connected() {
            return;
        }
        let Some(edit) = self.model.sidebar.edit.take() else {
            return;
        };
        let (thread, remove_worktree) = match edit {
            SidebarEdit::DeleteThread(thread) => (thread, false),
            SidebarEdit::DeleteWithWorktree(thread) => (thread, true),
        };
        self.update_core(
            Msg::Directory(Request::Delete(DeleteThread {
                thread,
                remove_worktree,
            })),
            Some(tx),
        );
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_open_delete_thread(&mut self, id: ThreadId, tx: &mut Tx) {
        if self.model.summary(id).is_some() {
            self.sidebar_open_edit(SidebarEdit::DeleteThread(id), Some(tx));
        }
    }

    pub fn sidebar_toggle_pane(&mut self, tx: &mut Tx) {
        self.widgets.sidebar_pane.toggle();
        if !self.widgets.sidebar_pane.is_open() {
            self.model.sidebar.dismiss_overlays();
        }
        self.save_prefs();
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_jump_to_index(&mut self, index: usize, tx: &mut Tx) {
        if let Some((_, id)) = self.widgets.sidebar_outline.nth_primary(index) {
            self.select_thread(*id, Some(tx));
        }
    }
}
