//! The app's keyboard chords in one table, so keycaps, tooltips, and palette
//! hints all derive from the same definition. Matching stays in `main.rs`'s
//! key handler; this is what the user is shown.

use rune::Shortcut;

/// A keyboard chord the app responds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chord {
    /// Toggle the command palette.
    Palette,
    /// Toggle the sidebar.
    Sidebar,
    /// Toggle the right-hand inspector pane.
    Inspector,
    /// Start a new thread.
    NewThread,
    /// Start a new thread without a project.
    NewThreadWithoutProject,
    /// Stop the running turn.
    Stop,
    /// Toggle the model picker.
    ModelPicker,
    /// Queue the draft instead of sending or steering.
    Queue,
    /// Jump to the Nth sidebar thread.
    JumpToThread,
    /// Rename the selected thread.
    Rename,
}

impl Chord {
    /// Accelerator in `rune::Shortcut` syntax (`mod` is ⌘ on macOS, Ctrl
    /// elsewhere).
    const fn accelerator(self) -> &'static str {
        match self {
            Self::Palette => "mod+k",
            Self::Sidebar => "mod+b",
            Self::Inspector => "mod+alt+b",
            Self::NewThread => "mod+n",
            Self::NewThreadWithoutProject => "mod+alt+n",
            Self::Stop => "mod+.",
            Self::ModelPicker => "mod+/",
            Self::Queue => "mod+enter",
            Self::JumpToThread => "mod+1",
            Self::Rename => "f2",
        }
    }

    /// Platform keycaps, modifiers first (`["⌘", "K"]`, `["Ctrl", "K"]`).
    #[must_use]
    pub fn keycaps(self) -> Vec<String> {
        let mut caps = self
            .accelerator()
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
