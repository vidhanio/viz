//! Legacy TUI slash commands adapted onto `viz_app::commands`.
//!
//! The pre-Wave-5 TUI offers only `/new` and `/stop`; `/stop` and the
//! pre-Wave-5 surface filtering live here until Wave 5 replaces this module.

use viz_client::protocol::SlashCommand;

/// Command handled by the legacy TUI dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    New,
    Stop,
}

/// Legacy slash surface selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    TuiSlash,
}

/// Parsed `/command args` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedCommand<'a> {
    pub command: CommandId,
    pub args: &'a str,
}

/// Parses `/new` and `/stop` for the legacy TUI.
pub fn parse(text: &str, surface: Surface) -> Option<ParsedCommand<'_>> {
    let Surface::TuiSlash = surface;
    let rest = text.strip_prefix('/')?;
    let (name, args) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(name, args)| (name, args.trim()));
    if name.eq_ignore_ascii_case("new") {
        let parsed = viz_app::commands::parse(text)?;
        return (parsed.command == viz_app::commands::LocalCommand::New).then_some(ParsedCommand {
            command: CommandId::New,
            args: parsed.args,
        });
    }
    if name.eq_ignore_ascii_case("clear") {
        return Some(ParsedCommand {
            command: CommandId::New,
            args,
        });
    }
    name.eq_ignore_ascii_case("stop").then_some(ParsedCommand {
        command: CommandId::Stop,
        args,
    })
}

/// Slash name for a known local command the legacy TUI does not handle yet.
pub fn known_slash(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("stop") {
        Some("stop")
    } else if name.eq_ignore_ascii_case("clear") {
        Some("new")
    } else {
        viz_app::commands::lookup(name)
            .map(|spec| spec.slash)
            .or_else(|| {
                LEGACY_UNAVAILABLE
                    .iter()
                    .find(|(slash, aliases)| {
                        slash.eq_ignore_ascii_case(name)
                            || aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
                    })
                    .map(|(slash, _aliases)| *slash)
            })
    }
}

fn is_reserved(name: &str) -> bool {
    name.eq_ignore_ascii_case("new")
        || name.eq_ignore_ascii_case("clear")
        || name.eq_ignore_ascii_case("stop")
        || viz_app::commands::lookup(name).is_some()
        || LEGACY_UNAVAILABLE.iter().any(|(slash, aliases)| {
            slash.eq_ignore_ascii_case(name)
                || aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
        })
}

const LEGACY_UNAVAILABLE: &[(&str, &[&str])] = &[
    ("search", &["find"]),
    ("model", &["harness", "agent"]),
    ("thinking", &["effort"]),
    ("settings", &["options"]),
    ("worktree", &["checkout"]),
    ("branch", &["branches"]),
    ("attach", &[]),
    ("detach", &[]),
    ("name", &["rename", "title"]),
    ("session", &["info"]),
    ("usage", &[]),
    ("agents", &["subagents", "tasks"]),
    ("cancel", &[]),
    ("continue", &["retry"]),
    ("archive", &[]),
    ("unread", &["read"]),
    ("delete", &[]),
];

/// Slash suggestions for the legacy TUI: the five-command table filtered down
/// to `/new`, plus legacy `/stop`, plus unshadowed harness commands.
pub fn slash_suggestions(
    surface: Surface,
    prefix: &str,
    harness: &[SlashCommand],
) -> Vec<viz_app::commands::SlashSuggestion> {
    let Surface::TuiSlash = surface;
    let prefix = prefix.to_ascii_lowercase();
    let mut suggestions = Vec::new();
    if ("new".starts_with(&prefix) || "clear".starts_with(&prefix))
        && let Some(spec) = viz_app::commands::lookup("new")
    {
        suggestions.push(spec.suggestion());
    }
    if "stop".starts_with(&prefix) {
        suggestions.push(viz_app::commands::SlashSuggestion {
            label: "/stop".into(),
            detail: Some("Stop the running turn".into()),
            insert: "/stop ".into(),
        });
    }
    for suggestion in viz_app::commands::slash_suggestions(prefix.as_str(), harness) {
        let name = suggestion.label.trim_start_matches('/');
        if is_reserved(name) {
            continue;
        }
        suggestions.push(suggestion);
    }
    suggestions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_alias_parses_as_new_and_double_slash_is_rejected() {
        let parsed = parse("/clear fix it", Surface::TuiSlash).expect("clear alias");
        assert_eq!(parsed.command, CommandId::New);
        assert_eq!(parsed.args, "fix it");
        assert_eq!(
            parse("/new fix it", Surface::TuiSlash).map(|parsed| parsed.command),
            Some(CommandId::New)
        );
        assert!(parse("//new", Surface::TuiSlash).is_none());
        assert_eq!(
            parse("/stop now", Surface::TuiSlash).map(|parsed| parsed.command),
            Some(CommandId::Stop)
        );
    }

    #[test]
    fn completion_filters_all_legacy_reserved_harness_names() {
        let harness = vec![
            SlashCommand {
                name: "compact".into(),
                description: None,
            },
            SlashCommand {
                name: "usage".into(),
                description: None,
            },
            SlashCommand {
                name: "find".into(),
                description: None,
            },
            SlashCommand {
                name: "stop".into(),
                description: None,
            },
        ];
        let suggestions = slash_suggestions(Surface::TuiSlash, "", &harness);
        let labels: Vec<&str> = suggestions.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, vec!["/new", "/stop", "/compact"]);
        assert_eq!(
            slash_suggestions(Surface::TuiSlash, "cl", &harness)
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["/new"]
        );
    }
}
