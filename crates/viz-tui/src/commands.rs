//! Slash commands: the TUI's own, then the harness's.

use viz_client::protocol::{CommandSource, SlashCommand};

/// A command the TUI runs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    New,
    Resume,
    Import,
    Search,
    Model,
    Thinking,
    Settings,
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
    Archive,
    Delete,
    Hotkeys,
    Quit,
}

/// How a built-in is typed and described.
#[derive(Debug)]
pub struct Spec {
    pub command: Builtin,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// The arguments it takes, if any. Completing a command with arguments
    /// waits for them instead of running it.
    pub args: Option<&'static str>,
    pub description: &'static str,
}

const fn spec(
    command: Builtin,
    name: &'static str,
    aliases: &'static [&'static str],
    args: Option<&'static str>,
    description: &'static str,
) -> Spec {
    Spec {
        command,
        name,
        aliases,
        args,
        description,
    }
}

pub const BUILTINS: &[Spec] = &[
    spec(Builtin::New, "new", &["clear"], None, "Start a new thread"),
    spec(
        Builtin::Resume,
        "resume",
        &["threads"],
        None,
        "Switch to another thread",
    ),
    spec(
        Builtin::Import,
        "import",
        &[],
        None,
        "Import a saved harness session",
    ),
    spec(
        Builtin::Search,
        "search",
        &["find"],
        Some("<text>"),
        "Search every thread's transcript",
    ),
    spec(
        Builtin::Model,
        "model",
        &["harness", "agent"],
        None,
        "Choose the harness and model",
    ),
    spec(
        Builtin::Thinking,
        "thinking",
        &["effort"],
        None,
        "Choose the thinking level",
    ),
    spec(
        Builtin::Settings,
        "settings",
        &["options"],
        None,
        "Change the harness's other options",
    ),
    spec(
        Builtin::Worktree,
        "worktree",
        &["checkout"],
        None,
        "Switch, create, or remove a worktree",
    ),
    spec(
        Builtin::Branch,
        "branch",
        &["branches"],
        None,
        "Create a worktree from a local or remote branch",
    ),
    spec(
        Builtin::Attach,
        "attach",
        &[],
        Some("<path>"),
        "Attach a local file to the next prompt",
    ),
    spec(
        Builtin::Detach,
        "detach",
        &[],
        None,
        "Remove a pending attachment",
    ),
    spec(
        Builtin::Queue,
        "queue",
        &["queued", "unqueue"],
        None,
        "Edit or remove messages waiting for the turn to stop",
    ),
    spec(
        Builtin::Env,
        "env",
        &["environment", "environments"],
        None,
        "Switch to another environment",
    ),
    spec(
        Builtin::Name,
        "name",
        &["rename", "title"],
        Some("<title>"),
        "Rename this thread",
    ),
    spec(
        Builtin::Session,
        "session",
        &["info"],
        None,
        "Show this thread's details",
    ),
    spec(
        Builtin::Diff,
        "diff",
        &["changes"],
        None,
        "Show the working tree's changes and patches",
    ),
    spec(
        Builtin::Agents,
        "agents",
        &["subagents", "tasks"],
        None,
        "Open a subagent or inspect its task",
    ),
    spec(
        Builtin::Parent,
        "parent",
        &["back"],
        None,
        "Return to the thread that started this one",
    ),
    spec(
        Builtin::Cancel,
        "cancel",
        &[],
        None,
        "Cancel a running subagent task",
    ),
    spec(
        Builtin::Continue,
        "continue",
        &["retry"],
        None,
        "Ask the agent to pick up where its last turn stopped",
    ),
    spec(
        Builtin::Copy,
        "copy",
        &[],
        None,
        "Copy the last answer to the clipboard",
    ),
    spec(Builtin::Stop, "stop", &[], None, "Stop the running turn"),
    spec(
        Builtin::Settle,
        "settle",
        &["done"],
        None,
        "Mark this thread done",
    ),
    spec(
        Builtin::Archive,
        "archive",
        &[],
        None,
        "Archive this thread and start a new one",
    ),
    spec(Builtin::Delete, "delete", &[], None, "Delete this thread"),
    spec(
        Builtin::Hotkeys,
        "hotkeys",
        &["help", "keys"],
        None,
        "Show keyboard shortcuts",
    ),
    spec(
        Builtin::Quit,
        "quit",
        &["exit", "q"],
        None,
        "Leave viz; the thread keeps running",
    ),
];

/// A completion candidate for the command being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
    /// Whether the harness, not the TUI, runs it.
    pub harness: bool,
}

impl Candidate {
    /// Whether completing it should wait for arguments.
    pub const fn takes_args(&self) -> bool {
        self.hint.is_some()
    }
}

/// Parses `/name args` into a built-in and its arguments.
pub fn parse(text: &str) -> Option<(Builtin, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    BUILTINS
        .iter()
        .find(|spec| spec.name == name || spec.aliases.contains(&name))
        .map(|spec| (spec.command, args))
}

/// Commands whose name starts with `query`, built-ins first. Harness
/// commands that a built-in shadows are left out, and so are skills, which
/// are referenced with `$` instead.
pub fn complete(query: &str, harness: &[SlashCommand]) -> Vec<Candidate> {
    let query = query.to_ascii_lowercase();
    let builtins = BUILTINS
        .iter()
        .filter(|spec| {
            spec.name.starts_with(&query)
                || spec.aliases.iter().any(|alias| alias.starts_with(&query))
        })
        .map(|spec| Candidate {
            name: spec.name.to_owned(),
            description: spec.description.to_owned(),
            hint: spec.args.map(str::to_owned),
            harness: false,
        });
    let harness = harness
        .iter()
        .filter(|command| {
            command.source != CommandSource::Skill
                && command.name.to_ascii_lowercase().starts_with(&query)
                && parse(&format!("/{}", command.name)).is_none()
        })
        .map(|command| Candidate {
            name: command.name.clone(),
            description: command.description.clone(),
            hint: command.hint.clone(),
            harness: true,
        });
    builtins.chain(harness).collect()
}

/// The harness's skills whose name contains `query`, for `$` completion.
pub fn skills<'a>(query: &str, commands: &'a [SlashCommand]) -> Vec<&'a SlashCommand> {
    let query = query.to_lowercase();
    let mut skills: Vec<&SlashCommand> = commands
        .iter()
        .filter(|command| {
            command.source == CommandSource::Skill && command.name.to_lowercase().contains(&query)
        })
        .collect();
    skills.sort_by_key(|command| !command.name.to_lowercase().starts_with(&query));
    skills
}

/// Keyboard shortcuts, for `/hotkeys`.
pub const HOTKEYS: &[(&str, &str)] = &[
    (
        "enter",
        "Send; while a turn runs, interrupt it and queue the message",
    ),
    ("shift+enter, alt+enter, ctrl+j", "New line"),
    ("esc", "Interrupt the running turn"),
    ("ctrl+c", "Clear the prompt; press twice to quit"),
    ("ctrl+d", "Quit when the prompt is empty"),
    ("ctrl+g", "Edit the prompt in $VISUAL or $EDITOR"),
    ("ctrl+v", "Paste an image or file from the clipboard"),
    ("shift+tab", "Cycle the thinking level"),
    ("ctrl+p", "Cycle the model"),
    ("ctrl+l", "Choose harness and model"),
    ("ctrl+r", "Switch thread"),
    ("ctrl+t", "Show or hide thinking"),
    ("ctrl+o", "Expand or collapse tool output"),
    ("up, down", "Move, or browse prompt history at the edges"),
    (
        "alt+up",
        "Move the newest queued message back into the editor",
    ),
    (
        "tab",
        "Complete /command, @file, $skill, ^model, or &thread",
    ),
    ("ctrl+w, alt+backspace", "Delete the previous word"),
    ("ctrl+u, ctrl+k", "Delete to line start or end"),
    ("ctrl+a, ctrl+e", "Go to line start or end"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, source: CommandSource) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: String::new(),
            hint: None,
            source,
        }
    }

    #[test]
    fn parses_names_aliases_and_arguments() {
        assert_eq!(parse("/model"), Some((Builtin::Model, "")));
        assert_eq!(
            parse("/rename  New title "),
            Some((Builtin::Name, "New title"))
        );
        assert_eq!(parse("/compact"), None);
        assert_eq!(parse("model"), None);
    }

    #[test]
    fn harness_commands_follow_builtins_without_skills() {
        let harness = vec![
            command("compact", CommandSource::Command),
            command("model", CommandSource::Command),
            command("review", CommandSource::Skill),
        ];
        let names: Vec<_> = complete("", &harness)
            .into_iter()
            .map(|candidate| candidate.name)
            .collect();
        assert_eq!(names.last().map(String::as_str), Some("compact"));
        assert_eq!(names.iter().filter(|name| *name == "model").count(), 1);
        assert!(!names.iter().any(|name| name == "review"));
    }

    #[test]
    fn skills_match_inside_names_prefixes_first() {
        let commands = vec![
            command("code-review", CommandSource::Skill),
            command("review", CommandSource::Skill),
            command("reviewer", CommandSource::Command),
        ];
        let names: Vec<_> = skills("rev", &commands)
            .into_iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, ["review", "code-review"]);
    }
}
