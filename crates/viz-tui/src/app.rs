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
    EnvId, FleetState, Tabs, ThreadKey,
    actions::Action,
    protocol::{RequestId, ThreadStatus},
    theme::{Roles, Scheme},
};

use crate::{
    Effect, Msg,
    dialog::{Choice, Dialog, DialogStack, Form},
    keymap::{self, Command},
    sidebar::{Sidebar, Target},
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
    geometry: crate::Geometry,
    pub(crate) scroll: usize,

    pub(crate) notice: String,
    answered: Option<(ThreadKey, RequestId)>,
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
            geometry: crate::Geometry::default(),
            scroll: 0,

            notice: String::new(),
            answered: None,
        };
        app.restore("");
        app
    }

    pub(crate) const fn active(&self) -> Option<&ThreadKey> {
        self.tabs.active()
    }

    pub(crate) fn busy(&self, fleet: &FleetState) -> bool {
        self.active().is_some_and(|key| {
            fleet.summary(key).is_some_and(|summary| {
                matches!(
                    summary.status,
                    ThreadStatus::Working | ThreadStatus::WaitingQuestion
                )
            }) || fleet
                .thread(key)
                .is_some_and(|view| view.detail().running_turn.is_some())
        })
    }

    fn restore(&mut self, text: &str) {
        let mut area = TextArea::default();
        area.set_cursor_line_style(Style::default());
        area.set_cursor_style(Style::new().bg(self.roles.accent).fg(self.roles.on_accent));
        area.set_selection_style(Style::new().bg(self.roles.selected));
        area.set_placeholder_text("Ask anything…");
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
        self.answered = None;
        vec![Effect::Restore]
    }

    fn open(&mut self, key: ThreadKey) -> Vec<Effect> {
        let opened = self.tabs.open_or_focus(&key);
        let mut effects = self.switched();
        if opened {
            effects.push(Effect::Open(key));
        }
        effects
    }

    fn refresh(&mut self, fleet: &FleetState) {
        self.sidebar.steering = self
            .active()
            .filter(|_| {
                self.busy(fleet) && self.composer.lines().iter().any(|line| !line.is_empty())
            })
            .cloned();
        let pending = self.active().and_then(|key| {
            fleet
                .thread(key)?
                .detail()
                .pending_question
                .as_ref()
                .map(|question| (key.clone(), question.clone()))
        });
        if let Some(Dialog::Form(form)) = self.dialogs.top() {
            if pending.as_ref().is_some_and(|(key, question)| {
                key == &form.key && question.id() == form.question.id()
            }) {
                return;
            }
            self.dialogs.pop();
        }
        if self.dialogs.top().is_none()
            && let Some((key, question)) = pending
            && self.answered.as_ref() != Some(&(key.clone(), question.id().clone()))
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
            Msg::Open(key) => return self.open(key),
            Msg::Restore(text) => self.restore(&text),
            Msg::Edited(text) => {
                self.restore(&text);
                return vec![Effect::Save(text)];
            }
            Msg::Notice(text) => {
                self.notice = text;
                self.answered = None;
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

    fn paste(&mut self, text: &str) -> Vec<Effect> {
        match self.dialogs.current() {
            Some(Dialog::Form(form)) => {
                form.values.append_text(form.index, text);
            }
            Some(Dialog::Picker(select)) => {
                select.query.push_str(text);
                select.filter();
            }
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
                select.selected = index;
                return self.key(KeyEvent::new(Code::Enter, Mods::NONE), fleet);
            }
            (Some(Dialog::Form(form)), Some(Hit::Field(index))) => form.index = index,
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
            (None, Some(Hit::Open(key))) => return self.open(key),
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
                if let Some(answer) = form.key(key) {
                    let id = form.question.id().clone();
                    let thread = form.key.clone();
                    self.answered = Some((thread.clone(), id.clone()));
                    self.dialogs.pop();
                    return vec![Effect::Answer(thread, id, answer)];
                }
                return vec![];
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
                return match choice {
                    Choice::Open(thread) => self.open(thread),
                    Choice::Run(command) => self.command(command, fleet),
                };
            }
            None => {}
        }
        vec![]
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
                    self.sidebar.index = (self.sidebar.index + 1)
                        .min(self.sidebar.rows(fleet).len().saturating_sub(1));
                }
                _ => {}
            },
            Focus::Composer | Focus::Context => {}
        }
        vec![]
    }

    fn side_enter(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if let Some(row) = self.sidebar.rows(fleet).get(self.sidebar.index) {
            match &row.target {
                Target::Thread(key) => return self.open(key.clone()),
                Target::Heading => {}
                target @ (Target::Env(_) | Target::Repo(..)) => {
                    if let Target::Env(env) = target
                        && self.active().is_none()
                        && self.env != *env
                    {
                        self.env = env.clone();
                        return vec![Effect::Restore];
                    }
                    if !self.sidebar.folded.remove(target) {
                        self.sidebar.folded.insert(target.clone());
                    }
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
            Action::OpenKeybindings => self.dialogs.push(Dialog::picker("Keybindings", None)),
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
                    let mut effects = self.switched();
                    effects.push(Effect::Close(key));
                    return effects;
                }
            }
            Action::SubmitPrompt => {
                if self
                    .composer
                    .lines()
                    .iter()
                    .any(|line| !line.trim().is_empty())
                {
                    self.scroll = 0;
                    return vec![
                        active.map_or_else(|| Effect::Launch(self.env.clone()), Effect::Send),
                    ];
                }
            }
            Action::NewThread => return vec![Effect::Launch(self.env.clone())],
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
        if action == Action::ToggleSidebar {
            self.focus = if self.focus == Focus::Sidebar {
                Focus::Composer
            } else {
                if (110..140).contains(&self.geometry.area.width) {
                    self.context = Some(false);
                }
                Focus::Sidebar
            };
        } else if self.geometry.area.width < 110 {
            self.focus = if self.focus == Focus::Context {
                Focus::Composer
            } else {
                Focus::Context
            };
        } else {
            self.focus = Focus::Composer;
            self.context = Some(!self.context.unwrap_or(self.geometry.area.width >= 168));
        }
    }
}
