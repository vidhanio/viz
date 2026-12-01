//! Direct sidebar actions: shelves, project filter combobox, hover cards,
//! context menus, inline rename, triage with undo toasts, and thread deletion.

use rune::Tx;
use viz_client::protocol::{
    DeleteThread, ForkPoint, ForkThread, RetitleThread, Shelf, ThreadId, TriageAction,
    TriageThread, WorktreeTarget,
};

use crate::{
    app::Desktop,
    model::{
        ContextMenu, ContextMenuTarget, ContextSubmenu, InlineRename, Model, NewThread,
        ProjectFilter, SETTLED_PAGE_SIZE, SidebarEdit, UndoTriage, nth_visible_thread,
        project_filter_options, step_index, thread_title,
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
    /// current thread's project.
    pub fn sidebar_new_thread(&mut self, tx: &mut Tx) {
        let seeded = match &self.model.sidebar.project_filter {
            ProjectFilter::Project(path) => self.model.cache().project(path).cloned(),
            ProjectFilter::NoProject => None,
            ProjectFilter::All => self.model.project().cloned(),
        };
        let draft = NewThread::new(seeded.as_ref());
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
            .and_then(|path| self.model.cache().project(path))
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

    pub fn sidebar_project_filter_key(&mut self, key: NavKey, now: i64, tx: &mut Tx) {
        let options = project_filter_options(&self.model, now);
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
                    self.model.sidebar.project_filter = chosen.to_filter();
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
        self.save_prefs(self.model.to_prefs());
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

    pub fn sidebar_toggle_env_menu(&mut self) {
        let open = !self.model.sidebar.env_menu;
        self.model.sidebar.info_menu = false;
        self.model.sidebar.env_menu = open;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_close_env_menu(&mut self) {
        self.model.sidebar.env_menu = false;
        self.finish_mutation(None, true);
    }

    pub fn sidebar_toggle_info_menu(&mut self, tx: &mut Tx) {
        let open = !self.model.sidebar.info_menu;
        self.model.sidebar.env_menu = false;
        self.model.sidebar.info_menu = open;
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_close_info_menu(&mut self) {
        self.model.sidebar.info_menu = false;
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
        let settled = matches!(action, TriageAction::Settle);
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&TriageThread { thread, action }).await },
            move |desktop, tx, res| match res {
                Ok(reply) => {
                    if settled && desktop.model.selection.selected() == Some(thread) {
                        if let Some(next) = next_active_after_settle(
                            &desktop.model,
                            thread,
                            desktop.model.clock_ms(),
                        ) {
                            desktop.select_thread(next, Some(tx));
                        } else {
                            desktop.clear_selection();
                        }
                    }
                    if let Some(title) = undo_title {
                        let detail = desktop
                            .model
                            .summary(thread)
                            .map(|summary| thread_title(summary).to_owned());
                        desktop.show_undo_toast(
                            tx,
                            title.to_owned(),
                            detail,
                            UndoTriage {
                                thread,
                                prior: reply.prior,
                            },
                            UNDO_TOAST_SECS,
                        );
                    }
                }
                Err(viz_client::Error::Closed) => {}
                Err(err) => desktop.show_toast(
                    tx,
                    "Request failed",
                    Some(err.to_string()),
                    crate::ui::Tone::Warning,
                ),
            },
        );
        if !sent {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_undo_triage(&mut self, undo: UndoTriage, tx: &mut Tx) {
        if !self.model.connected() {
            return;
        }
        self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
            live.client
                .request(&TriageThread {
                    thread: undo.thread,
                    action: TriageAction::Restore {
                        lifecycle: undo.prior,
                    },
                })
                .await
        });
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_retitle_thread(&mut self, thread: ThreadId, tx: &mut Tx) {
        self.model.sidebar.menu = None;
        if self.model.connected() {
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                live.client.request(&RetitleThread { thread }).await
            });
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn sidebar_fork_thread(&mut self, thread: ThreadId, tx: &mut Tx) {
        self.model.sidebar.menu = None;
        if !self.model.connected() {
            self.finish_mutation(Some(tx), true);
            return;
        }
        let params = ForkThread {
            thread,
            point: ForkPoint::Head,
            worktree: None,
            harness: None,
            title: None,
            request_id: None,
        };
        let ticket = self.model.ticket();
        self.model.selection.fork_request = Some(ticket);
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&params).await },
            move |desktop, tx, res| {
                if desktop.model.selection.fork_request != Some(ticket) {
                    return;
                }
                desktop.model.selection.fork_request = None;
                match res {
                    Ok(forked) => {
                        desktop.select_thread(forked.thread, Some(tx));
                    }
                    Err(viz_client::Error::Closed) => {}
                    Err(err) => desktop.show_toast(
                        tx,
                        "Couldn’t fork thread",
                        Some(err.to_string()),
                        crate::ui::Tone::Danger,
                    ),
                }
            },
        );
        if !sent {
            self.model.selection.fork_request = None;
            self.show_toast(
                tx,
                "Couldn’t fork thread",
                Some("Server disconnected".into()),
                crate::ui::Tone::Danger,
            );
        }
        self.finish_mutation(Some(tx), true);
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
        let current_shelf = summary.shelf;
        if current_shelf == Shelf::Archived {
            self.finish_mutation(Some(tx), true);
            return;
        }
        if !self.model.panels.sidebar.open {
            self.model.panels.sidebar.open = true;
            self.widgets.sidebar_pane.set_open(true);
        }
        let known: std::collections::HashSet<&str> = self
            .model
            .cache()
            .projects()
            .map(|project| project.path.as_str())
            .collect();
        if !self
            .model
            .sidebar
            .project_filter
            .accepts(summary.project.as_deref(), &known)
        {
            self.model.sidebar.project_filter = ProjectFilter::All;
        }
        match current_shelf {
            Shelf::Working => {
                self.model.sidebar.collapsed_shelves.remove("working");
            }
            Shelf::Settled => {
                self.model.sidebar.collapsed_shelves.remove("settled");
                let total = self.model.cache().threads().count();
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
        self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
            live.client
                .request(&DeleteThread {
                    thread,
                    remove_worktree,
                })
                .await
        });
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_open_delete_thread(&mut self, id: ThreadId, tx: &mut Tx) {
        if self.model.summary(id).is_some() {
            self.sidebar_open_edit(SidebarEdit::DeleteThread(id), Some(tx));
        }
    }

    pub fn sidebar_toggle_pane(&mut self, tx: &mut Tx) {
        self.model.panels.sidebar.open = !self.model.panels.sidebar.open;
        if !self.model.panels.sidebar.open {
            self.model.sidebar.dismiss_overlays();
        }
        self.widgets
            .sidebar_pane
            .set_open(self.model.panels.sidebar.open);
        self.save_prefs(self.model.to_prefs());
        self.finish_mutation(Some(tx), false);
    }

    pub fn sidebar_jump_to_index(&mut self, index: usize, now: i64, tx: &mut Tx) {
        if let Some(id) = nth_visible_thread(&self.model, index, now) {
            self.select_thread(id, Some(tx));
        }
    }

    pub fn sidebar_dismiss_transient(&mut self, tx: &mut Tx) {
        self.model.sidebar.inline_rename = None;
        self.model.sidebar.hover_card = None;
        self.model.sidebar.info_menu = false;
        if self.model.sidebar.filter_open {
            self.sidebar_close_project_filter(Some(tx));
        } else {
            self.finish_mutation(Some(tx), true);
        }
    }
}

/// Returns the next working/active thread in sidebar display order after
/// `settling`, or the previous one if `settling` was last.
fn next_active_after_settle(model: &Model, settling: ThreadId, now: i64) -> Option<ThreadId> {
    let outline = crate::model::SidebarOutline::derive(model, now);
    let visible: Vec<ThreadId> = outline.working.into_iter().chain(outline.active).collect();
    let Some(idx) = visible.iter().position(|&id| id == settling) else {
        return visible.first().copied();
    };
    visible.get(idx + 1).copied().or_else(|| {
        idx.checked_sub(1)
            .and_then(|prev| visible.get(prev).copied())
    })
}
