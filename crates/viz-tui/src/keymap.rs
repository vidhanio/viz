use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::actions::Action::{
    self, AttachFile, CloseTab, DetachFile, EditInEditor, LoadOlder, NewThread, NextTab,
    OpenCommandPalette, OpenHarnessPicker, OpenKeybindings, OpenModelPicker, OpenOptionsPicker,
    OpenThinkingPicker, Quit, RefreshCatalog, StopTurn, SubmitPrompt, ToggleContextPanel,
    ToggleExpanded, ToggleSidebar,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Shared(Action),
    Tab(usize),
    Newline,
    PageUp,
    PageDown,
}
use Command::{Newline, PageDown, PageUp, Shared, Tab};
#[derive(Debug)]
pub struct Binding {
    pub code: Code,
    pub modifiers: Mods,
    pub hint: &'static str,
    pub command: Command,
}
impl Binding {
    const fn new(code: Code, modifiers: Mods, hint: &'static str, command: Command) -> Self {
        Self {
            code,
            modifiers,
            hint,
            command,
        }
    }

    pub fn title(&self) -> String {
        match self.command {
            Shared(action) => action.spec().title.to_owned(),
            Tab(index) => format!("Switch to tab {}", index + 1),
            Newline => "Insert newline".into(),
            PageUp => "Scroll up".into(),
            PageDown => "Scroll down".into(),
        }
    }

    pub fn group(&self) -> &'static str {
        if let Shared(action) = self.command {
            action.spec().category.title()
        } else {
            "Navigation"
        }
    }
}
const fn ctrl(ch: char, hint: &'static str, action: Action) -> Binding {
    Binding::new(Code::Char(ch), Mods::CONTROL, hint, Shared(action))
}
pub static ACTIONS: &[Binding] = &[
    ctrl('p', "Ctrl+P", OpenCommandPalette),
    Binding::new(Code::F(1), Mods::NONE, "F1", Shared(OpenKeybindings)),
    ctrl('n', "Ctrl+N", NewThread),
    ctrl('b', "Ctrl+B", ToggleSidebar),
    ctrl(']', "Ctrl+]", ToggleContextPanel),
    ctrl('w', "Ctrl+W", CloseTab),
    Binding::new(Code::Tab, Mods::CONTROL, "Ctrl+Tab", Shared(NextTab)),
    ctrl('g', "Ctrl+G", EditInEditor),
    ctrl('l', "Ctrl+L", LoadOlder),
    ctrl('e', "Ctrl+E", ToggleExpanded),
    Binding::new(Code::Enter, Mods::NONE, "Enter", Shared(SubmitPrompt)),
    Binding::new(Code::Enter, Mods::SHIFT, "Shift+Enter", Newline),
    Binding::new(Code::Enter, Mods::ALT, "Alt+Enter", Newline),
    Binding::new(Code::Esc, Mods::NONE, "Esc", Shared(StopTurn)),
    Binding::new(Code::PageUp, Mods::NONE, "PgUp", PageUp),
    Binding::new(Code::PageDown, Mods::NONE, "PgDn", PageDown),
    ctrl('q', "Ctrl+Q", Quit),
    Binding::new(Code::Char('m'), Mods::ALT, "Alt+M", Shared(OpenModelPicker)),
    Binding::new(
        Code::Char('t'),
        Mods::ALT,
        "Alt+T",
        Shared(OpenThinkingPicker),
    ),
    Binding::new(
        Code::Char('h'),
        Mods::ALT,
        "Alt+H",
        Shared(OpenHarnessPicker),
    ),
    Binding::new(
        Code::Char('o'),
        Mods::ALT,
        "Alt+O",
        Shared(OpenOptionsPicker),
    ),
    Binding::new(Code::Char('r'), Mods::ALT, "Alt+R", Shared(RefreshCatalog)),
    Binding::new(Code::Char('a'), Mods::ALT, "Alt+A", Shared(AttachFile)),
    Binding::new(Code::Char('d'), Mods::ALT, "Alt+D", Shared(DetachFile)),
    Binding::new(Code::Char('1'), Mods::ALT, "Alt+1", Tab(0)),
    Binding::new(Code::Char('2'), Mods::ALT, "Alt+2", Tab(1)),
    Binding::new(Code::Char('3'), Mods::ALT, "Alt+3", Tab(2)),
    Binding::new(Code::Char('4'), Mods::ALT, "Alt+4", Tab(3)),
    Binding::new(Code::Char('5'), Mods::ALT, "Alt+5", Tab(4)),
    Binding::new(Code::Char('6'), Mods::ALT, "Alt+6", Tab(5)),
    Binding::new(Code::Char('7'), Mods::ALT, "Alt+7", Tab(6)),
    Binding::new(Code::Char('8'), Mods::ALT, "Alt+8", Tab(7)),
    Binding::new(Code::Char('9'), Mods::ALT, "Alt+9", Tab(8)),
];
pub fn lookup(mut key: KeyEvent) -> Option<Command> {
    // Crossterm decodes legacy ASCII GS (Ctrl+]) as Ctrl+5.
    if key.modifiers == Mods::CONTROL && key.code == Code::Char('5') {
        key.code = Code::Char(']');
    }
    ACTIONS
        .iter()
        .find(|binding| binding.modifiers == key.modifiers && binding.code == key.code)
        .map(|binding| binding.command)
}
