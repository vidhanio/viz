mod actions;
mod commands;
mod composer;
mod dialogs;
mod feeds;
#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod interaction_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;
mod workflows;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

use crossterm::event::{
    Event, KeyCode as Code, KeyEvent, KeyEventKind, KeyModifiers as Mods, MouseButton,
    MouseEventKind as Mouse,
};
use ratatui::{
    layout::Position,
    style::{Color, Style},
};
use tui_textarea::{TextArea, WrapMode};
use viz_app::{
    DraftTarget, EnvId, EnvState, FleetState, ReadIntent, Tabs, ThreadKey,
    actions::Action,
    protocol::{EntryId, Question, SendOutcome, ThreadStatus, Timer, TurnId},
    theme::{Appearance, Roles, Scheme},
};

pub use self::feeds::bot_handle;
use self::{commands::ThreadUpdateState, feeds::BotTimerStamp};
use crate::{
    Effect, LaunchOrigin, Msg,
    attach::AttachmentMeta,
    dialog::{ConfirmChoice, Dialog, DialogStack, Form},
    keymap::{self, Command},
    pickers::NewThreadSettings,
    popup::{InlinePopup, PopupKey},
    sidebar::{Sidebar, Target},
};

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub enum Focus {
    #[default]
    Composer,
    Sidebar,
    Context,
}

/// A key that changes what the next one means.
#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub enum Armed {
    #[default]
    None,
    /// `ctrl+x` was typed; the next key names a command.
    Leader,
    /// Esc was typed on a working thread; a second one interrupts it.
    Interrupt,
}

#[derive(Debug, Clone)]
pub enum Hit {
    Open(ThreadKey),
    Toggle(EntryId),
    Side(usize),
    Filter,
    Pick(usize),
    Detach(usize),
    Field(usize),
    Composer,
    Question,
    Confirm(ConfirmChoice),
    Run(Command),
    /// Everything behind an open dialog.
    Backdrop,
    /// The dialog panel itself, which swallows clicks.
    Dialog,
    CloseDialog,
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub enum DockPreference {
    #[default]
    Auto,
    Shown,
    Hidden,
}

#[derive(Debug)]
pub struct App {
    pub(crate) tabs: Tabs,
    pub(crate) env: EnvId,
    pub(crate) roles: Roles<Color>,
    pub(crate) appearance: Appearance,
    pub(crate) composer: TextArea<'static>,
    pub(crate) dialogs: DialogStack,
    pub(crate) armed: Armed,
    /// Animation frame counter, advanced only while something is running.
    pub(crate) frame: usize,
    pub(crate) sidebar: Sidebar,
    pub(crate) focus: Focus,
    pub(crate) context: DockPreference,
    pub(crate) sidebar_dock: DockPreference,
    pub(crate) context_scroll: usize,
    geometry: crate::Geometry,
    pub(crate) scroll: usize,
    pub(crate) notice: String,
    suppressed: BTreeSet<(ThreadKey, String)>,
    in_flight: BTreeSet<ThreadKey>,
    pub(crate) launching: Option<LaunchOrigin>,
    /// Threads whose prompt goes out once their settings are applied.
    pub(crate) queued_sends: BTreeSet<ThreadKey>,
    /// Directory the next thread in an environment starts in.
    pub(crate) new_cwds: BTreeMap<EnvId, String>,
    pub(crate) steering: BTreeMap<ThreadKey, TurnId>,
    pub(crate) expanded: BTreeMap<ThreadKey, BTreeSet<EntryId>>,
    pub(crate) selected_entry: Option<EntryId>,
    pub(crate) default_cwd: String,
    pub(crate) popup: Option<InlinePopup>,
    dismissed_popup: Option<PopupKey>,
    mention_request_next: u64,
    pub(crate) draft_attachments: Vec<AttachmentMeta>,
    pub(crate) new_settings: BTreeMap<EnvId, NewThreadSettings>,
    pub(crate) persisted_text: String,
    pub(crate) command_base: Option<String>,
    pub(crate) command_restore_on_esc: bool,
    pub(crate) thread_updates: BTreeMap<ThreadKey, ThreadUpdateState>,
    pub(crate) workflow: workflows::WorkflowState,
    pub(crate) pending_new_prompt: Option<commands::PendingNewPrompt>,
    pub(crate) read_intent: ReadIntent,
    pub(crate) composer_touched: bool,
    pub(crate) view_cache: RefCell<crate::view::DocumentCache>,
    bot_timers: BTreeMap<(EnvId, String), Vec<Timer>>,
    bot_timers_pending: BTreeMap<(EnvId, String), BotTimerStamp>,
    bot_timers_stamps: BTreeMap<(EnvId, String), BotTimerStamp>,
    bot_timers_active: Option<(EnvId, String)>,
}

impl App {
    #[must_use]
    pub fn new(env: EnvId, scheme: &Scheme) -> Self {
        let appearance = scheme.appearance();
        let roles = crate::view::dense_roles(scheme);
        let mut app = Self {
            env,
            roles,
            appearance,
            tabs: Tabs::new(),
            composer: TextArea::default(),
            dialogs: DialogStack::default(),
            armed: Armed::None,
            frame: 0,
            sidebar: Sidebar::default(),
            focus: Focus::Composer,
            context: DockPreference::Auto,
            sidebar_dock: DockPreference::Auto,
            context_scroll: 0,
            geometry: crate::Geometry::default(),
            scroll: 0,
            notice: String::new(),
            suppressed: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            launching: None,
            queued_sends: BTreeSet::new(),
            new_cwds: BTreeMap::new(),
            steering: BTreeMap::new(),
            expanded: BTreeMap::new(),
            selected_entry: None,
            default_cwd: String::new(),
            popup: None,
            dismissed_popup: None,
            mention_request_next: 0,
            draft_attachments: Vec::new(),
            new_settings: BTreeMap::new(),
            persisted_text: String::new(),
            command_base: None,
            command_restore_on_esc: false,
            thread_updates: BTreeMap::new(),
            workflow: workflows::WorkflowState::default(),
            pending_new_prompt: None,
            read_intent: ReadIntent::default(),
            composer_touched: false,
            view_cache: RefCell::new(crate::view::DocumentCache::default()),
            bot_timers: BTreeMap::new(),
            bot_timers_pending: BTreeMap::new(),
            bot_timers_stamps: BTreeMap::new(),
            bot_timers_active: None,
        };
        app.restore("");
        app
    }

    pub(crate) const fn active(&self) -> Option<&ThreadKey> {
        self.tabs.active()
    }

    pub(crate) fn busy(&self, fleet: &FleetState) -> bool {
        self.active().is_some_and(|key| {
            let status = fleet
                .thread(key)
                .map(|view| view.detail().summary.status)
                .or_else(|| fleet.summary(key).map(|summary| summary.status));
            status.is_some_and(|status| {
                matches!(
                    status,
                    ThreadStatus::Working | ThreadStatus::Steering | ThreadStatus::WaitingQuestion
                )
            }) || fleet
                .thread(key)
                .is_some_and(|view| view.detail().running_turn.is_some())
        })
    }

    /// Whether `key` is in an active steering state (live state or an
    /// acknowledged steer still waiting for the turn transition).
    pub(crate) fn steering(&self, key: &ThreadKey, fleet: &FleetState) -> bool {
        let status = fleet
            .thread(key)
            .map(|view| view.detail().summary.status)
            .or_else(|| fleet.summary(key).map(|summary| summary.status));
        status == Some(ThreadStatus::Steering) || self.steering.contains_key(key)
    }

    pub(crate) fn active_steering(&self, fleet: &FleetState) -> bool {
        self.active().is_some_and(|key| self.steering(key, fleet))
    }

    fn restore(&mut self, text: &str) {
        let mut area = TextArea::default();
        area.set_cursor_line_style(Style::default());
        area.set_cursor_style(
            Style::new()
                .bg(self.roles.text_strong)
                .fg(self.roles.canvas),
        );
        area.set_selection_style(Style::new().bg(self.roles.selected));
        area.set_placeholder_style(Style::new().fg(self.roles.muted));
        area.set_wrap_mode(WrapMode::Word);
        area.insert_str(text);
        self.composer = area;
    }

    fn open(&mut self, key: &ThreadKey, fleet: &FleetState) -> Vec<Effect> {
        let missing = Self::summary(fleet, key).is_none() && fleet.thread(key).is_none();
        let previous = self.active().cloned();
        let opened = self.tabs.open_or_focus(key);
        if missing {
            self.tabs.mark_pending(key);
        }
        let mut effects = self.switched(previous.as_ref(), fleet);
        if opened || fleet.thread(key).is_none() {
            effects.push(Effect::Open(key.clone()));
        }
        self.refresh_bot_timers(fleet, &mut effects, true);
        effects
    }

    fn refresh(&mut self, fleet: &FleetState) {
        self.reap_steering(fleet);
        self.sync_form(fleet);
        self.clamp_sidebar_index(fleet);
        self.refresh_catalog_dialog(fleet);
    }

    /// Whether anything on screen moves right now.
    pub(crate) fn animating(&self, fleet: &FleetState) -> bool {
        self.launching.is_some() || self.busy(fleet) || self.dialogs.loading()
    }

    fn clamp_sidebar_index(&mut self, fleet: &FleetState) {
        let len = self.sidebar.rows(fleet, &self.steering).len();
        self.sidebar.index = self.sidebar.index.min(len.saturating_sub(1));
    }

    fn reap_steering(&mut self, fleet: &FleetState) {
        self.steering.retain(|key, turn_id| {
            let status = fleet
                .thread(key)
                .map(|view| view.detail().summary.status)
                .or_else(|| fleet.summary(key).map(|summary| summary.status));
            if status == Some(ThreadStatus::Steering) {
                // Live FleetState already reports steering; the shadow entry
                // must not outlive the authoritative live status.
                return false;
            }
            match status {
                Some(ThreadStatus::Working) => fleet.thread(key).is_some_and(|view| {
                    view.detail()
                        .running_turn
                        .as_ref()
                        .is_none_or(|running| &running.id != turn_id)
                }),
                _ => false,
            }
        });
    }

    pub(crate) fn pending_question(&self, fleet: &FleetState) -> Option<(ThreadKey, Question)> {
        let key = self.active()?;
        let question = fleet
            .thread(key)?
            .detail()
            .pending_question
            .as_ref()?
            .clone();
        Some((key.clone(), question))
    }

    pub(crate) fn question_suppressed(&self, key: &ThreadKey, question: &Question) -> bool {
        self.suppressed
            .contains(&(key.clone(), question.id().to_string()))
    }

    pub(crate) fn question_waiting(&self, fleet: &FleetState) -> bool {
        self.pending_question(fleet).is_some_and(|(key, question)| {
            !self.question_suppressed(&key, &question)
                && !matches!(self.dialogs.top(), Some(Dialog::Form(_)))
        })
    }

    fn sync_form(&mut self, fleet: &FleetState) {
        let pending = self.pending_question(fleet);
        if let Some(Dialog::Form(form)) = self.dialogs.top() {
            if pending
                .as_ref()
                .is_some_and(|(key, question)| key == &form.key && question.id() == form.id())
            {
                return;
            }
            self.dialogs.pop();
        }
        if self.dialogs.top().is_some() {
            return;
        }
        let Some((key, question)) = pending else {
            return;
        };
        if self.question_suppressed(&key, &question) {
            return;
        }
        if self.focus != Focus::Composer
            || self.composer_touched
            || !self.composer_text().is_empty()
        {
            return;
        }
        self.dialogs.push(Dialog::Form(Form::new(key, question)));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the pure reducer dispatches every message variant in one readable match"
    )]
    #[must_use]
    pub fn reduce(&mut self, msg: Msg, fleet: &FleetState) -> Vec<Effect> {
        match msg {
            Msg::Rendered(geometry) => {
                self.scroll = self.scroll.min(geometry.max_scroll);
                self.context_scroll = self.context_scroll.min(geometry.context_max_scroll);
                if self.focus == Focus::Context && geometry.context_rect.is_empty() {
                    self.focus = Focus::Composer;
                }
                let sidebar_hidden = self.focus == Focus::Sidebar
                    && geometry.area.width >= 110
                    && !self.docks().visible(geometry.area.width).0;
                if sidebar_hidden {
                    let context_visible =
                        geometry.context_rect.width > 0 && geometry.context_rect.height > 0;
                    self.focus = if context_visible {
                        Focus::Context
                    } else {
                        Focus::Composer
                    };
                }
                self.apply_focus_geometry(&geometry);
                self.geometry = geometry;
            }
            Msg::Refresh => {
                let active_before = self.active().cloned();
                let removed = self.tabs.prune(fleet);
                let mut effects = Vec::new();
                for key in &removed {
                    self.steering.remove(key);
                    self.expanded.remove(key);
                    if self
                        .workflow
                        .focus
                        .as_ref()
                        .is_some_and(|pending| &pending.key == key)
                    {
                        self.workflow.focus = None;
                    }
                    effects.push(Effect::Close(key.clone()));
                }
                if let Some(active) = &active_before
                    && removed.contains(active)
                {
                    self.selected_entry = None;
                    effects.extend(self.switched(active_before.as_ref(), fleet));
                }
                self.refresh(fleet);
                if let Some(active) = self.active().cloned() {
                    self.clear_unread_on_focus(&active, fleet, &mut effects);
                }
                self.prune_thread_updates(fleet);
                self.rebuild_popup(fleet);
                self.refresh_bot_timers(fleet, &mut effects, false);
                effects.extend(self.check_pending_focus(fleet));
                return effects;
            }
            Msg::Open(key) => return self.open(&key, fleet),
            Msg::Restore(text) => {
                self.restore(&text);
                self.persisted_text.clone_from(&text);
                self.command_base = None;
                self.command_restore_on_esc = false;
                self.composer_touched = false;
                self.popup = None;
                self.dismissed_popup = None;
            }
            Msg::Edited(text) => return self.edited(&text, fleet),
            Msg::Notice(text) => self.notice = text,
            Msg::StartupLaunch => return self.startup_launch(),
            Msg::Answered {
                key,
                request_id,
                outcome,
            } => return self.answered(&key, &request_id, outcome),
            Msg::Sent { key, outcome, .. } => return self.sent(&key, outcome),
            Msg::BotTimersLoaded { env, bot, result } => {
                let timer_key = (env, bot);
                let requested = self.bot_timers_pending.remove(&timer_key);
                if let Ok(timers) = result {
                    let _previous = self.bot_timers.insert(timer_key.clone(), timers);
                    if let Some(stamp) = requested {
                        let _previous = self.bot_timers_stamps.insert(timer_key, stamp);
                    }
                }
            }
            Msg::Launched {
                env,
                origin,
                result,
            } => return self.launched(&env, origin, result, fleet),
            Msg::WorkspaceCwd(cwd) => {
                self.default_cwd = cwd;
                self.rebuild_popup(fleet);
            }
            Msg::DraftAttachments(attachments) => self.draft_attachments = attachments,
            Msg::MentionFilesLoaded {
                request_id,
                env,
                root,
                query,
                result,
            } => self.mention_files_loaded(request_id, &env, &root, &query, result, fleet),
            Msg::ThreadUpdated { key, result } => return self.thread_updated(&key, result),
            Msg::HarnessesRefreshed { env, result } => match result {
                Ok(()) => self.notice = "Models refreshed".into(),
                Err(error) => self.notice = format!("Couldn't refresh models on @{env}: {error}"),
            },
            Msg::ThinkingDiscovered {
                env,
                harness,
                model,
                result,
            } => self.thinking_discovered(&env, &harness, &model, result, fleet),
            msg @ (Msg::SearchResults { .. }
            | Msg::UsageRefreshed { .. }
            | Msg::MetadataUpdated { .. }
            | Msg::ThreadDeleted { .. }
            | Msg::Forked { .. }
            | Msg::WorktreesLoaded { .. }
            | Msg::BranchesLoaded { .. }
            | Msg::HistoryLoaded { .. }) => {
                if let Some(effects) = self.dialog_results(msg, fleet) {
                    return effects;
                }
            }
            Msg::OpenFailed { key, not_found } => {
                if not_found {
                    self.tabs.resolve_pending(&key);
                }
            }
            Msg::ThreadMissing { key, message } => {
                return self.thread_missing(&key, &message, fleet);
            }
            Msg::Input(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                self.notice.clear();
                return self.key(key, fleet);
            }
            Msg::Input(Event::Paste(text)) => return self.paste(&text, fleet),
            Msg::Input(Event::Mouse(mouse)) => {
                if mouse.kind == Mouse::Down(MouseButton::Left) {
                    let pos = Position::new(mouse.column, mouse.row);
                    return self.click(pos, fleet);
                }
                if matches!(mouse.kind, Mouse::ScrollUp | Mouse::ScrollDown) {
                    let pos = Position::new(mouse.column, mouse.row);
                    return self.wheel(mouse.kind == Mouse::ScrollUp, pos, fleet);
                }
            }
            Msg::Input(_) => {}
        }
        vec![]
    }

    fn startup_launch(&mut self) -> Vec<Effect> {
        if self.active().is_none()
            && self.launching.is_none()
            && self
                .composer
                .lines()
                .iter()
                .any(|line| !line.trim().is_empty())
        {
            self.launching = Some(LaunchOrigin::Startup);
            self.scroll = 0;
            vec![Effect::LaunchDraft {
                env: self.env.clone(),
                origin: LaunchOrigin::Startup,
            }]
        } else {
            vec![]
        }
    }

    fn answered(
        &mut self,
        key: &ThreadKey,
        request_id: &str,
        outcome: Result<(), String>,
    ) -> Vec<Effect> {
        match outcome {
            Ok(()) => {
                self.suppressed.insert((key.clone(), request_id.to_owned()));
                let matches = self.dialogs.top().is_some_and(|dialog| {
                    matches!(dialog, Dialog::Form(form) if &form.key == key && form.id().as_str() == request_id)
                });
                if matches {
                    self.dialogs.pop();
                }
            }
            Err(error) => {
                if let Some(Dialog::Form(form)) = self.dialogs.current()
                    && &form.key == key
                    && form.id().as_str() == request_id
                {
                    form.fail(error.clone());
                }
                self.notice = format!("Couldn't answer: {error}");
            }
        }
        vec![]
    }

    fn sent(&mut self, key: &ThreadKey, outcome: Result<SendOutcome, String>) -> Vec<Effect> {
        self.in_flight.remove(key);
        match outcome {
            Ok(SendOutcome::Steering { turn_id }) => {
                self.steering.insert(key.clone(), turn_id);
            }
            Ok(SendOutcome::Started(_)) => {}
            Err(error) => self.notice = format!("Couldn't send: {error}"),
        }
        vec![]
    }

    fn wheel(&mut self, up: bool, pos: Position, fleet: &FleetState) -> Vec<Effect> {
        if self.dialogs.top().is_some() {
            let code = if up { Code::Up } else { Code::Down };
            return self.key(KeyEvent::new(code, Mods::NONE), fleet);
        }
        if !self.geometry.context_rect.is_empty() && self.geometry.context_rect.contains(pos) {
            self.scroll_context(up, 3);
            return Vec::new();
        }
        if !self.geometry.sidebar_rect.is_empty() && self.geometry.sidebar_rect.contains(pos) {
            return self.scroll_sidebar(up, fleet);
        }
        if self.focus == Focus::Sidebar {
            return self.scroll_sidebar(up, fleet);
        }
        if self.focus == Focus::Composer {
            return self.page(up, 3, fleet);
        }
        Vec::new()
    }

    fn scroll_sidebar(&mut self, up: bool, fleet: &FleetState) -> Vec<Effect> {
        let len = self.sidebar.rows(fleet, &self.steering).len();
        let max = len.saturating_sub(1);
        if up {
            self.sidebar.index = self.sidebar.index.saturating_sub(1);
        } else {
            self.sidebar.index = self.sidebar.index.saturating_add(1).min(max);
        }
        Vec::new()
    }

    fn scroll_context(&mut self, up: bool, amount: usize) {
        let max = self.geometry.context_max_scroll;
        if up {
            self.context_scroll = self.context_scroll.saturating_sub(amount);
        } else {
            self.context_scroll = self.context_scroll.saturating_add(amount).min(max);
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only vertical scroll keys are intercepted; all other keys pass through"
    )]
    fn context_scroll_key(&mut self, code: Code) -> bool {
        let page = usize::from(self.geometry.area.height.saturating_sub(4).max(1));
        match code {
            Code::Up => self.scroll_context(true, 1),
            Code::Down => self.scroll_context(false, 1),
            Code::PageUp => self.scroll_context(true, page),
            Code::PageDown => self.scroll_context(false, page),
            _ => return false,
        }
        true
    }

    fn key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        let armed = std::mem::take(&mut self.armed);
        if key.code == Code::Char('q') && key.modifiers == Mods::CONTROL {
            return vec![Effect::Quit];
        }
        let cancel = key.code == Code::Char('c') && key.modifiers == Mods::CONTROL;
        if self.dialogs.top().is_some() {
            let key = if cancel {
                KeyEvent::new(Code::Esc, Mods::NONE)
            } else {
                key
            };
            return self.dialog_key(key, fleet);
        }
        if armed == Armed::Leader {
            return keymap::lookup_leader(key)
                .map_or_else(Vec::new, |command| self.keyed_command(command, fleet));
        }
        if keymap::is_leader(key) {
            self.armed = Armed::Leader;
            return vec![];
        }
        if cancel {
            return self.clear_or_quit(fleet);
        }
        self.workspace_key(key, armed, fleet)
    }

    /// Clears the prompt, or leaves when there is nothing to clear.
    fn clear_or_quit(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if self.composer_text().is_empty() {
            return vec![Effect::Quit];
        }
        if self.command_base.is_some() {
            return self.restore_after_local_command();
        }
        self.set_composer("", 0);
        self.composer_changed(fleet)
    }

    /// Runs a command typed as a shortcut. A focused narrow drawer covers the
    /// chat, so only panel toggles and quitting reach past it.
    fn keyed_command(&mut self, command: Command, fleet: &FleetState) -> Vec<Effect> {
        let covered = self.geometry.area.width < 110 && self.focus != Focus::Composer;
        if covered
            && !matches!(
                command,
                Command::Shared(Action::ToggleSidebar | Action::ToggleContextPanel | Action::Quit)
            )
        {
            return vec![];
        }
        self.command(command, fleet)
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unbound terminal keys leave the filter unchanged"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "workspace key dispatch covers popup, focus, command bindings, and sidebar input"
    )]
    fn workspace_key(&mut self, key: KeyEvent, armed: Armed, fleet: &FleetState) -> Vec<Effect> {
        if self.focus == Focus::Composer
            && key.code == Code::Esc
            && key.modifiers == Mods::NONE
            && self.command_base.is_some()
            && self.command_restore_on_esc
        {
            return self.restore_after_local_command();
        }
        if self.focus == Focus::Composer
            && self.popup.is_some()
            && let Some(effects) = self.popup_key(key, fleet)
        {
            return effects;
        }
        if self.focus != Focus::Composer && key.code == Code::Esc {
            self.focus = Focus::Composer;
            return vec![];
        }
        if self.focus == Focus::Sidebar && key.code == Code::Enter && key.modifiers == Mods::NONE {
            return self.side_enter(fleet);
        }
        if self.focus != Focus::Composer && key.code == Code::Enter {
            return vec![];
        }
        if self.focus == Focus::Context && self.context_scroll_key(key.code) {
            return vec![];
        }
        if let Some(command) = keymap::lookup(key) {
            if command == Command::Shared(Action::StopTurn)
                && armed != Armed::Interrupt
                && self.busy(fleet)
            {
                self.armed = Armed::Interrupt;
                return vec![];
            }
            return self.keyed_command(command, fleet);
        }
        match self.focus {
            Focus::Composer => return self.composer_input_key(key, fleet),
            Focus::Sidebar => match key.code {
                Code::Char(ch)
                    if !key.modifiers.intersects(Mods::CONTROL | Mods::ALT) && !ch.is_control() =>
                {
                    self.sidebar.query.push(ch);
                    self.sidebar.index = 0;
                }
                Code::Backspace if !key.modifiers.intersects(Mods::CONTROL | Mods::ALT) => {
                    self.sidebar.query.pop();
                    self.sidebar.index = 0;
                }
                Code::Up => self.sidebar.index = self.sidebar.index.saturating_sub(1),
                Code::Down => {
                    self.sidebar.index = (self.sidebar.index + 1).min(
                        self.sidebar
                            .rows(fleet, &self.steering)
                            .len()
                            .saturating_sub(1),
                    );
                }
                _ => {}
            },
            Focus::Context => {}
        }
        vec![]
    }

    fn side_enter(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let target = self
            .sidebar
            .rows(fleet, &self.steering)
            .get(self.sidebar.index)
            .map(|row| row.target.clone());
        let Some(target) = target else {
            return vec![];
        };
        match target {
            Target::Thread(key) => return self.open(&key, fleet),
            Target::Heading => {}
            Target::Env(env) => {
                if self.active().is_none() && self.env != env {
                    self.env = env;
                    return vec![Effect::Restore];
                }
                let target = Target::Env(env);
                if !self.sidebar.folded.remove(&target) {
                    self.sidebar.folded.insert(target);
                }
            }
            Target::Repo(env, repo) => {
                let target = Target::Repo(env, repo);
                if !self.sidebar.folded.remove(&target) {
                    self.sidebar.folded.insert(target);
                }
            }
        }
        vec![]
    }

    fn page(&mut self, up: bool, amount: usize, fleet: &FleetState) -> Vec<Effect> {
        if up {
            self.scroll = (self.scroll + amount).min(self.geometry.max_scroll);
            if self.scroll == self.geometry.max_scroll
                && let Some(key) = self.active()
                && fleet
                    .thread(key)
                    .is_some_and(viz_client::ThreadView::has_more_older)
            {
                return vec![Effect::Older(key.clone())];
            }
        } else {
            self.scroll = self.scroll.saturating_sub(amount);
        }
        vec![]
    }

    fn command(&mut self, command: Command, fleet: &FleetState) -> Vec<Effect> {
        match command {
            Command::Tab(index) => {
                let previous = self.active().cloned();
                if self.tabs.select_index(index).is_some() {
                    return self.switched(previous.as_ref(), fleet);
                }
            }
            Command::Newline => {
                self.composer.insert_newline();
                return self.composer_changed(fleet);
            }
            Command::PageUp | Command::PageDown => {
                return self.page(
                    command == Command::PageUp,
                    usize::from(self.geometry.area.height / 2),
                    fleet,
                );
            }
            Command::Shared(action) => return self.action(action, fleet),
            Command::Subagents => return self.open_subagents(fleet),
            Command::JumpToParent => return self.jump_to_parent(fleet),
            Command::ToggleArchived => return self.toggle_archived(),
        }
        vec![]
    }

    pub(crate) fn current_target(&self) -> DraftTarget {
        self.active().map_or_else(
            || DraftTarget::New(self.env.clone()),
            |key| DraftTarget::Thread(key.clone()),
        )
    }
}

fn connected(fleet: &FleetState, env: &EnvId) -> bool {
    fleet.env(env).is_some_and(EnvState::is_connected)
}
