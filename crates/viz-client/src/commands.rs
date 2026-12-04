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

const fn spec(
    id: CommandId,
    title: &'static str,
    slash: Option<&'static str>,
    aliases: &'static [&'static str],
    args: Option<&'static str>,
    description: &'static str,
    surfaces: &'static [Surface],
) -> CommandSpec {
    CommandSpec {
        id,
        title,
        slash,
        aliases,
        args,
        description,
        surfaces,
    }
}

/// Every command, in palette and completion order.
pub const COMMANDS: &[CommandSpec] = &[
    spec(
        CommandId::New,
        "New thread",
        Some("new"),
        &["clear"],
        None,
        "Start a new thread",
        ALL,
    ),
    spec(
        CommandId::AddProject,
        "Add project",
        None,
        &[],
        None,
        "Add a folder as a project",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::Projects,
        "Browse projects",
        None,
        &[],
        None,
        "Browse and manage projects",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::ProjectSettings,
        "Project settings",
        None,
        &[],
        None,
        "Change this project's settings",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::Resume,
        "Switch thread",
        Some("resume"),
        &["threads"],
        None,
        "Switch to another thread",
        TUI_ONLY,
    ),
    spec(
        CommandId::Import,
        "Import harness session",
        Some("import"),
        &[],
        None,
        "Import a saved harness session",
        ALL,
    ),
    spec(
        CommandId::Search,
        "Search transcripts",
        Some("search"),
        &["find"],
        Some("<text>"),
        "Search every thread's transcript",
        TUI_ONLY,
    ),
    spec(
        CommandId::Model,
        "Choose model",
        Some("model"),
        &["harness", "agent"],
        None,
        "Choose the harness and model",
        ALL,
    ),
    spec(
        CommandId::Thinking,
        "Choose thinking level",
        Some("thinking"),
        &["effort"],
        None,
        "Choose the thinking level",
        TUI_ONLY,
    ),
    spec(
        CommandId::HarnessSettings,
        "Harness options",
        Some("settings"),
        &["options"],
        None,
        "Change the harness's other options",
        TUI_ONLY,
    ),
    spec(
        CommandId::Worktree,
        "Switch worktree",
        Some("worktree"),
        &["checkout"],
        None,
        "Switch, create, or remove a worktree",
        TUI_ONLY,
    ),
    spec(
        CommandId::Branch,
        "Worktree from branch",
        Some("branch"),
        &["branches"],
        None,
        "Create a worktree from a local or remote branch",
        TUI_ONLY,
    ),
    spec(
        CommandId::Attach,
        "Attach file",
        Some("attach"),
        &[],
        Some("<path>"),
        "Attach a local file to the next prompt",
        TUI_ONLY,
    ),
    spec(
        CommandId::Detach,
        "Remove attachment",
        Some("detach"),
        &[],
        None,
        "Remove a pending attachment",
        TUI_ONLY,
    ),
    spec(
        CommandId::Queue,
        "Edit queue",
        Some("queue"),
        &["queued", "unqueue"],
        None,
        "Edit or remove messages waiting for the turn to stop",
        TUI_ONLY,
    ),
    spec(
        CommandId::Env,
        "Switch environment",
        Some("env"),
        &["environment", "environments"],
        None,
        "Switch to another environment",
        ALL,
    ),
    spec(
        CommandId::NewScratch,
        "New thread without a project",
        None,
        &[],
        None,
        "Start a thread outside any project",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::Sidebar,
        "Toggle sidebar",
        None,
        &[],
        None,
        "Show or hide the sidebar",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::Inspector,
        "Toggle inspector",
        None,
        &[],
        None,
        "Show or hide the inspector",
        PALETTE_ONLY,
    ),
    spec(
        CommandId::Name,
        "Rename thread",
        Some("name"),
        &["rename", "title"],
        Some("<title>"),
        "Rename this thread",
        TUI_ONLY,
    ),
    spec(
        CommandId::Session,
        "Thread details",
        Some("session"),
        &["info"],
        None,
        "Show this thread's details",
        TUI_ONLY,
    ),
    spec(
        CommandId::Diff,
        "Show changes",
        Some("diff"),
        &["changes"],
        None,
        "Show the working tree's changes and patches",
        TUI_ONLY,
    ),
    spec(
        CommandId::Agents,
        "Subagents",
        Some("agents"),
        &["subagents", "tasks"],
        None,
        "Open a subagent or inspect its task",
        TUI_ONLY,
    ),
    spec(
        CommandId::Parent,
        "Go to parent thread",
        Some("parent"),
        &["back"],
        None,
        "Return to the thread that started this one",
        TUI_ONLY,
    ),
    spec(
        CommandId::Cancel,
        "Cancel subagent task",
        Some("cancel"),
        &[],
        None,
        "Cancel a running subagent task",
        TUI_ONLY,
    ),
    spec(
        CommandId::Continue,
        "Continue",
        Some("continue"),
        &["retry"],
        None,
        "Ask the agent to pick up where its last turn stopped",
        TUI_ONLY,
    ),
    spec(
        CommandId::Copy,
        "Copy last answer",
        Some("copy"),
        &[],
        None,
        "Copy the last answer to the clipboard",
        TUI_ONLY,
    ),
    spec(
        CommandId::Settle,
        "Settle thread",
        Some("settle"),
        &["done"],
        None,
        "Mark this thread done",
        ALL,
    ),
    spec(
        CommandId::Read,
        "Mark thread unread",
        Some("unread"),
        &["read"],
        None,
        "Mark this thread read or unread",
        DESKTOP_ONLY,
    ),
    spec(
        CommandId::Archive,
        "Archive thread",
        Some("archive"),
        &[],
        None,
        "Archive this thread",
        ALL,
    ),
    spec(
        CommandId::Delete,
        "Delete thread",
        Some("delete"),
        &[],
        None,
        "Delete this thread",
        ALL,
    ),
    spec(
        CommandId::Stop,
        "Stop response",
        Some("stop"),
        &[],
        None,
        "Stop the running turn",
        ALL,
    ),
    spec(
        CommandId::Hotkeys,
        "Keyboard shortcuts",
        Some("hotkeys"),
        &["help", "keys"],
        None,
        "Show keyboard shortcuts",
        TUI_ONLY,
    ),
    spec(
        CommandId::Quit,
        "Quit",
        Some("quit"),
        &["exit", "q"],
        None,
        "Leave viz; the thread keeps running",
        TUI_ONLY,
    ),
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
