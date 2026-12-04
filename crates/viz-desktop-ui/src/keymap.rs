//! Every shortcut the app binds, in one table.
//!
//! Key handlers ask the table ([`Bind::matches`], [`jump_digit`]); keycaps,
//! tooltips, and palette hints come from it ([`Bind::keycaps`],
//! [`Bind::label`]). Precedence and context guards stay in the app's key
//! handler. `mod` is ⌘ on macOS and Ctrl elsewhere.

use std::sync::LazyLock;

use rune::{Chord, KeyEvent, Shortcut, Tx};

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

impl Bind {
    const ALL: [Self; 12] = [
        Self::Palette,
        Self::HomeProjectPicker,
        Self::Sidebar,
        Self::Inspector,
        Self::NewThread,
        Self::NewThreadWithoutProject,
        Self::Back,
        Self::Forward,
        Self::Stop,
        Self::ModelPicker,
        Self::JumpToThread,
        Self::Rename,
    ];

    /// The chord in `rune::Chord` syntax. [`Self::JumpToThread`] names its
    /// first digit; [`jump_digit`] matches all nine.
    const fn spec(self) -> &'static str {
        match self {
            Self::Palette => "mod+k",
            Self::HomeProjectPicker => "mod+shift+p",
            Self::Sidebar => "mod+b",
            Self::Inspector => "mod+alt+b",
            Self::NewThread => "mod+n",
            Self::NewThreadWithoutProject => "mod+alt+n",
            Self::Back => "mod+[",
            Self::Forward => "mod+]",
            Self::Stop => "mod+.",
            Self::ModelPicker => "mod+/",
            Self::JumpToThread => "mod+1",
            Self::Rename => "f2",
        }
    }

    fn chord(self) -> &'static Chord {
        static CHORDS: LazyLock<Vec<Chord>> = LazyLock::new(|| {
            Bind::ALL
                .iter()
                .map(|bind| {
                    bind.spec()
                        .parse()
                        .unwrap_or_else(|error| panic!("keymap {bind:?}: {error}"))
                })
                .collect()
        });
        &CHORDS[self as usize]
    }

    /// Whether `ev` is exactly this chord (no extra modifiers), following the
    /// user's keyboard layout.
    #[must_use]
    pub fn matches(self, ev: &KeyEvent, tx: &Tx) -> bool {
        self.chord().matches_tx(ev, tx)
    }

    /// Platform keycaps, modifiers first (`["⌘", "K"]`, `["Ctrl", "K"]`).
    #[must_use]
    pub fn keycaps(self) -> Vec<String> {
        let mut caps = self
            .spec()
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
    static DIGITS: LazyLock<Vec<Chord>> = LazyLock::new(|| {
        (1..=9)
            .map(|digit| {
                format!("mod+{digit}")
                    .parse()
                    .unwrap_or_else(|error| panic!("keymap digit {digit}: {error}"))
            })
            .collect()
    });
    DIGITS.iter().position(|chord| chord.matches_tx(ev, tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bind_parses_and_sits_at_its_index() {
        for (index, bind) in Bind::ALL.into_iter().enumerate() {
            assert_eq!(bind as usize, index, "{bind:?} is out of order in ALL");
            assert_eq!(*bind.chord(), bind.spec().parse::<Chord>().unwrap());
            assert!(!bind.keycaps().is_empty(), "{bind:?} has no keycaps");
        }
    }
}
