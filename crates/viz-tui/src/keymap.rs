//! Keyboard bindings: a handful of direct chords plus `ctrl+x` leader keys, so
//! readline editing chords stay available inside the prompt.

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::actions::Action;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Shared(Action),
    Tab(usize),
    Newline,
    PageUp,
    PageDown,
    Subagents,
    JumpToParent,
    ToggleArchived,
}
use Command::{JumpToParent, Newline, PageDown, PageUp, Shared, Subagents, Tab, ToggleArchived};

impl Command {
    pub fn title(self) -> String {
        match self {
            Shared(action) => action.spec().title.to_owned(),
            Tab(index) => format!("Tab {}", index + 1),
            Newline => "New line".into(),
            PageUp => "Scroll up".into(),
            PageDown => "Scroll down".into(),
            Subagents => "Subagents".into(),
            JumpToParent => "Parent thread".into(),
            ToggleArchived => "Toggle archived threads".into(),
        }
    }

    /// Palette and help section, in display order.
    pub const fn group(self) -> Group {
        match self {
            Shared(action) => match action {
                Action::OpenModelPicker
                | Action::OpenThinkingPicker
                | Action::CycleThinking
                | Action::OpenOptionsPicker
                | Action::RefreshCatalog => Group::Model,
                Action::NewThread
                | Action::NewThreadIn
                | Action::SwitchThread
                | Action::SearchThreads
                | Action::OpenWorktreePicker => Group::Threads,
                Action::SubmitPrompt
                | Action::StopTurn
                | Action::EditInEditor
                | Action::AttachFile
                | Action::DetachFile
                | Action::AnswerQuestion
                | Action::DeclineQuestion => Group::Prompt,
                Action::RenameThread
                | Action::ArchiveThread
                | Action::UnarchiveThread
                | Action::ToggleUnread
                | Action::DeleteThread
                | Action::ForkThread => Group::Thread,
                Action::LoadOlder
                | Action::ToggleExpanded
                | Action::CloseTab
                | Action::CloseOtherTabs
                | Action::NextTab
                | Action::PrevTab
                | Action::ToggleSidebar
                | Action::ToggleContextPanel => Group::View,
                Action::OpenUsage
                | Action::OpenCommandPalette
                | Action::OpenKeybindings
                | Action::Quit => Group::App,
            },
            Newline => Group::Prompt,
            Subagents | JumpToParent => Group::Thread,
            Tab(_) | PageUp | PageDown | ToggleArchived => Group::View,
        }
    }

    /// The first chord bound to this command.
    pub fn hint(self) -> &'static str {
        BINDINGS
            .iter()
            .find(|binding| binding.command == self)
            .map_or("", |binding| binding.hint)
    }
}

/// Section of the command palette and keybinding list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Threads,
    Model,
    Prompt,
    Thread,
    View,
    App,
}

impl Group {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Threads => "Threads",
            Self::Model => "Model",
            Self::Prompt => "Prompt",
            Self::Thread => "This thread",
            Self::View => "View",
            Self::App => "App",
        }
    }
}

/// How a binding is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    Key(Code, Mods),
    /// `ctrl+x`, released, then this key.
    Leader(Code),
}

#[derive(Debug)]
pub struct Binding {
    pub chord: Chord,
    pub hint: &'static str,
    pub command: Command,
}

const fn key(code: Code, modifiers: Mods, hint: &'static str, command: Command) -> Binding {
    Binding {
        chord: Chord::Key(code, modifiers),
        hint,
        command,
    }
}

const fn ctrl(ch: char, hint: &'static str, action: Action) -> Binding {
    key(Code::Char(ch), Mods::CONTROL, hint, Shared(action))
}

const fn leader(code: Code, hint: &'static str, command: Command) -> Binding {
    Binding {
        chord: Chord::Leader(code),
        hint,
        command,
    }
}

const fn then(ch: char, hint: &'static str, action: Action) -> Binding {
    leader(Code::Char(ch), hint, Shared(action))
}

pub static BINDINGS: &[Binding] = &[
    ctrl('p', "ctrl+p", Action::OpenCommandPalette),
    ctrl('o', "ctrl+o", Action::SwitchThread),
    ctrl('t', "ctrl+t", Action::CycleThinking),
    key(
        Code::Enter,
        Mods::NONE,
        "enter",
        Shared(Action::SubmitPrompt),
    ),
    key(Code::Enter, Mods::SHIFT, "shift+enter", Newline),
    key(Code::Enter, Mods::ALT, "alt+enter", Newline),
    key(Code::Char('j'), Mods::CONTROL, "ctrl+j", Newline),
    key(Code::Esc, Mods::NONE, "esc esc", Shared(Action::StopTurn)),
    key(Code::PageUp, Mods::NONE, "pgup", PageUp),
    key(Code::PageDown, Mods::NONE, "pgdn", PageDown),
    key(
        Code::Tab,
        Mods::CONTROL,
        "ctrl+tab",
        Shared(Action::NextTab),
    ),
    key(Code::Down, Mods::ALT, "alt+down", Shared(Action::NextTab)),
    key(Code::Up, Mods::ALT, "alt+up", Shared(Action::PrevTab)),
    then('n', "ctrl+x n", Action::NewThread),
    leader(Code::Char('N'), "ctrl+x N", Shared(Action::NewThreadIn)),
    then('l', "ctrl+x l", Action::SwitchThread),
    then('m', "ctrl+x m", Action::OpenModelPicker),
    then('t', "ctrl+x t", Action::OpenThinkingPicker),
    then('a', "ctrl+x a", Action::AnswerQuestion),
    then('f', "ctrl+x f", Action::SearchThreads),
    then('e', "ctrl+x e", Action::EditInEditor),
    then('x', "ctrl+x x", Action::ToggleExpanded),
    then('r', "ctrl+x r", Action::RenameThread),
    then('y', "ctrl+x y", Action::ForkThread),
    then('w', "ctrl+x w", Action::CloseTab),
    then('b', "ctrl+x b", Action::ToggleContextPanel),
    then('s', "ctrl+x s", Action::ToggleSidebar),
    then('u', "ctrl+x u", Action::OpenUsage),
    leader(Code::Down, "ctrl+x down", Subagents),
    leader(Code::Up, "ctrl+x up", JumpToParent),
    then('?', "ctrl+x ?", Action::OpenKeybindings),
    then('q', "ctrl+x q", Action::Quit),
    ctrl('q', "ctrl+q", Action::Quit),
    leader(Code::Char('1'), "ctrl+x 1", Tab(0)),
    leader(Code::Char('2'), "ctrl+x 2", Tab(1)),
    leader(Code::Char('3'), "ctrl+x 3", Tab(2)),
    leader(Code::Char('4'), "ctrl+x 4", Tab(3)),
    leader(Code::Char('5'), "ctrl+x 5", Tab(4)),
    leader(Code::Char('6'), "ctrl+x 6", Tab(5)),
    leader(Code::Char('7'), "ctrl+x 7", Tab(6)),
    leader(Code::Char('8'), "ctrl+x 8", Tab(7)),
    leader(Code::Char('9'), "ctrl+x 9", Tab(8)),
];

fn command_for(chord: Chord) -> Option<Command> {
    BINDINGS
        .iter()
        .find(|binding| binding.chord == chord)
        .map(|binding| binding.command)
}

pub fn is_leader(key: KeyEvent) -> bool {
    key.code == Code::Char('x') && key.modifiers == Mods::CONTROL
}

pub fn lookup(key: KeyEvent) -> Option<Command> {
    command_for(Chord::Key(key.code, key.modifiers))
}

/// Resolves the key typed after the leader. Holding ctrl through the second
/// key works too.
pub fn lookup_leader(key: KeyEvent) -> Option<Command> {
    if key.modifiers.contains(Mods::ALT) {
        return None;
    }
    let code = match key.code {
        Code::Char(ch) if key.modifiers.contains(Mods::SHIFT) => {
            Code::Char(ch.to_ascii_uppercase())
        }
        code => code,
    };
    command_for(Chord::Leader(code))
}
