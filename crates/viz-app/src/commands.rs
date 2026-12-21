//! Slash commands: the five viz-local commands plus harness-advertised
//! commands, with parsing, completion, and matching.

use viz_protocol::SlashCommand;

/// A slash command implemented locally by viz itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalCommand {
    /// Start a new thread.
    New,
    /// Choose the harness and model.
    Model,
    /// Choose the thinking level.
    Thinking,
    /// Attach a local file to the next prompt.
    Attach,
    /// Remove a pending attachment.
    Detach,
}

/// Static metadata for one local slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub command: LocalCommand,
    /// Name without the leading slash.
    pub slash: &'static str,
    pub title: &'static str,
    pub args: Option<&'static str>,
    pub description: &'static str,
}

impl CommandSpec {
    /// Popup detail line, including argument syntax when present.
    #[must_use]
    pub fn detail(&self) -> String {
        self.args.map_or_else(
            || self.description.to_owned(),
            |args| format!("{args} · {}", self.description),
        )
    }

    /// Popup completion row for this command.
    #[must_use]
    pub fn suggestion(&self) -> SlashSuggestion {
        SlashSuggestion {
            label: format!("/{}", self.slash),
            detail: Some(self.detail()),
            insert: format!("/{} ", self.slash),
        }
    }

    /// Whether `name` (without leading slash) matches this command, ignoring
    /// ASCII case.
    #[must_use]
    pub const fn named(&self, name: &str) -> bool {
        self.slash.eq_ignore_ascii_case(name)
    }

    /// Whether this command's name starts with `prefix`, ignoring ASCII case.
    #[must_use]
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        let prefix = prefix.to_ascii_lowercase();
        self.slash.to_ascii_lowercase().starts_with(&prefix)
    }
}

const NEW: CommandSpec = CommandSpec {
    command: LocalCommand::New,
    slash: "new",
    title: "New thread",
    args: Some("[prompt]"),
    description: "Start a new thread",
};
const MODEL: CommandSpec = CommandSpec {
    command: LocalCommand::Model,
    slash: "model",
    title: "Choose model",
    args: None,
    description: "Choose the harness and model",
};
const THINKING: CommandSpec = CommandSpec {
    command: LocalCommand::Thinking,
    slash: "thinking",
    title: "Choose thinking level",
    args: None,
    description: "Choose the thinking level",
};
const ATTACH: CommandSpec = CommandSpec {
    command: LocalCommand::Attach,
    slash: "attach",
    title: "Attach file",
    args: Some("<path>"),
    description: "Attach a local file to the next prompt",
};
const DETACH: CommandSpec = CommandSpec {
    command: LocalCommand::Detach,
    slash: "detach",
    title: "Remove attachment",
    args: None,
    description: "Remove a pending attachment",
};

/// The exact five local slash commands, in completion order.
pub const LOCAL_COMMANDS: &[CommandSpec] = &[NEW, MODEL, THINKING, ATTACH, DETACH];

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

/// Parsed local `/command args` input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedCommand<'a> {
    pub command: LocalCommand,
    pub args: &'a str,
}

/// A slash invocation resolved against the local command table and the
/// harness-advertised commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedCommand<'a> {
    /// A command viz handles itself.
    Local {
        command: LocalCommand,
        args: &'a str,
    },
    /// A command advertised by the active harness.
    Harness {
        command: &'a SlashCommand,
        args: &'a str,
    },
}

impl<'a> ResolvedCommand<'a> {
    /// Arguments following the command name.
    #[must_use]
    pub const fn args(&self) -> &'a str {
        match self {
            Self::Local { args, .. } | Self::Harness { args, .. } => args,
        }
    }
}

impl LocalCommand {
    /// Static metadata for this command.
    #[must_use]
    pub const fn spec(self) -> &'static CommandSpec {
        match self {
            Self::New => &NEW,
            Self::Model => &MODEL,
            Self::Thinking => &THINKING,
            Self::Attach => &ATTACH,
            Self::Detach => &DETACH,
        }
    }
}

fn split_slash(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    Some((name, args))
}

/// The local command named `name` (without leading slash), ignoring ASCII
/// case.
#[must_use]
pub fn lookup(name: &str) -> Option<&'static CommandSpec> {
    LOCAL_COMMANDS.iter().find(|spec| spec.named(name))
}

/// Parses `/name args` when `name` is one of the five local commands.
#[must_use]
pub fn parse(text: &str) -> Option<ParsedCommand<'_>> {
    let (name, args) = split_slash(text)?;
    let spec = lookup(name)?;
    Some(ParsedCommand {
        command: spec.command,
        args,
    })
}

/// Looks up an unshadowed harness-advertised command named `name`, ignoring
/// ASCII case.
#[must_use]
pub fn find_harness<'a>(name: &str, harness: &'a [SlashCommand]) -> Option<&'a SlashCommand> {
    if lookup(name).is_some() {
        return None;
    }
    harness
        .iter()
        .find(|command| command.name.eq_ignore_ascii_case(name))
}

/// Parses `/name args` when `name` names an unshadowed harness-advertised
/// command.
#[must_use]
pub fn parse_harness<'a>(
    text: &'a str,
    harness: &'a [SlashCommand],
) -> Option<(&'a SlashCommand, &'a str)> {
    let (name, args) = split_slash(text)?;
    let command = find_harness(name, harness)?;
    Some((command, args))
}

/// Resolves `/name args` against local commands first and then the supplied
/// harness-advertised commands. Local commands shadow harness commands with
/// the same name.
#[must_use]
pub fn resolve<'a>(text: &'a str, harness: &'a [SlashCommand]) -> Option<ResolvedCommand<'a>> {
    let (name, args) = split_slash(text)?;
    if let Some(spec) = lookup(name) {
        return Some(ResolvedCommand::Local {
            command: spec.command,
            args,
        });
    }
    let command = harness
        .iter()
        .find(|command| command.name.eq_ignore_ascii_case(name))?;
    Some(ResolvedCommand::Harness { command, args })
}

/// Whether a harness-advertised command is shadowed by a local viz command.
#[must_use]
pub fn shadows(command: &SlashCommand) -> bool {
    lookup(&command.name).is_some()
}

/// Slash-command completions for `prefix` (the text after `/`), local commands
/// first followed by unshadowed harness-advertised commands.
#[must_use]
pub fn slash_suggestions(prefix: &str, harness: &[SlashCommand]) -> Vec<SlashSuggestion> {
    let prefix = prefix.to_ascii_lowercase();
    let mut suggestions: Vec<SlashSuggestion> = LOCAL_COMMANDS
        .iter()
        .filter(|spec| spec.matches_prefix(&prefix))
        .map(CommandSpec::suggestion)
        .collect();
    let mut seen: Vec<String> = suggestions
        .iter()
        .map(|item| item.label.to_ascii_lowercase())
        .collect();
    for command in harness {
        if command.name.is_empty()
            || shadows(command)
            || !command.name.to_ascii_lowercase().starts_with(&prefix)
        {
            continue;
        }
        let label = format!("/{}", command.name);
        if seen.contains(&label.to_ascii_lowercase()) {
            continue;
        }
        seen.push(label.to_ascii_lowercase());
        suggestions.push(SlashSuggestion {
            label,
            detail: command.description.clone(),
            insert: format!("/{} ", command.name),
        });
    }
    suggestions
}

/// Slash-command popup suggestions for composer `text`, or `None` when the
/// text is not a bare, single-line slash prefix (no leading slash or any
/// whitespace after it).
#[must_use]
pub fn suggest_commands(text: &str, harness: &[SlashCommand]) -> Option<Vec<SlashSuggestion>> {
    let prefix = text.strip_prefix('/')?;
    if prefix.chars().any(char::is_whitespace) {
        return None;
    }
    Some(slash_suggestions(prefix, harness))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_commands_are_exactly_the_five_canonical_commands() {
        let names: Vec<&str> = LOCAL_COMMANDS.iter().map(|spec| spec.slash).collect();
        assert_eq!(names, vec!["new", "model", "thinking", "attach", "detach"]);
    }

    #[test]
    fn parsing_is_case_insensitive_and_trims_arguments() {
        let parsed = parse("/NEW   fix the build  ").expect("new");
        assert_eq!(parsed.command, LocalCommand::New);
        assert_eq!(parsed.args, "fix the build");
        assert!(parse("/unknown").is_none());
        assert!(parse("plain text").is_none());
    }

    #[test]
    fn double_slash_is_not_a_local_command() {
        assert!(parse("//new").is_none());
        assert!(parse("//stop").is_none());
        assert!(lookup("/new").is_none());
    }
}
