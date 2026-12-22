//! Pointer and keyboard action handlers for [`super::App`].

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use ratatui::layout::Position;
use viz_app::{
    FleetState,
    actions::Action,
    commands,
    protocol::{EntryId, QuestionAnswer},
    timeline::{TimelineItem, TimelineModel},
};

use super::{App, DockPreference, Focus, Hit};
use crate::{
    Effect,
    dialog::{ConfirmChoice, Dialog, Form},
    view::dock_visible,
};

impl App {
    #[expect(
        clippy::too_many_lines,
        reason = "pointer dispatch maps every modal, hit target, drawer, and focus fallback in one match"
    )]
    pub(super) fn click(&mut self, pos: Position, fleet: &FleetState) -> Vec<Effect> {
        let hit = self
            .geometry
            .hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, hit)| hit.clone());
        match (self.dialogs.current(), hit) {
            (Some(Dialog::Picker(select)), Some(Hit::Pick(index))) => {
                if select.select_match(index) {
                    return self.key(KeyEvent::new(Code::Enter, Mods::NONE), fleet);
                }
            }
            (Some(Dialog::Help(select)), Some(Hit::Pick(index))) => {
                let _selected = select.select_match(index);
            }
            (Some(Dialog::Catalog(select)), Some(Hit::Pick(index))) => {
                if select.select_match(index) {
                    return self.key(KeyEvent::new(Code::Enter, Mods::NONE), fleet);
                }
            }
            (Some(Dialog::Workflow(select)), Some(Hit::Pick(index))) => {
                if select.select_match(index) {
                    return self.key(KeyEvent::new(Code::Enter, Mods::NONE), fleet);
                }
            }
            (Some(Dialog::Search(search)), Some(Hit::Pick(index))) => {
                if search.select_index(index) {
                    return self.key(KeyEvent::new(Code::Enter, Mods::NONE), fleet);
                }
            }
            (Some(Dialog::Form(form)), Some(Hit::Field(index)))
                if !form.submitting && self.geometry.form_safe != Some(false) =>
            {
                form.index = index.min(form.fields().len().saturating_sub(1));
            }
            (Some(Dialog::Confirm(_)), Some(Hit::Confirm(choice))) => {
                if let Some(Dialog::Confirm(confirm)) = self.dialogs.current() {
                    confirm.selected = choice;
                }
                match choice {
                    ConfirmChoice::Cancel => {
                        self.dialogs.pop();
                    }
                    ConfirmChoice::Delete => {
                        if self.geometry.form_safe == Some(false) {
                            self.notice = "terminal too small for the delete confirmation".into();
                        } else {
                            return self.confirm_delete(fleet);
                        }
                    }
                }
            }
            (None, Some(Hit::Filter)) => self.focus = Focus::Sidebar,
            (None, Some(Hit::Detach(index))) => {
                let target = self.current_target();
                return vec![Effect::DetachAttachment { target, index }];
            }
            (None, Some(Hit::Question)) => return self.open_question_form(fleet),
            (None, Some(Hit::Side(index))) => {
                self.focus = Focus::Sidebar;
                self.sidebar.index = index;
                return self.side_enter(fleet);
            }
            (None, Some(Hit::Open(key))) => return self.open(&key, fleet),
            (None, Some(Hit::Toggle(entry_id))) => self.toggle_entry(entry_id),
            (None, Some(Hit::Composer)) => self.focus = Focus::Composer,
            (None, _)
                if !self.geometry.context_rect.is_empty()
                    && self.geometry.context_rect.contains(pos) =>
            {
                self.focus = Focus::Context;
            }
            (None, _) if self.focus == Focus::Sidebar => {
                let drawer = self.geometry.area.width.min(38);
                let inside = self.geometry.area.width < 110
                    && pos.x < self.geometry.area.x.saturating_add(drawer);
                if !inside {
                    self.focus = Focus::Composer;
                }
            }
            (None, _) if self.focus == Focus::Context => {
                let inside = if self.geometry.context_rect.width > 0
                    && self.geometry.context_rect.height > 0
                {
                    self.geometry.context_rect.contains(pos)
                } else {
                    self.geometry.area.width < 110
                        && pos.x
                            >= self
                                .geometry
                                .area
                                .right()
                                .saturating_sub(self.geometry.area.width.min(38))
                };
                if !inside {
                    self.focus = Focus::Composer;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the action dispatcher routes every shared action in one exhaustive match"
    )]
    pub(super) fn action(&mut self, action: Action, fleet: &FleetState) -> Vec<Effect> {
        let active = self.active().cloned();
        match action {
            Action::ToggleContextPanel => {
                let was_open = self.context_panel_open();
                self.toggle_panel(action);
                let mut effects = Vec::new();
                if !was_open && self.context_panel_open() {
                    self.refresh_bot_timers(fleet, &mut effects, true);
                }
                return effects;
            }
            Action::ToggleSidebar => self.toggle_panel(action),
            Action::OpenCommandPalette => {
                let context = self.action_context(fleet);
                self.dialogs.push(Dialog::picker(
                    "Command palette",
                    Some(fleet),
                    Some(&context),
                ));
            }
            Action::OpenKeybindings | Action::OpenHelp => self.dialogs.push(Dialog::help()),
            Action::OpenModelPicker => {
                self.popup = None;
                let target = self.current_target();
                return self.open_model_picker(&target, fleet);
            }
            Action::OpenThinkingPicker => {
                self.popup = None;
                let target = self.current_target();
                return self.open_thinking_picker(&target, fleet);
            }
            Action::OpenHarnessPicker => {
                self.popup = None;
                let target = self.current_target();
                return self.open_harness_picker(&target, fleet);
            }
            Action::OpenOptionsPicker => {
                self.popup = None;
                let target = self.current_target();
                return self.open_options_picker(&target, fleet);
            }
            Action::RefreshCatalog => {
                let env = self.current_target().env().clone();
                self.notice = format!("refreshing harness catalog · @{env}");
                return vec![Effect::RefreshHarnesses { env }];
            }
            Action::AttachFile => {
                let current = self.composer_text();
                let composing_local =
                    !current.contains(['\n', '\r']) && commands::parse(&current).is_some();
                if !composing_local {
                    self.command_restore_on_esc = true;
                    self.command_base = Some(current);
                }
                self.focus = Focus::Composer;
                self.set_composer("/attach ", "/attach ".len());
                return self.composer_changed(fleet);
            }
            Action::DetachFile => return self.detach_from_action(),
            Action::Quit => return vec![Effect::Quit],
            Action::EditInEditor => {
                return vec![Effect::Editor(self.composer.lines().join("\n"))];
            }
            Action::NextTab => {
                let previous = active.as_ref();
                if self.tabs.next().is_some() {
                    return self.switched(previous, fleet);
                }
            }
            Action::PrevTab => {
                let previous = active.as_ref();
                if self.tabs.prev().is_some() {
                    return self.switched(previous, fleet);
                }
            }
            Action::CloseTab => {
                if let Some(key) = active {
                    return self.close_tab_by_key(&key, fleet);
                }
            }
            Action::CloseOtherTabs => {
                return self.close_other_tabs(fleet, active);
            }
            Action::FocusSidebar => self.focus = Focus::Sidebar,
            Action::FocusTimeline | Action::FocusComposer => self.focus = Focus::Composer,
            Action::ToggleExpanded => self.toggle_expanded(fleet),
            Action::SubmitPrompt => return self.submit(fleet),
            Action::NewThread => return self.open_new_thread_flow(fleet),
            Action::StopTurn => {
                if self.busy(fleet)
                    && let Some(key) = active
                {
                    return vec![Effect::Stop(key)];
                }
            }
            Action::Interrupt => {
                if self.busy(fleet)
                    && let Some(key) = active
                {
                    return vec![Effect::Stop(key)];
                }
                return vec![Effect::Quit];
            }
            Action::LoadOlder => {
                if let Some(key) = active {
                    return vec![Effect::Older(key)];
                }
            }
            Action::RenameThread => return self.open_rename(fleet),
            Action::ArchiveThread => return self.archive_active(true, fleet),
            Action::UnarchiveThread => return self.archive_active(false, fleet),
            Action::ToggleUnread => return self.toggle_unread_active(fleet),
            Action::DeleteThread => return self.open_delete_confirm(fleet),
            Action::ForkThread => return self.open_fork(fleet),
            Action::AnswerQuestion => {
                if matches!(self.dialogs.top(), Some(Dialog::Form(_))) {
                    return self.answer_form(true);
                }
                return self.open_question_form(fleet);
            }
            Action::DeclineQuestion => return self.answer_form(false),
            Action::OpenWorktreePicker => return self.open_worktree_picker(fleet),
            Action::OpenUsage => return self.open_usage(),
            Action::SearchThreads => return self.open_search(),
        }
        vec![]
    }

    fn close_other_tabs(
        &mut self,
        fleet: &FleetState,
        active: Option<viz_app::ThreadKey>,
    ) -> Vec<Effect> {
        let Some(key) = active else {
            return vec![];
        };
        let closed = self.tabs.close_others(&key);
        if closed.is_empty() {
            return vec![];
        }
        for closed_key in &closed {
            let _removed_pending = self.pending_open_tabs.remove(closed_key);
            self.steering.remove(closed_key);
            self.expanded.remove(closed_key);
            self.workflow.unread_clearing.remove(closed_key);
        }
        self.selected_entry = None;
        let mut effects = self.switched(Some(&key), fleet);
        effects.extend(closed.into_iter().map(Effect::Close));
        effects
    }

    fn answer_form(&mut self, accept: bool) -> Vec<Effect> {
        if !matches!(self.dialogs.top(), Some(Dialog::Form(_))) {
            self.notice = "no pending question".into();
            return vec![];
        }
        let clipped = self.geometry.form_safe == Some(false);
        if accept && clipped {
            self.notice = "terminal too small for the question form".into();
            return vec![];
        }
        let Some(Dialog::Form(form)) = self.dialogs.current() else {
            return vec![];
        };
        if form.submitting {
            return vec![];
        }
        if accept {
            match form.values.answer() {
                Ok(answer) => {
                    let id = form.id().clone();
                    let thread = form.key.clone();
                    form.mark_submitting();
                    vec![Effect::Answer(thread, id, answer)]
                }
                Err(error) => {
                    form.error = error;
                    vec![]
                }
            }
        } else {
            let id = form.id().clone();
            let thread = form.key.clone();
            form.mark_submitting();
            vec![Effect::Answer(thread, id, QuestionAnswer::Decline)]
        }
    }

    fn open_question_form(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if self.dialogs.top().is_some() {
            self.notice = "close the open dialog to answer".into();
            return vec![];
        }
        let Some((key, question)) = self.pending_question(fleet) else {
            self.notice = "no pending question".into();
            return vec![];
        };
        if self.question_suppressed(&key, &question) {
            self.notice = "no pending question".into();
            return vec![];
        }
        self.dialogs.push(Dialog::Form(Form::new(key, question)));
        vec![]
    }

    fn toggle_expanded(&mut self, fleet: &FleetState) {
        let Some(key) = self.active().cloned() else {
            return;
        };
        let model = TimelineModel::from_fleet(fleet, &key);
        let is_collapsible = |entry_id: &EntryId| {
            model.as_ref().is_some_and(|model| {
                model
                    .iter_items()
                    .any(|item| collapsible_entry(item) == Some(entry_id))
            })
        };
        let target = self
            .selected_entry
            .clone()
            .filter(is_collapsible)
            .or_else(|| model.as_ref().and_then(last_collapsible_entry));
        if let Some(entry_id) = target {
            self.toggle_entry(entry_id);
        }
    }

    fn toggle_entry(&mut self, entry_id: EntryId) {
        let Some(key) = self.active().cloned() else {
            return;
        };
        let expanded = self.expanded.entry(key).or_default();
        if !expanded.remove(&entry_id) {
            let _inserted = expanded.insert(entry_id.clone());
        }
        self.selected_entry = Some(entry_id);
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "panel toggles handle narrow drawers and responsive dock mutual exclusion in one place"
    )]
    fn toggle_panel(&mut self, action: Action) {
        let width = self.geometry.area.width;
        if width < 110 {
            if action == Action::ToggleSidebar {
                self.focus = if self.focus == Focus::Sidebar {
                    Focus::Composer
                } else {
                    Focus::Sidebar
                };
            } else {
                self.focus = if self.focus == Focus::Context {
                    Focus::Composer
                } else {
                    Focus::Context
                };
            }
            return;
        }
        let (left, right) = dock_visible(width, self.context, self.sidebar_dock);
        if action == Action::ToggleSidebar {
            if left {
                self.sidebar_dock = DockPreference::Hidden;
                if self.focus == Focus::Sidebar {
                    self.focus = Focus::Composer;
                }
            } else {
                self.sidebar_dock = DockPreference::Shown;
                if width < 140 {
                    self.context = DockPreference::Hidden;
                    if self.focus == Focus::Context {
                        self.focus = Focus::Composer;
                    }
                }
            }
        } else if right {
            self.context = DockPreference::Hidden;
            if self.focus == Focus::Context {
                self.focus = Focus::Composer;
            }
        } else {
            self.context = DockPreference::Shown;
            if width < 140 && self.focus == Focus::Sidebar {
                self.focus = Focus::Context;
            }
        }
    }

    fn context_panel_open(&self) -> bool {
        let width = self.geometry.area.width;
        if width < 110 {
            return self.focus == Focus::Context;
        }
        dock_visible(width, self.context, self.sidebar_dock).1
    }
}

const fn collapsible_entry(item: &TimelineItem) -> Option<&EntryId> {
    match item {
        TimelineItem::Tool(tool) => Some(&tool.entry_id),
        TimelineItem::Thought(thought) => Some(&thought.entry_id),
        TimelineItem::Prompt(_)
        | TimelineItem::Text(_)
        | TimelineItem::Error(_)
        | TimelineItem::Compaction(_)
        | TimelineItem::Plan(_)
        | TimelineItem::Subagent(_)
        | TimelineItem::EntrylessTurn(_) => None,
    }
}

fn last_collapsible_entry(model: &TimelineModel) -> Option<EntryId> {
    for turn in model.items.iter().rev() {
        for item in turn.items.iter().rev() {
            if let Some(entry_id) = collapsible_entry(item) {
                return Some(entry_id.clone());
            }
        }
    }
    None
}
