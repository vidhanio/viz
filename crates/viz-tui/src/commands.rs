//! Slash commands: viz's own from [`viz_client::commands`], then the
//! harness's.

use viz_client::{
    commands::{self, Surface},
    protocol::{CommandSource, SlashCommand},
};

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

/// Parses `/name args` into a viz command and its arguments.
pub fn parse(text: &str) -> Option<(commands::CommandId, &str)> {
    commands::parse(text, Surface::TuiSlash)
}

/// Commands whose name starts with `query`, built-ins first. Harness
/// commands that a built-in shadows are left out, and so are skills, which
/// are referenced with `$` instead.
pub fn complete(query: &str, harness: &[SlashCommand]) -> Vec<Candidate> {
    let query = query.to_ascii_lowercase();
    let builtins = commands::on(Surface::TuiSlash)
        .filter_map(|spec| Some((spec, spec.slash?)))
        .filter(|(spec, name)| {
            name.starts_with(&query) || spec.aliases.iter().any(|alias| alias.starts_with(&query))
        })
        .map(|(spec, name)| Candidate {
            name: name.to_owned(),
            description: spec.description.to_owned(),
            hint: spec.args.map(str::to_owned),
            harness: false,
        });
    let harness = harness
        .iter()
        .filter(|command| {
            command.source != CommandSource::Skill
                && command.name.to_ascii_lowercase().starts_with(&query)
                && !commands::shadows(command, Surface::TuiSlash)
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
