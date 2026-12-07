//! The commands viz runs itself, in one table shared by both clients.
//!
//! A [`CommandSpec`] holds what a command is called (its palette title, slash
//! name, aliases, argument hint, and description) and which [`Surface`]s
//! offer it. Each client keeps one exhaustive `match CommandId` that performs
//! it; nothing here runs a command. Harness slash commands are separate: a
//! viz command shadows a harness command of the same name or alias on a
//! surface that types it.

use viz_protocol::{CommandSource, Shelf, SlashCommand, ThreadSummary};

/// A command viz runs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    New,
    NewScratch,
    Resume,
    Import,
    Search,
    Model,
    Thinking,
    HarnessSettings,
    Worktree,
    Branch,
    Attach,
    Detach,
    Queue,
    Env,
    Name,
    Session,
    Diff,
    Agents,
    Parent,
    Cancel,
    Continue,
    Copy,
    Stop,
    Settle,
    Read,
    Archive,
    Delete,
    AddProject,
    Projects,
    ProjectSettings,
    Sidebar,
    Inspector,
    Hotkeys,
    Quit,
}

/// Where a command is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The terminal client's `/` commands.
    TuiSlash,
    /// The desktop command palette.
    DesktopPalette,
    /// The desktop composer's `/` completion.
    DesktopSlash,
}

impl Surface {
    /// Whether the surface takes typed `/name` commands.
    const fn is_slash(self) -> bool {
        matches!(self, Self::TuiSlash | Self::DesktopSlash)
    }
}

/// How a command is named and described, and where it is offered.
#[derive(Debug)]
pub struct CommandSpec {
    pub id: CommandId,
    /// Imperative title for lists such as the palette ("Settle thread").
    /// [`CommandId::title`] adjusts toggles to the thread's state.
    pub title: &'static str,
    /// Name typed after `/`, when it has one.
    pub slash: Option<&'static str>,
    pub aliases: &'static [&'static str],
    /// The arguments it takes, if any. Completing a command with arguments
    /// waits for them instead of running it.
    pub args: Option<&'static str>,
    pub description: &'static str,
    pub surfaces: &'static [Surface],
}

impl CommandSpec {
    /// Whether the spec is offered on `surface`.
    #[must_use]
    pub fn on(&self, surface: Surface) -> bool {
        self.surfaces.contains(&surface)
    }

    /// Whether `name` is the slash name or an alias.
    #[must_use]
    pub fn named(&self, name: &str) -> bool {
        self.slash
            .is_some_and(|slash| slash.eq_ignore_ascii_case(name))
            || self
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
    }
}

use Surface::{DesktopPalette as PALETTE, DesktopSlash as DESKTOP, TuiSlash as TUI};

const ALL: &[Surface] = &[TUI, PALETTE, DESKTOP];
const TUI_ONLY: &[Surface] = &[TUI];
const PALETTE_ONLY: &[Surface] = &[PALETTE];
const DESKTOP_ONLY: &[Surface] = &[PALETTE, DESKTOP];

/// Every command, in palette and completion order.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::New,
        title: "New thread",
        slash: Some("new"),
        aliases: &["clear"],
        args: None,
        description: "Start a new thread",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::AddProject,
        title: "Add project",
        slash: None,
        aliases: &[],
        args: None,
        description: "Add a folder as a project",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::Projects,
        title: "Browse projects",
        slash: None,
        aliases: &[],
        args: None,
        description: "Browse and manage projects",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::ProjectSettings,
        title: "Project settings",
        slash: None,
        aliases: &[],
        args: None,
        description: "Change this project's settings",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::Resume,
        title: "Switch thread",
        slash: Some("resume"),
        aliases: &["threads"],
        args: None,
        description: "Switch to another thread",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Import,
        title: "Import harness session",
        slash: Some("import"),
        aliases: &[],
        args: None,
        description: "Import a saved harness session",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Search,
        title: "Search transcripts",
        slash: Some("search"),
        aliases: &["find"],
        args: Some("<text>"),
        description: "Search every thread's transcript",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Model,
        title: "Choose model",
        slash: Some("model"),
        aliases: &["harness", "agent"],
        args: None,
        description: "Choose the harness and model",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Thinking,
        title: "Choose thinking level",
        slash: Some("thinking"),
        aliases: &["effort"],
        args: None,
        description: "Choose the thinking level",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::HarnessSettings,
        title: "Harness options",
        slash: Some("settings"),
        aliases: &["options"],
        args: None,
        description: "Change the harness's other options",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Worktree,
        title: "Switch worktree",
        slash: Some("worktree"),
        aliases: &["checkout"],
        args: None,
        description: "Switch, create, or remove a worktree",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Branch,
        title: "Worktree from branch",
        slash: Some("branch"),
        aliases: &["branches"],
        args: None,
        description: "Create a worktree from a local or remote branch",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Attach,
        title: "Attach file",
        slash: Some("attach"),
        aliases: &[],
        args: Some("<path>"),
        description: "Attach a local file to the next prompt",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Detach,
        title: "Remove attachment",
        slash: Some("detach"),
        aliases: &[],
        args: None,
        description: "Remove a pending attachment",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Queue,
        title: "Edit queue",
        slash: Some("queue"),
        aliases: &["queued", "unqueue"],
        args: None,
        description: "Edit or remove messages waiting for the turn to stop",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Env,
        title: "Switch environment",
        slash: Some("env"),
        aliases: &["environment", "environments"],
        args: None,
        description: "Switch to another environment",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::NewScratch,
        title: "New thread without a project",
        slash: None,
        aliases: &[],
        args: None,
        description: "Start a thread outside any project",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::Sidebar,
        title: "Toggle sidebar",
        slash: None,
        aliases: &[],
        args: None,
        description: "Show or hide the sidebar",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::Inspector,
        title: "Toggle inspector",
        slash: None,
        aliases: &[],
        args: None,
        description: "Show or hide the inspector",
        surfaces: PALETTE_ONLY,
    },
    CommandSpec {
        id: CommandId::Name,
        title: "Rename thread",
        slash: Some("name"),
        aliases: &["rename", "title"],
        args: Some("<title>"),
        description: "Rename this thread",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Session,
        title: "Thread details",
        slash: Some("session"),
        aliases: &["info"],
        args: None,
        description: "Show this thread's details",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Diff,
        title: "Show changes",
        slash: Some("diff"),
        aliases: &["changes"],
        args: None,
        description: "Show the working tree's changes and patches",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Agents,
        title: "Subagents",
        slash: Some("agents"),
        aliases: &["subagents", "tasks"],
        args: None,
        description: "Open a subagent or inspect its task",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Parent,
        title: "Go to parent thread",
        slash: Some("parent"),
        aliases: &["back"],
        args: None,
        description: "Return to the thread that started this one",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Cancel,
        title: "Cancel subagent task",
        slash: Some("cancel"),
        aliases: &[],
        args: None,
        description: "Cancel a running subagent task",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Continue,
        title: "Continue",
        slash: Some("continue"),
        aliases: &["retry"],
        args: None,
        description: "Ask the agent to pick up where its last turn stopped",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Copy,
        title: "Copy last answer",
        slash: Some("copy"),
        aliases: &[],
        args: None,
        description: "Copy the last answer to the clipboard",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Settle,
        title: "Settle thread",
        slash: Some("settle"),
        aliases: &["done"],
        args: None,
        description: "Mark this thread done",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Read,
        title: "Mark thread unread",
        slash: Some("unread"),
        aliases: &["read"],
        args: None,
        description: "Mark this thread read or unread",
        surfaces: DESKTOP_ONLY,
    },
    CommandSpec {
        id: CommandId::Archive,
        title: "Archive thread",
        slash: Some("archive"),
        aliases: &[],
        args: None,
        description: "Archive this thread",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Delete,
        title: "Delete thread",
        slash: Some("delete"),
        aliases: &[],
        args: None,
        description: "Delete this thread",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Stop,
        title: "Stop response",
        slash: Some("stop"),
        aliases: &[],
        args: None,
        description: "Stop the running turn",
        surfaces: ALL,
    },
    CommandSpec {
        id: CommandId::Hotkeys,
        title: "Keyboard shortcuts",
        slash: Some("hotkeys"),
        aliases: &["help", "keys"],
        args: None,
        description: "Show keyboard shortcuts",
        surfaces: TUI_ONLY,
    },
    CommandSpec {
        id: CommandId::Quit,
        title: "Quit",
        slash: Some("quit"),
        aliases: &["exit", "q"],
        args: None,
        description: "Leave viz; the thread keeps running",
        surfaces: TUI_ONLY,
    },
];

impl CommandId {
    /// This command's row in [`COMMANDS`].
    ///
    /// # Panics
    ///
    /// Never: a test checks every id has exactly one row.
    #[must_use]
    pub fn spec(self) -> &'static CommandSpec {
        COMMANDS
            .iter()
            .find(|spec| spec.id == self)
            .expect("every command has a spec")
    }

    /// The title for `thread`'s current state: toggles read as what they
    /// will do ("Reopen thread" for a settled one).
    #[must_use]
    pub fn title(self, thread: Option<&ThreadSummary>) -> &'static str {
        match (self, thread) {
            (Self::Settle, Some(thread)) if thread.shelf == Shelf::Settled => "Reopen thread",
            (Self::Read, Some(thread)) if thread.lifecycle.unread => "Mark thread read",
            (Self::Archive, Some(thread)) if thread.lifecycle.archived => "Unarchive thread",
            _ => self.spec().title,
        }
    }

    /// Whether the command can run now.
    #[must_use]
    pub fn available(self, cx: &CommandContext<'_>) -> bool {
        match self {
            Self::Sidebar | Self::Hotkeys | Self::Quit => true,
            Self::Inspector => cx.selected,
            _ if !cx.connected => false,
            Self::New => !cx.drafting,
            Self::Model | Self::Thinking | Self::HarnessSettings => cx.can_pick_model,
            Self::ProjectSettings => cx.project,
            Self::Projects => cx.has_projects,
            Self::Import => cx.has_harnesses,
            Self::Env => cx.environments > 1,
            Self::Settle => cx
                .open()
                .is_some_and(|thread| thread.shelf != Shelf::Working),
            Self::Read | Self::Archive | Self::Delete | Self::Name | Self::Session => {
                cx.open().is_some()
            }
            Self::Stop => cx.selected && cx.busy,
            Self::NewScratch
            | Self::AddProject
            | Self::Resume
            | Self::Search
            | Self::Worktree
            | Self::Branch
            | Self::Attach
            | Self::Detach
            | Self::Queue
            | Self::Diff
            | Self::Agents
            | Self::Parent
            | Self::Cancel
            | Self::Continue
            | Self::Copy => true,
        }
    }
}

/// What [`CommandId::available`] needs to know about the client.
#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts a client reports about its own state"
)]
pub struct CommandContext<'a> {
    pub connected: bool,
    /// A thread or draft is selected.
    pub selected: bool,
    /// The selection is an unsent draft.
    pub drafting: bool,
    /// The selected thread, when it is a real thread.
    pub thread: Option<&'a ThreadSummary>,
    pub busy: bool,
    /// A project is in scope.
    pub project: bool,
    pub has_projects: bool,
    pub has_harnesses: bool,
    pub can_pick_model: bool,
    pub environments: usize,
}

impl<'a> CommandContext<'a> {
    /// The selected thread when it is open, not a draft.
    fn open(&self) -> Option<&'a ThreadSummary> {
        self.thread.filter(|_| !self.drafting)
    }
}

/// The commands offered on `surface`, in table order.
pub fn on(surface: Surface) -> impl Iterator<Item = &'static CommandSpec> {
    COMMANDS.iter().filter(move |spec| spec.on(surface))
}

/// Parses `/name args` into a command offered on `surface` and its
/// arguments.
#[must_use]
pub fn parse(text: &str, surface: Surface) -> Option<(CommandId, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    lookup(name, surface).map(|spec| (spec.id, args))
}

/// The command typed as `name` (without `/`) on `surface`.
#[must_use]
pub fn lookup(name: &str, surface: Surface) -> Option<&'static CommandSpec> {
    if !surface.is_slash() {
        return None;
    }
    on(surface).find(|spec| spec.named(name))
}

/// Whether a viz command on `surface` shadows the harness command `command`.
/// Skills are referenced with `$`, so they are never shadowed.
#[must_use]
pub fn shadows(command: &SlashCommand, surface: Surface) -> bool {
    command.source != CommandSource::Skill && lookup(&command.name, surface).is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_id_has_one_spec_and_names_are_unique_per_surface() {
        let mut ids = HashSet::new();
        for spec in COMMANDS {
            assert!(ids.insert(spec.id), "{:?} listed twice", spec.id);
            assert!(
                !spec.surfaces.is_empty(),
                "{:?} is offered nowhere",
                spec.id
            );
            assert!(
                !spec.on(Surface::TuiSlash) && !spec.on(Surface::DesktopSlash)
                    || spec.slash.is_some(),
                "{:?} is typed but has no slash name",
                spec.id
            );
        }
        for surface in [Surface::TuiSlash, Surface::DesktopSlash] {
            let mut names = HashSet::new();
            for spec in on(surface) {
                for name in spec.slash.iter().chain(spec.aliases) {
                    assert!(names.insert(*name), "/{name} is ambiguous on {surface:?}");
                }
            }
        }
    }

    #[test]
    fn parsing_respects_surfaces_and_aliases() {
        assert_eq!(
            parse("/rename  New title ", Surface::TuiSlash),
            Some((CommandId::Name, "New title"))
        );
        assert_eq!(parse("/rename x", Surface::DesktopSlash), None);
        assert_eq!(
            parse("/read", Surface::DesktopSlash),
            Some((CommandId::Read, ""))
        );
        assert_eq!(parse("/read", Surface::TuiSlash), None);
        assert_eq!(parse("/compact", Surface::TuiSlash), None);
        assert_eq!(parse("model", Surface::TuiSlash), None);
    }
}
