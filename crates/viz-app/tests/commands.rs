//! Integration tests for local slash commands and harness command matching.

use std::collections::HashSet;

use viz_app::{
    commands::{
        LOCAL_COMMANDS, LocalCommand, ResolvedCommand, find_harness, lookup, parse, parse_harness,
        resolve, shadows, slash_suggestions, suggest_commands,
    },
    protocol::SlashCommand,
};

fn harness() -> Vec<SlashCommand> {
    vec![
        SlashCommand {
            name: "compact".into(),
            description: Some("Compact context".into()),
        },
        SlashCommand {
            name: "model".into(),
            description: Some("Harness model command".into()),
        },
        SlashCommand {
            name: "plan".into(),
            description: None,
        },
    ]
}

#[test]
fn local_commands_are_exactly_the_five_canonical_slash_commands() {
    let names: Vec<&str> = LOCAL_COMMANDS.iter().map(|spec| spec.slash).collect();
    assert_eq!(names, vec!["new", "model", "thinking", "attach", "detach"]);
    let ids: HashSet<LocalCommand> = LOCAL_COMMANDS.iter().map(|spec| spec.command).collect();
    assert_eq!(ids.len(), 5);
    for spec in LOCAL_COMMANDS {
        assert_eq!(spec.command.spec().slash, spec.slash);
        assert_eq!(
            lookup(spec.slash).map(|found| found.command),
            Some(spec.command)
        );
        assert!(lookup(&format!("/{}", spec.slash)).is_none());
    }
    assert!(lookup("stop").is_none());
    assert!(lookup("unknown").is_none());
}

#[test]
fn parses_local_names_case_insensitively_with_trimmed_arguments() {
    let parsed = parse("/new fix the build").expect("new");
    assert_eq!(parsed.command, LocalCommand::New);
    assert_eq!(parsed.args, "fix the build");
    let alias = parse("/ATTACH   src/lib.rs  ").expect("attach");
    assert_eq!(alias.command, LocalCommand::Attach);
    assert_eq!(alias.args, "src/lib.rs");
    let empty = parse("/detach").expect("detach");
    assert_eq!(empty.command, LocalCommand::Detach);
    assert_eq!(empty.args, "");
    assert!(parse("/model").is_some_and(|parsed| parsed.command == LocalCommand::Model));
    assert!(parse("/thinking").is_some_and(|parsed| parsed.command == LocalCommand::Thinking));
    assert!(parse("plain text").is_none());
    assert!(parse("/unknown").is_none());
    assert!(parse("//new").is_none());
    assert!(parse("//attach src/lib.rs").is_none());
    assert!(resolve("//new", &harness()).is_none());
}

#[test]
fn suggestions_include_five_locals_then_unshadowed_harness_commands() {
    let harness = harness();
    let suggestions = slash_suggestions("", &harness);
    let labels: Vec<&str> = suggestions.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "/new",
            "/model",
            "/thinking",
            "/attach",
            "/detach",
            "/compact",
            "/plan"
        ]
    );
    let new = &suggestions[0];
    assert!(
        new.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("[prompt]") && detail.contains("new thread"))
    );
    assert_eq!(new.insert, "/new ");
    let compact = suggestions
        .iter()
        .find(|item| item.label == "/compact")
        .expect("harness command suggested");
    assert_eq!(compact.detail.as_deref(), Some("Compact context"));
    assert_eq!(compact.insert, "/compact ");

    let filtered = slash_suggestions("th", &harness);
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec!["/thinking"]
    );
    let harness_filtered = slash_suggestions("pl", &harness);
    assert_eq!(
        harness_filtered
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec!["/plan"]
    );
}

#[test]
fn local_commands_shadow_harness_commands_in_matching_and_resolution() {
    let harness = harness();
    let model = SlashCommand {
        name: "model".into(),
        description: Some("Harness model command".into()),
    };
    assert!(shadows(&model));
    assert!(!shadows(&SlashCommand {
        name: "compact".into(),
        description: None,
    }));
    assert!(find_harness("model", &harness).is_none());
    assert_eq!(
        find_harness("compact", &harness).map(|command| command.name.as_str()),
        Some("compact")
    );
    assert_eq!(
        find_harness("COMPACT", &harness).map(|command| command.name.as_str()),
        Some("compact")
    );

    let local = resolve("/new ship it", &harness).expect("local resolves");
    assert_eq!(
        local,
        ResolvedCommand::Local {
            command: LocalCommand::New,
            args: "ship it",
        }
    );
    assert_eq!(local.args(), "ship it");

    let harness_resolved = resolve("/compact now", &harness).expect("harness resolves");
    match harness_resolved {
        ResolvedCommand::Harness { command, args } => {
            assert_eq!(command.name, "compact");
            assert_eq!(args, "now");
        }
        ResolvedCommand::Local { .. } => panic!("expected harness command"),
    }
    assert!(resolve("/unknown", &harness).is_none());
    assert!(parse_harness("/compact now", &harness).is_some());
    assert!(parse_harness("/model", &harness).is_none());
    assert!(parse_harness("/new hello", &harness).is_none());
}

#[test]
fn local_suggestion_details_include_arguments_and_descriptions() {
    for spec in LOCAL_COMMANDS {
        let suggestion = spec.suggestion();
        assert_eq!(suggestion.label, format!("/{}", spec.slash));
        assert_eq!(suggestion.insert, format!("/{} ", spec.slash));
        let detail = suggestion.detail.expect("detail");
        assert!(detail.contains(spec.description));
        if let Some(args) = spec.args {
            assert!(detail.contains(args));
        }
    }
}

#[test]
fn suggest_commands_parses_only_a_bare_single_line_slash_prefix() {
    let harness = harness();
    let all = suggest_commands("/", &harness).expect("bare slash");
    assert_eq!(
        all.iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec![
            "/new",
            "/model",
            "/thinking",
            "/attach",
            "/detach",
            "/compact",
            "/plan"
        ]
    );
    let filtered = suggest_commands("/th", &harness).expect("prefix");
    assert_eq!(
        filtered
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec!["/thinking"]
    );
    assert!(suggest_commands("/model", &harness).is_some());
    assert!(suggest_commands("/model ", &harness).is_none());
    assert!(suggest_commands("/model arg", &harness).is_none());
    assert!(suggest_commands("/new\narg", &harness).is_none());
    assert!(suggest_commands("plain", &harness).is_none());
    assert!(suggest_commands("", &harness).is_none());
}
