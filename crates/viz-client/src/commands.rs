//! Slash commands shared by both clients.

use viz_protocol::{SlashCommand, ThreadSummary};

/// A command viz runs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    New,
    Search,
    Model,
    Thinking,
    HarnessSettings,
    Worktree,
    Branch,
    Attach,
    Detach,
    Name,
    Session,
    Diff,
    Usage,
    Agents,
    Cancel,
    Continue,
    Stop,
    Archive,
    Unread,
    Delete,
}

/// Where a command is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    TuiSlash,
    DesktopSlash,
    DesktopPalette,
}

impl Surface {
    const fn is_slash(self) -> bool {
        matches!(self, Self::TuiSlash | Self::DesktopSlash)
    }
}

/// Names, descriptions, and availability of one command.
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub id: CommandId,
    pub title: &'static str,
    pub slash: Option<&'static str>,
    pub aliases: &'static [&'static str],
    pub args: Option<&'static str>,
    pub description: &'static str,
    pub surfaces: &'static [Surface],
}

impl CommandSpec {
    const fn slash(
        id: CommandId,
        title: &'static str,
        slash: &'static str,
        description: &'static str,
    ) -> Self {
        Self {
            id,
            title,
            slash: Some(slash),
            aliases: &[],
            args: None,
            description,
            surfaces: ALL,
        }
    }

    const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }

    const fn args(mut self, args: &'static str) -> Self {
        self.args = Some(args);
        self
    }

    const fn surfaces(mut self, surfaces: &'static [Surface]) -> Self {
        self.surfaces = surfaces;
        self
    }

    /// Whether this command is offered on `surface`.
    #[must_use]
    pub fn on(&self, surface: Surface) -> bool {
        self.surfaces.contains(&surface)
    }

    /// Whether `name` matches the slash name or an alias.
    #[must_use]
    pub fn named(&self, name: &str) -> bool {
        self.slash
            .is_some_and(|slash| slash.eq_ignore_ascii_case(name))
            || self
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
    }

    /// Whether this command's slash name or an alias starts with `prefix`.
    #[must_use]
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        let prefix = prefix.to_ascii_lowercase();
        self.slash
            .is_some_and(|slash| slash.to_ascii_lowercase().starts_with(&prefix))
            || self
                .aliases
                .iter()
                .any(|alias| alias.to_ascii_lowercase().starts_with(&prefix))
    }

    /// Popup row for this command.
    #[must_use]
    pub fn suggestion(&self) -> SlashSuggestion {
        let name = self.slash.unwrap_or(self.title);
        let detail = self.args.map_or_else(
            || self.description.to_owned(),
            |args| format!("{args} · {}", self.description),
        );
        SlashSuggestion {
            label: format!("/{name}"),
            detail: Some(detail),
            insert: format!("/{name} "),
        }
    }
}

use Surface::{DesktopPalette as PALETTE, DesktopSlash as DESKTOP, TuiSlash as TUI};

const ALL: &[Surface] = &[TUI, PALETTE, DESKTOP];
const NONE: &[Surface] = &[];
const DESKTOP_ONLY: &[Surface] = &[PALETTE, DESKTOP];

const NEW: CommandSpec =
    CommandSpec::slash(CommandId::New, "New thread", "new", "Start a new thread")
        .aliases(&["clear"])
        .args("[prompt]");
const SEARCH: CommandSpec = CommandSpec::slash(
    CommandId::Search,
    "Search transcripts",
    "search",
    "Search every thread's transcript",
)
.aliases(&["find"])
.args("<text>")
.surfaces(NONE);
const MODEL: CommandSpec = CommandSpec::slash(
    CommandId::Model,
    "Choose model",
    "model",
    "Choose the harness and model",
)
.aliases(&["harness", "agent"])
.surfaces(DESKTOP_ONLY);
const THINKING: CommandSpec = CommandSpec::slash(
    CommandId::Thinking,
    "Choose thinking level",
    "thinking",
    "Choose the thinking level",
)
.aliases(&["effort"])
.surfaces(NONE);
const SETTINGS: CommandSpec = CommandSpec::slash(
    CommandId::HarnessSettings,
    "Harness options",
    "settings",
    "Change the harness's other options",
)
.aliases(&["options"])
.surfaces(NONE);
const WORKTREE: CommandSpec = CommandSpec::slash(
    CommandId::Worktree,
    "Switch worktree",
    "worktree",
    "Switch, create, or remove a worktree",
)
.aliases(&["checkout"])
.surfaces(NONE);
const BRANCH: CommandSpec = CommandSpec::slash(
    CommandId::Branch,
    "Worktree from branch",
    "branch",
    "Create a worktree from a local or remote branch",
)
.aliases(&["branches"])
.surfaces(NONE);
const ATTACH: CommandSpec = CommandSpec::slash(
    CommandId::Attach,
    "Attach file",
    "attach",
    "Attach a local file to the next prompt",
)
.args("<path>")
.surfaces(NONE);
const DETACH: CommandSpec = CommandSpec::slash(
    CommandId::Detach,
    "Remove attachment",
    "detach",
    "Remove a pending attachment",
)
.surfaces(NONE);
const NAME: CommandSpec = CommandSpec::slash(
    CommandId::Name,
    "Rename thread",
    "name",
    "Rename this thread",
)
.aliases(&["rename", "title"])
.args("<title>")
.surfaces(NONE);
const SESSION: CommandSpec = CommandSpec::slash(
    CommandId::Session,
    "Thread details",
    "session",
    "Show this thread's details",
)
.aliases(&["info"])
.surfaces(NONE);
const DIFF: CommandSpec = CommandSpec::slash(
    CommandId::Diff,
    "Show changes",
    "diff",
    "Show the working tree's changes and patches",
)
.aliases(&["changes"])
.surfaces(NONE);
const USAGE: CommandSpec = CommandSpec::slash(
    CommandId::Usage,
    "Usage limits",
    "usage",
    "Show subscription usage limits",
)
.surfaces(DESKTOP_ONLY);
const AGENTS: CommandSpec = CommandSpec::slash(
    CommandId::Agents,
    "Subagents",
    "agents",
    "Open a subagent or inspect its task",
)
.aliases(&["subagents", "tasks"])
.surfaces(NONE);
const CANCEL: CommandSpec = CommandSpec::slash(
    CommandId::Cancel,
    "Cancel subagent task",
    "cancel",
    "Cancel a subagent, terminal, or tool call without stopping the turn",
)
.surfaces(NONE);
const CONTINUE: CommandSpec = CommandSpec::slash(
    CommandId::Continue,
    "Continue",
    "continue",
    "Ask the agent to pick up where its last turn stopped",
)
.aliases(&["retry"])
.surfaces(NONE);
const STOP: CommandSpec = CommandSpec::slash(
    CommandId::Stop,
    "Stop response",
    "stop",
    "Stop the running turn",
);
const ARCHIVE: CommandSpec = CommandSpec::slash(
    CommandId::Archive,
    "Archive thread",
    "archive",
    "Archive this thread",
)
.surfaces(DESKTOP_ONLY);
const UNREAD: CommandSpec = CommandSpec::slash(
    CommandId::Unread,
    "Mark thread unread",
    "unread",
    "Mark this thread read or unread",
)
.aliases(&["read"])
.surfaces(DESKTOP_ONLY);
const DELETE: CommandSpec = CommandSpec::slash(
    CommandId::Delete,
    "Delete thread",
    "delete",
    "Delete this thread",
)
.surfaces(DESKTOP_ONLY);

/// Every command, in palette and completion order.
pub const COMMANDS: &[CommandSpec] = &[
    NEW, SEARCH, MODEL, THINKING, SETTINGS, WORKTREE, BRANCH, ATTACH, DETACH, NAME, SESSION, DIFF,
    USAGE, AGENTS, CANCEL, CONTINUE, STOP, ARCHIVE, UNREAD, DELETE,
];

/// One completion candidate offered by the slash-command popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashSuggestion {
    /// Popup label, including the leading slash.
    pub label: String,
    /// Optional short explanation.
    pub detail: Option<String>,
    /// Text inserted into the composer on acceptance.
    pub insert: String,
}

/// Parsed `/command args` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedCommand<'a> {
    pub command: CommandId,
    pub args: &'a str,
}

impl CommandId {
    /// This command's row in [`COMMANDS`].
    #[must_use]
    pub const fn spec(self) -> &'static CommandSpec {
        match self {
            Self::New => &NEW,
            Self::Search => &SEARCH,
            Self::Model => &MODEL,
            Self::Thinking => &THINKING,
            Self::HarnessSettings => &SETTINGS,
            Self::Worktree => &WORKTREE,
            Self::Branch => &BRANCH,
            Self::Attach => &ATTACH,
            Self::Detach => &DETACH,
            Self::Name => &NAME,
            Self::Session => &SESSION,
            Self::Diff => &DIFF,
            Self::Usage => &USAGE,
            Self::Agents => &AGENTS,
            Self::Cancel => &CANCEL,
            Self::Continue => &CONTINUE,
            Self::Stop => &STOP,
            Self::Archive => &ARCHIVE,
            Self::Unread => &UNREAD,
            Self::Delete => &DELETE,
        }
    }

    /// The title for `thread`'s current state, so toggles describe their action
    /// ("Unarchive thread" for an archived thread).
    #[must_use]
    pub const fn title(self, thread: Option<&ThreadSummary>) -> &'static str {
        match (self, thread) {
            (Self::Archive, Some(thread)) if thread.archived => "Unarchive thread",
            (Self::Unread, Some(thread)) if thread.unread => "Mark thread read",
            _ => self.spec().title,
        }
    }
}

/// Commands offered on `surface`, in table order.
pub fn on(surface: Surface) -> impl Iterator<Item = &'static CommandSpec> {
    COMMANDS.iter().filter(move |spec| spec.on(surface))
}

/// Parses `/name args` into a command offered on `surface` and its arguments.
#[must_use]
pub fn parse(text: &str, surface: Surface) -> Option<ParsedCommand<'_>> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    let spec = lookup(name, surface)?;
    Some(ParsedCommand {
        command: spec.id,
        args,
    })
}

/// The command typed as `name` (without `/`) on `surface`.
#[must_use]
pub fn lookup(name: &str, surface: Surface) -> Option<&'static CommandSpec> {
    if !surface.is_slash() {
        return None;
    }
    on(surface).find(|spec| spec.named(name))
}

/// Looks up a command by name or alias regardless of surface availability.
#[must_use]
pub fn known(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.named(name))
}

/// Whether a viz command shadows the harness command `command` on `surface`.
///
/// Every slash surface reserves all viz command names, including commands
/// currently hidden there, so a harness command never silently bypasses the
/// viz dispatcher.
#[must_use]
pub fn shadows(command: &SlashCommand, surface: Surface) -> bool {
    surface.is_slash() && known(&command.name).is_some()
}

/// Slash-command completions for `prefix` on `surface`, including unshadowed
/// harness commands.
#[must_use]
pub fn slash_suggestions(
    surface: Surface,
    prefix: &str,
    harness: &[SlashCommand],
) -> Vec<SlashSuggestion> {
    let prefix = prefix.to_ascii_lowercase();
    let mut suggestions: Vec<SlashSuggestion> = on(surface)
        .filter(|spec| spec.matches_prefix(&prefix))
        .map(CommandSpec::suggestion)
        .collect();
    for command in harness {
        if shadows(command, surface) || !command.name.to_ascii_lowercase().starts_with(&prefix) {
            continue;
        }
        suggestions.push(SlashSuggestion {
            label: format!("/{}", command.name),
            detail: command.description.clone(),
            insert: format!("/{} ", command.name),
        });
    }
    suggestions
}
