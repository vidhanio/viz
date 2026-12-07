//! Every shortcut the app binds, in one table.
//!
//! Key handlers ask the table ([`Bind::matches`], [`jump_digit`]); keycaps,
//! tooltips, and palette hints come from it ([`Bind::keycaps`],
//! [`Bind::label`]). Precedence and context guards stay in the app's key
//! handler. `mod` is ⌘ on macOS and Ctrl elsewhere.

use rune::{Chord, ChordKey, ChordMod, KeyEvent, Shortcut, Tx};

/// A keyboard shortcut the app responds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    /// Toggle the command palette.
    Palette,
    /// Toggle the Home project picker.
    HomeProjectPicker,
    /// Toggle the sidebar.
    Sidebar,
    /// Toggle the right-hand inspector pane.
    Inspector,
    /// Start a new thread.
    NewThread,
    /// Start a new thread without a project.
    NewThreadWithoutProject,
    /// Go back in selection history.
    Back,
    /// Go forward in selection history.
    Forward,
    /// Stop the running turn.
    Stop,
    /// Toggle the model picker.
    ModelPicker,
    /// Jump to the Nth sidebar thread (`mod+1` through `mod+9`).
    JumpToThread,
    /// Rename the selected thread.
    Rename,
}

/// A bind's action chord plus the `rune::Chord` syntax used for its keycaps.
struct Binding {
    chord: Chord,
    spec: &'static str,
}

impl Bind {
    /// The chord this bind listens for and its keycap syntax.
    /// [`Self::JumpToThread`] names its first digit; [`jump_digit`] matches all
    /// nine.
    const fn binding(self) -> Binding {
        match self {
            Self::Palette => Binding {
                chord: Chord::new(ChordKey::Char('k')).with(ChordMod::Primary),
                spec: "mod+k",
            },
            Self::HomeProjectPicker => Binding {
                chord: Chord::new(ChordKey::Char('p'))
                    .with(ChordMod::Primary)
                    .with(ChordMod::Shift),
                spec: "mod+shift+p",
            },
            Self::Sidebar => Binding {
                chord: Chord::new(ChordKey::Char('b')).with(ChordMod::Primary),
                spec: "mod+b",
            },
            Self::Inspector => Binding {
                chord: Chord::new(ChordKey::Char('b'))
                    .with(ChordMod::Primary)
                    .with(ChordMod::Alt),
                spec: "mod+alt+b",
            },
            Self::NewThread => Binding {
                chord: Chord::new(ChordKey::Char('n')).with(ChordMod::Primary),
                spec: "mod+n",
            },
            Self::NewThreadWithoutProject => Binding {
                chord: Chord::new(ChordKey::Char('n'))
                    .with(ChordMod::Primary)
                    .with(ChordMod::Alt),
                spec: "mod+alt+n",
            },
            Self::Back => Binding {
                chord: Chord::new(ChordKey::Char('[')).with(ChordMod::Primary),
                spec: "mod+[",
            },
            Self::Forward => Binding {
                chord: Chord::new(ChordKey::Char(']')).with(ChordMod::Primary),
                spec: "mod+]",
            },
            Self::Stop => Binding {
                chord: Chord::new(ChordKey::Char('.')).with(ChordMod::Primary),
                spec: "mod+.",
            },
            Self::ModelPicker => Binding {
                chord: Chord::new(ChordKey::Char('/')).with(ChordMod::Primary),
                spec: "mod+/",
            },
            Self::JumpToThread => Binding {
                chord: Chord::new(ChordKey::Char('1')).with(ChordMod::Primary),
                spec: "mod+1",
            },
            Self::Rename => Binding {
                chord: Chord::new(ChordKey::Function(2)),
                spec: "f2",
            },
        }
    }

    /// Whether `ev` is exactly this chord (no extra modifiers), following the
    /// user's keyboard layout.
    #[must_use]
    pub fn matches(self, ev: &KeyEvent, tx: &Tx) -> bool {
        self.binding().chord.matches_tx(ev, tx)
    }

    /// Platform keycaps, modifiers first (`["⌘", "K"]`, `["Ctrl", "K"]`).
    #[must_use]
    pub fn keycaps(self) -> Vec<String> {
        let mut caps = self
            .binding()
            .spec
            .parse::<Shortcut>()
            .map_or_else(|_| Vec::new(), |shortcut| shortcut.menu_keycaps());
        if self == Self::JumpToThread
            && let Some(key) = caps.last_mut()
        {
            "1–9".clone_into(key);
        }
        caps
    }

    /// Tooltip text (`⌘K` on macOS, `Ctrl+K` elsewhere).
    #[must_use]
    pub fn label(self) -> String {
        self.keycaps()
            .join(if cfg!(target_os = "macos") { "" } else { "+" })
    }
}

/// The 0-based sidebar index `ev` jumps to, for `mod+1` through `mod+9`.
#[must_use]
pub fn jump_digit(ev: &KeyEvent, tx: &Tx) -> Option<usize> {
    const DIGITS: [Chord; 9] = [
        Chord::new(ChordKey::Char('1')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('2')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('3')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('4')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('5')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('6')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('7')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('8')).with(ChordMod::Primary),
        Chord::new(ChordKey::Char('9')).with(ChordMod::Primary),
    ];
    DIGITS.iter().position(|chord| chord.matches_tx(ev, tx))
}
