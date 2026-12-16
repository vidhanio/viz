//! Integration tests for shared `/` command parsing.

mod support;

use std::collections::HashSet;

use support::sample_thread;
use viz_client::{
    commands::{
        COMMANDS, CommandId, Surface, known, lookup, on, parse, shadows, slash_suggestions,
    },
    protocol::SlashCommand,
};

#[test]
fn parses_names_aliases_args_and_surfaces() {
    let parsed = parse("/new", Surface::TuiSlash).expect("new");
    assert_eq!(parsed.command, CommandId::New);
    assert_eq!(parsed.args, "");
    let alias = parse("/clear", Surface::DesktopSlash).expect("clear alias");
    assert_eq!(alias.command, CommandId::New);
    let model = parse("/model  opus  ", Surface::DesktopSlash).expect("model args");
    assert_eq!(model.command, CommandId::Model);
    assert_eq!(model.args, "opus");
    let new = parse("/new fix the build", Surface::TuiSlash).expect("new");
    assert_eq!(new.command, CommandId::New);
    assert_eq!(new.args, "fix the build");
    let stop = parse("/stop", Surface::TuiSlash).expect("stop");
    assert_eq!(stop.command, CommandId::Stop);
    assert_eq!(stop.args, "");
    assert!(parse("/find raft election", Surface::DesktopSlash).is_none());
    assert!(parse("/search raft", Surface::TuiSlash).is_none());
    assert!(parse("/usage", Surface::TuiSlash).is_none());
    assert_eq!(
        parse("/usage", Surface::DesktopSlash).map(|parsed| parsed.command),
        Some(CommandId::Usage)
    );
    assert!(parse("/nope", Surface::TuiSlash).is_none());
    assert!(parse("plain text", Surface::TuiSlash).is_none());
    assert!(parse("/model", Surface::DesktopPalette).is_none());
}

#[test]
fn tui_surface_offers_only_implemented_commands_and_hides_the_rest() {
    let ids: Vec<CommandId> = on(Surface::TuiSlash).map(|spec| spec.id).collect();
    assert_eq!(ids, vec![CommandId::New, CommandId::Stop]);
    assert!(lookup("search", Surface::TuiSlash).is_none());
    assert!(lookup("usage", Surface::TuiSlash).is_none());
    assert_eq!(known("model").map(|spec| spec.id), Some(CommandId::Model));
    let harness = vec![
        SlashCommand {
            name: "compact".to_owned(),
            description: Some("Compact context".to_owned()),
        },
        SlashCommand {
            name: "model".to_owned(),
            description: Some("Harness model command".to_owned()),
        },
    ];
    let suggestions = slash_suggestions(Surface::TuiSlash, "", &harness);
    let labels: Vec<&str> = suggestions.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, vec!["/new", "/stop", "/compact"]);
    assert!(
        suggestions[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("[prompt]"))
    );
    let filtered = slash_suggestions(Surface::TuiSlash, "st", &harness);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].label, "/stop");
    assert_eq!(filtered[0].insert, "/stop ");
}

#[test]
fn command_table_and_shadowing_are_consistent() {
    let variants = [
        CommandId::New,
        CommandId::Search,
        CommandId::Model,
        CommandId::Thinking,
        CommandId::HarnessSettings,
        CommandId::Worktree,
        CommandId::Branch,
        CommandId::Attach,
        CommandId::Detach,
        CommandId::Name,
        CommandId::Session,
        CommandId::Diff,
        CommandId::Usage,
        CommandId::Agents,
        CommandId::Cancel,
        CommandId::Continue,
        CommandId::Stop,
        CommandId::Archive,
        CommandId::Unread,
        CommandId::Delete,
    ];
    let ids: HashSet<CommandId> = COMMANDS.iter().map(|spec| spec.id).collect();
    assert_eq!(ids.len(), COMMANDS.len());
    assert_eq!(ids.len(), variants.len());
    for command in variants {
        assert_eq!(command.spec().id, command);
        assert_eq!(COMMANDS.iter().filter(|spec| spec.id == command).count(), 1);
    }
    for spec in COMMANDS {
        if let Some(slash) = spec.slash {
            assert!(spec.named(slash));
            assert!(spec.aliases.iter().all(|alias| spec.named(alias)));
        }
    }
    assert_eq!(
        lookup("harness", Surface::DesktopSlash).map(|spec| spec.id),
        Some(CommandId::Model)
    );
    let harness = SlashCommand {
        name: "model".into(),
        description: None,
    };
    assert!(shadows(&harness, Surface::TuiSlash));
    assert!(shadows(&harness, Surface::DesktopSlash));
    assert!(!shadows(&harness, Surface::DesktopPalette));
    let harness_plain = SlashCommand {
        name: "plan".into(),
        description: None,
    };
    assert!(!shadows(&harness_plain, Surface::TuiSlash));
}

#[test]
fn titles_reflect_thread_state() {
    let mut thread = sample_thread(viz_client::protocol::ThreadId::new(), "Thread");
    assert_eq!(CommandId::Archive.title(Some(&thread)), "Archive thread");
    thread.archived = true;
    assert_eq!(CommandId::Archive.title(Some(&thread)), "Unarchive thread");
    assert_eq!(CommandId::Unread.title(Some(&thread)), "Mark thread unread");
    thread.unread = true;
    assert_eq!(CommandId::Unread.title(Some(&thread)), "Mark thread read");
    assert_eq!(CommandId::New.title(Some(&thread)), "New thread");
}
