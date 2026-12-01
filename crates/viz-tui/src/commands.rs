//! Slash commands: the TUI's own, then the harness's.

use viz_client::protocol::SlashCommand;

/// A command the TUI runs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    New,
    Resume,
    Model,
    Thinking,
    Access,
    Name,
    Session,
    Fork,
    Copy,
    Stop,
    Hotkeys,
    Quit,
}

/// Name, alias, arguments hint, and description of each built-in.
pub const BUILTINS: &[(Builtin, &str, &[&str], &str)] = &[
    (Builtin::New, "new", &["clear"], "Start a new thread"),
    (
        Builtin::Resume,
        "resume",
        &["threads"],
        "Switch to another thread",
    ),
    (Builtin::Model, "model", &[], "Choose the model"),
    (
        Builtin::Thinking,
        "thinking",
        &["effort"],
        "Choose the thinking level",
    ),
    (
        Builtin::Access,
        "access",
        &["mode"],
        "Choose what the agent may do without asking",
    ),
    (
        Builtin::Name,
        "name",
        &["rename", "title"],
        "Rename this thread: /name <title>",
    ),
    (
        Builtin::Session,
        "session",
        &["info"],
        "Show this thread's details",
    ),
    (Builtin::Fork, "fork", &[], "Continue a copy of this thread"),
    (
        Builtin::Copy,
        "copy",
        &[],
        "Copy the last answer to the clipboard",
    ),
    (Builtin::Stop, "stop", &[], "Stop the running turn"),
    (
        Builtin::Hotkeys,
        "hotkeys",
        &["help", "keys"],
        "Show keyboard shortcuts",
    ),
    (
        Builtin::Quit,
        "quit",
        &["exit", "q"],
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

/// Parses `/name args` into a built-in and its arguments.
pub fn parse(text: &str) -> Option<(Builtin, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    BUILTINS
        .iter()
        .find(|(_, builtin, aliases, _)| *builtin == name || aliases.contains(&name))
        .map(|(command, ..)| (*command, args))
}

/// Commands whose name starts with `query`, built-ins first. Harness
/// commands that a built-in shadows are left out.
pub fn complete(query: &str, harness: &[SlashCommand]) -> Vec<Candidate> {
    let query = query.to_ascii_lowercase();
    let builtins = BUILTINS
        .iter()
        .filter(|(_, name, aliases, _)| {
            name.starts_with(&query) || aliases.iter().any(|alias| alias.starts_with(&query))
        })
        .map(|(_, name, _, description)| Candidate {
            name: (*name).to_owned(),
            description: (*description).to_owned(),
            hint: None,
            harness: false,
        });
    let harness = harness
        .iter()
        .filter(|command| {
            command.name.to_ascii_lowercase().starts_with(&query)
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

/// Keyboard shortcuts, for `/hotkeys`.
pub const HOTKEYS: &[(&str, &str)] = &[
    ("enter", "Send; while a turn runs, queue it to send next"),
    ("alt+enter", "While a turn runs, interrupt it and send now"),
    ("shift+enter, ctrl+j", "New line"),
    ("esc", "Interrupt the running turn"),
    ("ctrl+c", "Clear the prompt; press twice to quit"),
    ("ctrl+d", "Quit when the prompt is empty"),
    ("shift+tab", "Cycle the thinking level"),
    ("ctrl+p", "Cycle the model"),
    ("ctrl+l", "Choose the model"),
    ("ctrl+r", "Switch thread"),
    ("ctrl+t", "Show or hide thinking"),
    ("ctrl+o", "Expand or collapse tool output"),
    ("alt+up", "Edit the last queued message"),
    ("up, down", "Move, or browse prompt history at the edges"),
    ("tab", "Complete a command or @file"),
    ("ctrl+w, alt+backspace", "Delete the previous word"),
    ("ctrl+u, ctrl+k", "Delete to line start or end"),
    ("ctrl+a, ctrl+e", "Go to line start or end"),
];

#[cfg(test)]
mod tests {
    use super::*;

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
    fn harness_commands_follow_builtins() {
        let harness = vec![
            SlashCommand {
                name: "compact".into(),
                description: "Compact".into(),
                hint: None,
                source: viz_client::protocol::CommandSource::Command,
            },
            SlashCommand {
                name: "model".into(),
                description: "Shadowed".into(),
                hint: None,
                source: viz_client::protocol::CommandSource::Command,
            },
        ];
        let names: Vec<_> = complete("", &harness)
            .into_iter()
            .map(|candidate| candidate.name)
            .collect();
        assert_eq!(names.last().map(String::as_str), Some("compact"));
        assert_eq!(names.iter().filter(|name| *name == "model").count(), 1);
    }
}
