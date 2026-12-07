//! Direct command palette actions and transcript search RPC on [`Desktop`].

use std::time::Duration;

use rune::Tx;
use viz_client::{
    commands::{CommandId, Surface},
    protocol::{SearchThreads, Shelf, StopScope, StopThread, TriageAction},
};

use crate::{
    app::Desktop,
    projects,
    state::{
        Model, NewThread, PaletteChoice, PaletteSearch,
        overlay::Overlay,
        projects::{Destination, ProjectView},
        step_index,
    },
    ui::NavKey,
};

const FIELD: &str = "palette-query";
const LIST: &str = "palette-results";
const SEARCH_DELAY: Duration = Duration::from_millis(180);

impl Desktop {
    pub fn palette_toggle(&mut self, tx: &mut Tx) {
        if self.model.palette.open {
            self.palette_close(Some(tx));
        } else {
            self.palette_open(tx);
        }
    }

    pub fn palette_open(&mut self, tx: &mut Tx) {
        self.clear_overlays_except(Overlay::Palette);
        self.model.palette.open = true;
        tx.focus_when_shown(FIELD, false);
        self.finish_mutation(Some(tx), true);
    }

    pub fn palette_close(&mut self, tx: Option<&mut Tx>) {
        self.dismiss_overlay(Overlay::Palette, tx);
    }

    pub fn palette_query_changed(&mut self, text: String, clock: f64, tx: &mut Tx) {
        self.model.palette.pages.clock = clock;
        if !self.model.palette.open {
            return;
        }
        if projects::page(&self.model).is_some() {
            self.project_query(text, clock, tx);
            return;
        }
        if self.model.connected()
            && ["/", "~/", "./", "../"]
                .iter()
                .any(|prefix| text.starts_with(prefix))
        {
            self.project_push(ProjectView::Folders(Destination::Add), text, tx);
            return;
        }
        self.model.palette.query = text;
        self.model.palette.filter = self.model.palette.query.trim().to_lowercase();
        self.model.palette.active = None;
        self.model.palette.invalidate();
        if self.model.connected()
            && !self.model.palette.filter.is_empty()
            && !self.model.palette.filter.starts_with('>')
        {
            self.schedule_palette_debounce(clock, tx);
        }
        tx.scroll_to_instant(LIST, 0.0, 0.0);
        self.finish_mutation(Some(tx), true);
    }

    pub fn palette_poll(&mut self, clock: f64, tx: &mut Tx) {
        if projects::page(&self.model).is_some() {
            self.project_poll(clock, tx);
            return;
        }
        if !self.model.palette.open
            || self.model.palette.filter.is_empty()
            || self.model.palette.filter.starts_with('>')
        {
            return;
        }
        if !self.model.connected() {
            if !matches!(self.model.palette.search, PaletteSearch::Idle) {
                self.model.palette.invalidate();
                self.finish_mutation(Some(tx), true);
            }
            return;
        }
        match self.model.palette.search {
            PaletteSearch::Idle => {
                self.schedule_palette_debounce(clock, tx);
                self.finish_mutation(Some(tx), true);
            }
            PaletteSearch::Debouncing(due) if clock >= due => {
                let request = self.model.tickets.next();
                let query = self.model.palette.query.trim().to_owned();
                self.model.palette.search = PaletteSearch::Pending(request);
                let sent = self.spawn_rpc(
                    move |live| async move {
                        live.client
                            .request(&SearchThreads {
                                query,
                                limit: Some(24),
                            })
                            .await
                            .map(|reply| reply.hits)
                            .map_err(|err| viz_client::report(&err))
                    },
                    move |desktop, _tx, result| {
                        if desktop.model.palette.open
                            && matches!(
                                desktop.model.palette.search,
                                PaletteSearch::Pending(ticket) if ticket == request
                            )
                        {
                            desktop.model.palette.search = PaletteSearch::Complete(result);
                        }
                    },
                );
                if !sent {
                    self.model.palette.search = PaletteSearch::Complete(Err("Offline".into()));
                }
                self.finish_mutation(Some(tx), true);
            }
            PaletteSearch::Debouncing(_)
            | PaletteSearch::Pending(_)
            | PaletteSearch::Complete(_) => {}
        }
    }

    pub fn palette_key(&mut self, key: NavKey, choices: &[PaletteChoice], tx: &mut Tx) {
        if choices.is_empty() {
            return;
        }
        let active = self
            .model
            .palette
            .active
            .and_then(|choice| choices.iter().position(|&other| other == choice))
            .unwrap_or_default();
        match key {
            NavKey::Enter => self.palette_choose(choices[active], tx),
            NavKey::Down | NavKey::Up => {
                let Some(next) = step_index(Some(active), choices.len(), key == NavKey::Down)
                else {
                    return;
                };
                let choice = choices[next];
                self.model.palette.active = Some(choice);
                tx.scroll_into_view_in(LIST, choice.key());
                self.finish_mutation(Some(tx), true);
            }
            NavKey::Escape | NavKey::Tab | NavKey::Left | NavKey::Right => {}
        }
    }

    pub fn palette_choose(&mut self, choice: PaletteChoice, tx: &mut Tx) {
        if !self.model.palette.open {
            return;
        }
        let available = match choice {
            PaletteChoice::Command(command) => {
                command.available(&crate::state::palette::command_context(&self.model))
            }
            PaletteChoice::Project(_)
            | PaletteChoice::Thread(_)
            | PaletteChoice::Message { .. } => self.model.connected(),
        };
        if !available {
            return;
        }
        match choice {
            PaletteChoice::Project(index) => {
                let path = self
                    .model
                    .cache
                    .projects()
                    .nth(index)
                    .map(|project| project.path.clone());
                if let Some(project) = path {
                    self.project_push(ProjectView::Settings(project), String::new(), tx);
                }
            }
            PaletteChoice::Command(command) => {
                self.run_command(command, Surface::DesktopPalette, tx);
            }
            PaletteChoice::Thread(id) => {
                self.palette_close(Some(tx));
                self.select_thread(id, Some(tx));
            }
            PaletteChoice::Message { thread, entry } => {
                self.palette_close(Some(tx));
                if self.model.selection.selected() != Some(thread) {
                    self.select_thread(thread, Some(tx));
                }
                self.model.palette.message_jump = Some((thread, entry));
                self.continue_message_jump(Some(tx));
                self.finish_mutation(Some(tx), false);
            }
        }
    }

    /// Runs a viz command from the palette or the composer's `/` completion:
    /// the desktop's one dispatcher for [`CommandId`].
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive command dispatch keeps palette and slash actions ordered"
    )]
    pub(crate) fn run_command(&mut self, command: CommandId, surface: Surface, tx: &mut Tx) {
        if command == CommandId::AddProject {
            self.project_pick_folder(Destination::Add, tx);
            return;
        }
        if let Some(view) = command_view(&self.model, command) {
            if !self.model.palette.open {
                self.palette_open(tx);
            }
            self.project_push(view, String::new(), tx);
            return;
        }
        if self.model.palette.open {
            self.palette_close(Some(tx));
        }
        match command {
            CommandId::New if surface == Surface::DesktopSlash => {
                let draft = NewThread::new(self.model.project());
                self.prepare_draft(draft, Some(tx));
            }
            CommandId::New => self.sidebar_new_thread(tx),
            CommandId::Model => self.model_picker_toggle(Some(tx)),
            CommandId::NewScratch => self.sidebar_new_thread_in(None, None, tx),
            CommandId::Sidebar => self.sidebar_toggle_pane(tx),
            CommandId::Inspector => self.inspector_toggle_pane(tx),
            CommandId::Settle => self.run_thread_command(ThreadCommand::Settle, tx),
            CommandId::Read => self.run_thread_command(ThreadCommand::Read, tx),
            CommandId::Archive => self.run_thread_command(ThreadCommand::Archive, tx),
            CommandId::Delete => self.run_thread_command(ThreadCommand::Delete, tx),
            // Opened as palette pages above, or not offered on a desktop
            // surface.
            CommandId::AddProject
            | CommandId::Projects
            | CommandId::ProjectSettings
            | CommandId::Import
            | CommandId::Env
            | CommandId::Resume
            | CommandId::Search
            | CommandId::Thinking
            | CommandId::HarnessSettings
            | CommandId::Worktree
            | CommandId::Branch
            | CommandId::Attach
            | CommandId::Detach
            | CommandId::Queue
            | CommandId::Name
            | CommandId::Session
            | CommandId::Diff
            | CommandId::Agents
            | CommandId::Parent
            | CommandId::Cancel
            | CommandId::Continue
            | CommandId::Copy
            | CommandId::Hotkeys
            | CommandId::Quit => {}
            CommandId::Stop => {
                if self.model.connected()
                    && self.model.busy()
                    && let Some(id) = self.model.selection.selected()
                {
                    self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                        live.client
                            .request(&StopThread {
                                thread: id,
                                scope: StopScope::All,
                                request_id: None,
                            })
                            .await
                    });
                }
            }
        }
    }

    /// Triage commands on the selected thread.
    fn run_thread_command(&mut self, command: ThreadCommand, tx: &mut Tx) {
        let thread = self
            .model
            .selection
            .selected()
            .and_then(|id| self.model.summary(id))
            .map(|thread| (thread.id, thread.shelf, thread.lifecycle.clone()));
        match command {
            ThreadCommand::Settle => {
                if let Some((id, shelf, _)) = thread {
                    let (action, undo_title) = if shelf == Shelf::Settled {
                        (TriageAction::Reopen, None)
                    } else {
                        (TriageAction::Settle, Some("Thread settled"))
                    };
                    self.sidebar_triage(id, action, undo_title, tx);
                }
            }
            ThreadCommand::Read => {
                if let Some((id, _, lifecycle)) = thread {
                    let action = if lifecycle.unread {
                        TriageAction::MarkRead
                    } else {
                        TriageAction::MarkUnread
                    };
                    self.sidebar_triage(id, action, None, tx);
                }
            }
            ThreadCommand::Archive => {
                if let Some((id, _, lifecycle)) = thread {
                    let action = if lifecycle.archived {
                        TriageAction::Unarchive
                    } else {
                        TriageAction::Archive
                    };
                    self.sidebar_triage(id, action, None, tx);
                }
            }
            ThreadCommand::Delete => {
                if let Some((id, ..)) = thread {
                    self.sidebar_open_delete_thread(id, tx);
                }
            }
        }
    }

    fn schedule_palette_debounce(&mut self, clock: f64, tx: &mut Tx) {
        self.model.palette.search = PaletteSearch::Debouncing(clock + SEARCH_DELAY.as_secs_f64());
        tx.wake_after(SEARCH_DELAY);
    }
}

#[derive(Clone, Copy)]
enum ThreadCommand {
    Settle,
    Read,
    Archive,
    Delete,
}

fn command_view(model: &Model, command: CommandId) -> Option<ProjectView> {
    match command {
        CommandId::Projects => Some(ProjectView::Projects),
        CommandId::ProjectSettings => model
            .project()
            .map(|project| ProjectView::Settings(project.path.clone())),
        CommandId::Import => Some(ProjectView::Harnesses),
        CommandId::Env => Some(ProjectView::Environments),
        CommandId::AddProject
        | CommandId::New
        | CommandId::NewScratch
        | CommandId::Model
        | CommandId::Sidebar
        | CommandId::Inspector
        | CommandId::Stop
        | CommandId::Settle
        | CommandId::Read
        | CommandId::Archive
        | CommandId::Delete
        | CommandId::Resume
        | CommandId::Search
        | CommandId::Thinking
        | CommandId::HarnessSettings
        | CommandId::Worktree
        | CommandId::Branch
        | CommandId::Attach
        | CommandId::Detach
        | CommandId::Queue
        | CommandId::Name
        | CommandId::Session
        | CommandId::Diff
        | CommandId::Agents
        | CommandId::Parent
        | CommandId::Cancel
        | CommandId::Continue
        | CommandId::Copy
        | CommandId::Hotkeys
        | CommandId::Quit => None,
    }
}
