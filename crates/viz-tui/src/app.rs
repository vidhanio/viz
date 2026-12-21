use std::collections::{BTreeMap, BTreeSet};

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
    EnvId, EnvState, FleetState, Tabs, ThreadKey,
    actions::Action,
    protocol::{QuestionAnswer, SendOutcome, ThreadStatus, TurnId},
    theme::{Roles, Scheme},
};

use crate::{
    Effect, LaunchOrigin, Msg,
    dialog::{Choice, Dialog, DialogStack, Form},
    keymap::{self, Command},
    sidebar::{Sidebar, Target},
    view::dock_visible,
};

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub enum Focus {
    #[default]
    Composer,
    Sidebar,
    Context,
}

#[derive(Debug, Clone)]
pub enum Hit {
    Open(ThreadKey),
    Side(usize),
    Filter,
    Pick(usize),
    Field(usize),
    Composer,
}

#[derive(Debug)]
pub struct App {
    pub(crate) tabs: Tabs,
    pub(crate) env: EnvId,
    pub(crate) roles: Roles<Color>,
    pub(crate) composer: TextArea<'static>,
    pub(crate) dialogs: DialogStack,
    pub(crate) sidebar: Sidebar,
    pub(crate) focus: Focus,
    pub(crate) context: Option<bool>,
    pub(crate) sidebar_dock: Option<bool>,
    geometry: crate::Geometry,
    pub(crate) scroll: usize,
    pub(crate) notice: String,
    suppressed: BTreeSet<(ThreadKey, String)>,
    in_flight: BTreeSet<ThreadKey>,
    launching: Option<LaunchOrigin>,
    pub(crate) steering: BTreeMap<ThreadKey, TurnId>,
}

impl App {
    #[must_use]
    pub fn new(env: EnvId, scheme: &Scheme) -> Self {
        let roles = Roles::derive(scheme);
        let canvas = roles.canvas;
        let roles = roles.map(&|color| {
            let [red, green, blue] = color.flatten(canvas).to_srgb8();
            Color::Rgb(red, green, blue)
        });
        let mut app = Self {
            env,
            roles,
            tabs: Tabs::new(),
            composer: TextArea::default(),
            dialogs: DialogStack::default(),
            sidebar: Sidebar::default(),
            focus: Focus::Composer,
            context: None,
            sidebar_dock: None,
            geometry: crate::Geometry::default(),
            scroll: 0,
            notice: String::new(),
            suppressed: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            launching: None,
            steering: BTreeMap::new(),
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
        area.set_cursor_style(Style::new().bg(self.roles.accent).fg(self.roles.on_accent));
        area.set_selection_style(Style::new().bg(self.roles.selected));
        area.set_placeholder_style(Style::new().fg(self.roles.muted));
        area.set_wrap_mode(WrapMode::Word);
        area.insert_str(text);
        self.composer = area;
    }

    fn switched(&mut self) -> Vec<Effect> {
        if let Some(key) = self.active() {
            self.env = key.env.clone();
        }
        self.focus = Focus::Composer;
        self.scroll = 0;
        vec![Effect::Restore]
    }

    fn open(&mut self, key: ThreadKey, fleet: &FleetState) -> Vec<Effect> {
        let opened = self.tabs.open_or_focus(&key);
        let mut effects = self.switched();
        if opened || fleet.thread(&key).is_none() {
            effects.push(Effect::Open(key));
        }
        effects
    }

    fn refresh(&mut self, fleet: &FleetState) {
        self.reap_steering(fleet);
        self.sync_form(fleet);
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

    fn sync_form(&mut self, fleet: &FleetState) {
        let pending = self.active().and_then(|key| {
            fleet
                .thread(key)?
                .detail()
                .pending_question
                .as_ref()
                .map(|question| (key.clone(), question.clone()))
        });
        if let Some(Dialog::Form(form)) = self.dialogs.top() {
            if pending
                .as_ref()
                .is_some_and(|(key, question)| key == &form.key && question.id() == form.id())
            {
                return;
            }
            self.dialogs.pop();
        }
        if self.dialogs.top().is_none()
            && let Some((key, question)) = pending
            && !self
                .suppressed
                .contains(&(key.clone(), question.id().to_string()))
        {
            self.dialogs.push(Dialog::Form(Form::new(key, question)));
        }
    }

    #[must_use]
    pub fn reduce(&mut self, msg: Msg, fleet: &FleetState) -> Vec<Effect> {
        match msg {
            Msg::Rendered(geometry) => {
                self.scroll = self.scroll.min(geometry.max_scroll);
                if geometry.area.width >= 110 && self.focus == Focus::Context {
                    self.focus = Focus::Composer;
                }
                self.geometry = geometry;
            }
            Msg::Refresh => self.refresh(fleet),
            Msg::Open(key) => return self.open(key, fleet),
            Msg::Restore(text) => self.restore(&text),
            Msg::Edited(text) => {
                self.restore(&text);
                return vec![Effect::Save(text)];
            }
            Msg::Notice(text) => self.notice = text,
            Msg::StartupLaunch => return self.startup_launch(),
            Msg::Answered {
                key,
                request_id,
                outcome,
            } => return self.answered(&key, &request_id, outcome),
            Msg::Sent { key, outcome, .. } => return self.sent(&key, outcome),
            Msg::Launched { result, .. } => {
                self.launching = None;
                match result {
                    Ok(key) => return self.open(key, fleet),
                    Err(error) => self.notice = format!("new thread: {error}"),
                }
            }
            Msg::Input(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                self.notice.clear();
                return self.key(key, fleet);
            }
            Msg::Input(Event::Paste(text)) => return self.paste(&text),
            Msg::Input(Event::Mouse(mouse)) => {
                if mouse.kind == Mouse::Down(MouseButton::Left) {
                    let pos = Position::new(mouse.column, mouse.row);
                    return self.click(pos, fleet);
                }
                if matches!(mouse.kind, Mouse::ScrollUp | Mouse::ScrollDown) {
                    return self.wheel(mouse.kind == Mouse::ScrollUp, fleet);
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
                self.notice = format!("answer: {error}");
            }
        }
        vec![]
    }

    fn sent(&mut self, key: &ThreadKey, outcome: Result<SendOutcome, String>) -> Vec<Effect> {
        self.in_flight.remove(key);
        match outcome {
            Ok(SendOutcome::Steering { turn_id }) => {
                self.steering.insert(key.clone(), turn_id);
                if self.active() == Some(key) {
                    self.notice = "◆ Steering current turn".into();
                }
            }
            Ok(SendOutcome::Started(_)) => {}
            Err(error) => self.notice = format!("send failed: {error}"),
        }
        vec![]
    }

    fn paste(&mut self, text: &str) -> Vec<Effect> {
        match self.dialogs.current() {
            Some(Dialog::Form(form)) => {
                if self.geometry.form_safe != Some(false) {
                    let _changed = form.paste(text);
                }
            }
            Some(Dialog::Picker(select)) => select.append_query(text),
            Some(Dialog::Help(select)) => select.append_query(text),
            None => match self.focus {
                Focus::Composer => {
                    self.composer.insert_str(text);
                    return self.save();
                }
                Focus::Sidebar => {
                    self.sidebar.query.push_str(text);
                    self.sidebar.index = 0;
                }
                Focus::Context => {}
            },
        }
        vec![]
    }

    fn wheel(&mut self, up: bool, fleet: &FleetState) -> Vec<Effect> {
        if self.dialogs.top().is_some() || self.focus == Focus::Sidebar {
            let code = if up { Code::Up } else { Code::Down };
            return self.key(KeyEvent::new(code, Mods::NONE), fleet);
        }
        if self.focus == Focus::Composer {
            return self.page(up, 3, fleet);
        }
        Vec::new()
    }

    fn click(&mut self, pos: Position, fleet: &FleetState) -> Vec<Effect> {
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
            (Some(Dialog::Form(form)), Some(Hit::Field(index)))
                if !form.submitting && self.geometry.form_safe != Some(false) =>
            {
                form.index = index.min(form.fields().len().saturating_sub(1));
            }
            (None, Some(Hit::Filter)) => self.focus = Focus::Sidebar,
            (None, Some(Hit::Side(index))) => {
                self.focus = Focus::Sidebar;
                self.sidebar.index = index;
                return self.side_enter(fleet);
            }
            (None, _)
                if self.focus == Focus::Context
                    || self.geometry.area.width < 110 && self.focus == Focus::Sidebar =>
            {
                self.focus = Focus::Composer;
            }
            (None, Some(Hit::Open(key))) => return self.open(key, fleet),
            (None, Some(Hit::Composer)) => self.focus = Focus::Composer,
            _ => {}
        }
        Vec::new()
    }

    fn save(&self) -> Vec<Effect> {
        vec![Effect::Save(self.composer.lines().join("\n"))]
    }

    fn key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        if self.dialogs.top().is_some() {
            return self.dialog_key(key, fleet);
        }
        self.workspace_key(key, fleet)
    }

    fn dialog_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        match self.dialogs.current() {
            Some(Dialog::Form(form)) => {
                if form.submitting {
                    return vec![];
                }
                let clipped = self.geometry.form_safe == Some(false);
                if clipped {
                    let cancel = key.code == Code::Esc
                        || (key.code == Code::Char('c') && key.modifiers == Mods::CONTROL);
                    if cancel {
                        form.mark_submitting();
                        let id = form.id().clone();
                        let thread = form.key.clone();
                        return vec![Effect::Answer(thread, id, QuestionAnswer::Cancel)];
                    }
                    return vec![];
                }
                if let Some(answer) = form.key(key) {
                    form.mark_submitting();
                    let id = form.id().clone();
                    let thread = form.key.clone();
                    return vec![Effect::Answer(thread, id, answer)];
                }
                vec![]
            }
            Some(Dialog::Picker(select)) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                let Some(choice) = select.key(key).cloned() else {
                    return vec![];
                };
                self.dialogs.pop();
                match choice {
                    Choice::Open(thread) => self.open(thread, fleet),
                    Choice::Run(command) => self.command(command, fleet),
                }
            }
            Some(Dialog::Help(select)) => {
                if key.code == Code::Esc || key.code == Code::Enter {
                    self.dialogs.pop();
                } else {
                    let _selected = select.key(key);
                }
                vec![]
            }
            None => vec![],
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unbound terminal keys leave the filter unchanged"
    )]
    fn workspace_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        if self.focus != Focus::Composer && key.code == Code::Esc {
            self.focus = Focus::Composer;
            return vec![];
        }
        if self.focus == Focus::Sidebar && key.code == Code::Enter {
            return self.side_enter(fleet);
        }
        if let Some(command) = keymap::lookup(key) {
            if self.geometry.area.width < 110
                && self.focus != Focus::Composer
                && !matches!(
                    command,
                    Command::Shared(
                        Action::ToggleSidebar | Action::ToggleContextPanel | Action::Quit
                    )
                )
            {
                return vec![];
            }
            return self.command(command, fleet);
        }
        match self.focus {
            Focus::Composer if self.composer.input(key) => return self.save(),
            Focus::Sidebar => match key.code {
                Code::Char(ch) => {
                    self.sidebar.query.push(ch);
                    self.sidebar.index = 0;
                }
                Code::Backspace => {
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
            Focus::Composer | Focus::Context => {}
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
            Target::Thread(key) => return self.open(key, fleet),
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
                if self.tabs.select_index(index).is_some() {
                    return self.switched();
                }
            }
            Command::Newline => {
                self.composer.insert_newline();
                return self.save();
            }
            Command::PageUp | Command::PageDown => {
                return self.page(
                    command == Command::PageUp,
                    usize::from(self.geometry.area.height / 2),
                    fleet,
                );
            }
            Command::Shared(action) => return self.action(action, fleet),
        }
        vec![]
    }

    fn submit(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if !self
            .composer
            .lines()
            .iter()
            .any(|line| !line.trim().is_empty())
        {
            return vec![];
        }
        if let Some(key) = self.active().cloned() {
            if self.in_flight.contains(&key) {
                self.notice = "send already in progress".into();
                return vec![];
            }
            if !connected(fleet, &key.env) {
                self.notice = format!("send failed: @{} is disconnected", key.env);
                return vec![];
            }
            self.in_flight.insert(key.clone());
            self.scroll = 0;
            vec![Effect::Send(key)]
        } else {
            if self.launching.is_some() {
                self.notice = "new thread launch already in progress".into();
                return vec![];
            }
            if !connected(fleet, &self.env) {
                self.notice = format!("new thread: @{} is disconnected", self.env);
                return vec![];
            }
            self.launching = Some(LaunchOrigin::NewThread);
            self.scroll = 0;
            vec![Effect::LaunchDraft {
                env: self.env.clone(),
                origin: LaunchOrigin::NewThread,
            }]
        }
    }

    fn create_empty_thread(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if self.launching.is_some() {
            self.notice = "new thread launch already in progress".into();
            return vec![];
        }
        if !connected(fleet, &self.env) {
            self.notice = format!("new thread: @{} is disconnected", self.env);
            return vec![];
        }
        self.launching = Some(LaunchOrigin::NewThread);
        vec![Effect::CreateEmptyThread(self.env.clone())]
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only actions bound in ACTIONS can be dispatched"
    )]
    fn action(&mut self, action: Action, fleet: &FleetState) -> Vec<Effect> {
        let active = self.active().cloned();
        match action {
            Action::ToggleContextPanel | Action::ToggleSidebar => self.toggle_panel(action),
            Action::OpenCommandPalette => self
                .dialogs
                .push(Dialog::picker("Command palette", Some(fleet))),
            Action::OpenKeybindings => self.dialogs.push(Dialog::help()),
            Action::Quit => return vec![Effect::Quit],
            Action::EditInEditor => {
                return vec![Effect::Editor(self.composer.lines().join("\n"))];
            }
            Action::NextTab => {
                self.tabs.next();
                return self.switched();
            }
            Action::CloseTab => {
                if let Some(key) = active {
                    self.tabs.close(&key);
                    self.steering.remove(&key);
                    let mut effects = self.switched();
                    effects.push(Effect::Close(key));
                    return effects;
                }
            }
            Action::SubmitPrompt => return self.submit(fleet),
            Action::NewThread => return self.create_empty_thread(fleet),
            Action::StopTurn => {
                if self.busy(fleet)
                    && let Some(key) = active
                {
                    return vec![Effect::Stop(key)];
                }
            }
            Action::LoadOlder => {
                if let Some(key) = active {
                    return vec![Effect::Older(key)];
                }
            }
            _ => {}
        }
        vec![]
    }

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
                self.sidebar_dock = Some(false);
                if self.focus == Focus::Sidebar {
                    self.focus = Focus::Composer;
                }
            } else {
                self.sidebar_dock = Some(true);
                if width < 140 {
                    self.context = Some(false);
                }
            }
        } else if right {
            self.context = Some(false);
        } else {
            self.context = Some(true);
            if width < 140 {
                self.sidebar_dock = Some(false);
            }
        }
    }
}

fn connected(fleet: &FleetState, env: &EnvId) -> bool {
    fleet.env(env).is_some_and(EnvState::is_connected)
}
