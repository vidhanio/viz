use viz_app::{
    Fixture,
    protocol::{FileEntry, FileEntryKind, SlashCommand},
};

use super::{InlinePopup, PopupKey, harness_commands, sync_popup};
use crate::Effect;

fn commands() -> Vec<SlashCommand> {
    vec![
        SlashCommand {
            name: "compact".into(),
            description: Some("Compact".into()),
        },
        SlashCommand {
            name: "plan".into(),
            description: None,
        },
    ]
}

#[test]
fn harness_commands_prefer_live_then_catalog_default() {
    let fixture = Fixture::new();
    let catalog = harness_commands(
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        None,
    );
    assert_eq!(
        catalog
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        vec!["compact", "plan"]
    );
    let fleet = fixture.fleet.clone();
    let no_active = harness_commands(&fleet, None, &fixture.local_env, None);
    assert_eq!(no_active.len(), 2);
    let codex = harness_commands(&fleet, None, &fixture.local_env, Some("codex"));
    assert_eq!(
        codex
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>(),
        vec!["review"]
    );
    let absent = viz_app::EnvId::parse("absent").expect("env");
    let empty = harness_commands(&fleet, Some(&fixture.active_key), &absent, None);
    assert_eq!(empty.len(), 0);
}

#[test]
fn slash_sync_filters_and_honors_dismissal() {
    let fixture = Fixture::new();
    let mut next_request_id = 0;
    let mut effects = Vec::new();
    let (popup, sync) = sync_popup(
        None,
        None,
        "/mo",
        3,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    effects.extend(sync.effects);
    assert!(effects.is_empty());
    let Some(InlinePopup::Slash(slash)) = popup else {
        panic!("slash popup");
    };
    assert_eq!(slash.items().len(), 1);
    assert_eq!(slash.items()[0].label, "/model");
    let key = PopupKey::Slash("/mo".into());
    let (dismissed, _) = sync_popup(
        Some(InlinePopup::Slash(slash)),
        Some(&key),
        "/mo",
        3,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    assert!(dismissed.is_none());
    let (closed, _) = sync_popup(
        None,
        None,
        "/model now",
        10,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    assert!(closed.is_none());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks monotonic requests, local dir drill-down, and file selection"
)]
fn mention_sync_emits_monotonic_browse_requests_and_accepts_directory() {
    let fixture = Fixture::new();
    let mut next_request_id = 0;
    let (first, sync) = sync_popup(
        None,
        None,
        "ask @src please",
        8,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    let Some(InlinePopup::Mention(mention)) = first else {
        panic!("mention popup");
    };
    assert_eq!(mention.query(), "src");
    assert_eq!(mention.root(), "/home/viz/work/viz");
    let first_id = mention.request_id();
    assert!(matches!(
        sync.effects.as_slice(),
        [Effect::BrowseFiles { query, request_id, .. }]
            if query == "src" && *request_id == first_id
    ));
    let (same, sync) = sync_popup(
        Some(InlinePopup::Mention(mention)),
        None,
        "ask @src please",
        8,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    let Some(InlinePopup::Mention(mut mention)) = same else {
        panic!("mention popup");
    };
    assert!(sync.effects.is_empty(), "same token must not refetch");
    mention.set_files(
        vec![FileEntry {
            name: "src".into(),
            path: "src".into(),
            kind: FileEntryKind::Directory,
            size: 0,
        }],
        &fixture.fleet,
    );
    assert!(
        mention
            .items()
            .iter()
            .any(|item| item.label == "src" && item.badge() == "dir")
    );
    assert_eq!(mention.selected(), 0);
    assert_eq!(
        mention.accept("ask @src please"),
        Some(("ask @src/ please".into(), "ask @src/".len()))
    );
    let (changed, sync) = sync_popup(
        Some(InlinePopup::Mention(mention)),
        None,
        "ask @src/ please",
        9,
        &fixture.fleet,
        Some(&fixture.active_key),
        &fixture.local_env,
        "/tmp",
        &commands(),
        &mut next_request_id,
    );
    let Some(InlinePopup::Mention(mention)) = changed else {
        panic!("directory drill-down popup");
    };
    assert_eq!(mention.query(), "src/");
    assert!(mention.request_id() > first_id);
    assert!(matches!(
        sync.effects.as_slice(),
        [Effect::BrowseFiles { query, .. }] if query == "src/"
    ));
}
