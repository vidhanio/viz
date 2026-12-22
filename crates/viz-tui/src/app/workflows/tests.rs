//! Synchronous unit tests for W5.4 workflow state machines.
#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "workflow scenarios verify each pure state machine end to end"
)]

use crossterm::event::{Event, KeyCode as Code, KeyEvent, KeyEventKind, KeyModifiers as Mods};
use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Drafts, Fixture, ThreadKey,
    actions::Action,
    protocol::{
        EntryId, GitBranch, GitWorktree, HarnessPresence, SearchHit, SubscriptionId,
        ThreadBaseline, ThreadDeleted, ThreadDetail, ThreadId,
    },
    theme::{Appearance, Scheme},
};

use super::super::App;
use crate::{
    Effect, Geometry, Msg,
    dialog::{Dialog, SearchHitRow},
    effect::MetadataChange,
};

fn fixture_app() -> (Fixture, App) {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(
        Msg::WorkspaceCwd("/home/viz/work/viz".into()),
        &fixture.fleet,
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    (fixture, app)
}

fn key(code: Code, modifiers: Mods) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(code, modifiers)))
}

fn press(code: Code) -> Msg {
    key(code, Mods::NONE)
}

fn paste(text: &str) -> Msg {
    Msg::Input(Event::Paste(text.to_owned()))
}

fn workflow_labels(app: &App) -> Vec<String> {
    match app.dialogs.top() {
        Some(Dialog::Workflow(select)) => select
            .visible()
            .map(|item| item.label.clone())
            .collect::<Vec<_>>(),
        _ => panic!("expected workflow dialog"),
    }
}

fn workflow_hints(app: &App) -> Vec<String> {
    match app.dialogs.top() {
        Some(Dialog::Workflow(select)) => select
            .visible()
            .map(|item| item.hint.clone())
            .collect::<Vec<_>>(),
        _ => panic!("expected workflow dialog"),
    }
}

fn workflow_title(app: &App) -> &'static str {
    match app.dialogs.top() {
        Some(Dialog::Workflow(select)) => select.title(),
        _ => panic!("expected workflow dialog"),
    }
}

fn prompt(app: &App) -> &crate::dialog::TextPrompt {
    match app.dialogs.top() {
        Some(Dialog::Prompt(prompt)) => prompt,
        _ => panic!("expected prompt dialog"),
    }
}

fn search_effect(effects: &[Effect]) -> (u64, String, Vec<viz_app::EnvId>) {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Search {
                request_id,
                query,
                envs,
            } => Some((*request_id, query.clone(), envs.clone())),
            _ => None,
        })
        .expect("search effect")
}

fn render(app: &App, fixture: &Fixture) -> String {
    let mut terminal = Terminal::new(TestBackend::new(132, 44)).expect("terminal");
    terminal
        .draw(|frame| {
            let _geometry = app.view(frame, &fixture.fleet, &Drafts::new());
        })
        .expect("render");
    let buffer = terminal.backend().buffer();
    (0..44)
        .map(|row| {
            (0..132)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hit_row(
    fixture: &Fixture,
    key: &ThreadKey,
    title: &str,
    entry_id: EntryId,
    snippet: &str,
) -> SearchHitRow {
    let _ = fixture;
    SearchHitRow::from_hit(
        key.env.clone(),
        SearchHit {
            thread_id: key.id.clone(),
            entry_id,
            entry_seq: 1,
            thread_title: title.to_owned(),
            snippet: snippet.to_owned(),
            created_at: 0,
        },
    )
}

mod hardening;
mod more;

#[test]
fn search_request_ids_drop_stale_results_and_jump_focuses_entry() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(key(Code::Char('f'), Mods::CONTROL), &fixture.fleet);
    assert!(matches!(app.dialogs.top(), Some(Dialog::Search(_))));
    let first = app.reduce(paste("resolver"), &fixture.fleet);
    let (first_id, query, envs) = search_effect(&first);
    assert_eq!(query, "resolver");
    assert_eq!(envs.len(), 2, "searches every connected environment");
    let second = app.reduce(paste(" state"), &fixture.fleet);
    let (second_id, query, _) = search_effect(&second);
    assert_eq!(query, "resolver state");
    assert!(second_id > first_id);

    let entry = fixture.active_view().entries()[0].clone();
    let stale = hit_row(
        &fixture,
        &fixture.active_key,
        "Stale",
        entry.id.clone(),
        "old",
    );
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id: first_id,
            result: Ok(vec![stale]),
            warning: None,
        },
        &fixture.fleet,
    );
    let Some(Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert!(search.hits().is_empty(), "stale request id must be dropped");
    assert!(search.loading());

    let row = hit_row(
        &fixture,
        &fixture.active_key,
        "Refactor session resolver",
        entry.id.clone(),
        "snippet with resolver state",
    );
    let studio_row = hit_row(
        &fixture,
        &fixture.studio_child_key,
        "Peer review resolver",
        entry.id.clone(),
        "studio snippet",
    );
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id: second_id,
            result: Ok(vec![row, studio_row]),
            warning: None,
        },
        &fixture.fleet,
    );
    let Some(Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert_eq!(search.hits().len(), 2);
    assert!(!search.loading());
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let Some(Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert_eq!(search.selected(), 1);
    let _ignored = app.reduce(press(Code::Up), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(app.dialogs.top().is_none());
    assert!(matches!(effects.as_slice(), [Effect::Restore]));
    assert_eq!(app.active(), Some(&fixture.active_key));
    assert_eq!(app.selected_entry.as_ref(), Some(&entry.id));
    assert_eq!(
        app.pending_focus_entry(&fixture.active_key),
        Some(&entry.id)
    );

    let geometry = Geometry {
        max_scroll: 10,
        focus_scroll: Some(4),
        ..Geometry::default()
    };
    let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    assert_eq!(app.scroll, 4);
    assert!(app.pending_focus_entry(&fixture.active_key).is_none());
}

#[test]
fn search_can_jump_to_another_environment_and_load_history() {
    let (fixture, mut app) = fixture_app();
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.studio_env)
        .expect("studio env");
    let thread_id = fixture.studio_child_key.id.clone();
    let summary = env
        .workspace
        .thread_summary(&thread_id)
        .expect("studio child summary")
        .clone();
    let view = viz_client::ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(ThreadDetail {
            summary,
            available_options: Vec::new(),
            commands: Vec::new(),
            pending_question: None,
            running_turn: None,
            presence: HarnessPresence::Closed,
        }),
        entries: Vec::new(),
        turns: Vec::new(),
        overlay: None,
        has_more: true,
    });
    let snapshot = env.workspace.snapshot().expect("snapshot").clone();
    let mut workspace = viz_app::Workspace::from_snapshot(snapshot);
    workspace.insert_view(thread_id, view);
    env.workspace = workspace;
    let _ignored = app.reduce(key(Code::Char('f'), Mods::CONTROL), &fleet);
    let effects = app.reduce(paste("peer"), &fleet);
    let (request_id, _, _) = search_effect(&effects);
    let entry_id = EntryId::parse("ent_01900000-0000-7000-8000-000000000099").expect("entry id");
    let studio_row = hit_row(
        &fixture,
        &fixture.studio_child_key,
        "Peer review resolver",
        entry_id,
        "peer snippet",
    );
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id,
            result: Ok(vec![studio_row]),
            warning: None,
        },
        &fleet,
    );
    let effects = app.reduce(press(Code::Enter), &fleet);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Restore)),
        "{effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::LoadHistory { .. })),
        "{effects:?}"
    );
    assert_eq!(app.active(), Some(&fixture.studio_child_key));
}

#[test]
fn rename_rejects_empty_and_unchanged_without_touching_drafts() {
    let (fixture, mut app) = fixture_app();
    app.set_composer("draft stays", 11);
    let _ignored = app.action(Action::RenameThread, &fixture.fleet);
    assert_eq!(prompt(&app).title, "Rename thread");
    assert_eq!(prompt(&app).input.text(), "Refactor session resolver");
    let _ignored = app.reduce(key(Code::Char('u'), Mods::CONTROL), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty());
    assert_eq!(prompt(&app).error.as_deref(), Some("title cannot be empty"));
    assert_eq!(app.composer_text(), "draft stays");
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    assert!(app.dialogs.top().is_none());

    let _ignored = app.action(Action::RenameThread, &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.dialogs.top().is_none());
    assert_eq!(app.notice, "rename: title unchanged");
    assert_eq!(app.composer_text(), "draft stays");

    let _ignored = app.action(Action::RenameThread, &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('u'), Mods::CONTROL), &fixture.fleet);
    let _ignored = app.reduce(paste("Renamed thread"), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateMetadata {
            key,
            change: MetadataChange::Rename { title }
        }] if *key == fixture.active_key && title == "Renamed thread"
    ));
    assert_eq!(app.composer_text(), "draft stays");
    let mut updated = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("summary")
        .clone();
    updated.title = "Renamed thread".into();
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: MetadataChange::Rename {
                title: "Renamed thread".into(),
            },
            result: Ok(updated),
        },
        &fixture.fleet,
    );
    assert_eq!(app.notice, "thread renamed");
}

#[test]
fn archive_unarchive_unread_and_delete_confirmation_state_machines() {
    let (fixture, mut app) = fixture_app();
    let effects = app.action(Action::ArchiveThread, &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateMetadata {
            key,
            change: MetadataChange::Archive
        }] if *key == fixture.active_key
    ));
    let mut archived = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("summary")
        .clone();
    archived.archived = true;
    let effects = app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: MetadataChange::Archive,
            result: Ok(archived.clone()),
        },
        &fixture.fleet,
    );
    assert!(app.tabs.is_empty(), "archiving closes the tab");
    assert_eq!(app.notice, "thread archived");
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Close(_)))
    );
    let _ignored = app.reduce(key(Code::Char('x'), Mods::ALT), &fixture.fleet);
    assert!(app.sidebar.show_archived);
    let shown = app.sidebar.rows(&fixture.fleet, &app.steering);
    assert!(
        shown
            .iter()
            .any(|row| row.text.contains("Old experiment") && row.text.contains("(archived)")),
        "archived thread appears when shown"
    );

    let mut archived_fleet = fixture.fleet.clone();
    let env = archived_fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    for summary in &mut snapshot.threads {
        if summary.id == fixture.active_key.id {
            *summary = archived.clone();
        }
    }
    env.workspace = viz_app::Workspace::from_snapshot(snapshot);
    let mut archived_app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = archived_app.reduce(Msg::Open(fixture.active_key.clone()), &archived_fleet);
    let effects = archived_app.action(Action::UnarchiveThread, &archived_fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateMetadata {
            change: MetadataChange::Unarchive,
            ..
        }]
    ));
    let _ignored = archived_app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: MetadataChange::Unarchive,
            result: Ok(fixture
                .fleet
                .summary(&fixture.active_key)
                .expect("summary")
                .clone()),
        },
        &archived_fleet,
    );
    assert_eq!(archived_app.notice, "thread unarchived");

    let mut unread_app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = unread_app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let effects = unread_app.action(Action::ToggleUnread, &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateMetadata {
            change: MetadataChange::SetUnread(true),
            ..
        }]
    ));
    let mut unread = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("summary")
        .clone();
    unread.unread = true;
    let _ignored = unread_app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: MetadataChange::SetUnread(true),
            result: Ok(unread),
        },
        &fixture.fleet,
    );
    assert_eq!(unread_app.notice, "marked unread");
    // Refresh never auto-clears a manually marked unread thread.
    assert!(
        !unread_app
            .reduce(Msg::Refresh, &fixture.fleet)
            .iter()
            .any(|effect| matches!(effect, Effect::UpdateMetadata { .. }))
    );

    let mut delete_app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = delete_app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let _ignored = delete_app.action(Action::DeleteThread, &fixture.fleet);
    let Some(Dialog::Confirm(confirm)) = delete_app.dialogs.top() else {
        panic!("confirm dialog");
    };
    assert_eq!(confirm.title, "Refactor session resolver");
    assert_eq!(
        confirm.worktree.as_deref(),
        Some("/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver")
    );
    let _ignored = delete_app.reduce(press(Code::Esc), &fixture.fleet);
    assert!(delete_app.dialogs.top().is_none());
    let _ignored = delete_app.action(Action::DeleteThread, &fixture.fleet);
    let effects = delete_app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty(), "default Cancel button keeps the thread");
    assert!(delete_app.dialogs.top().is_none());
    let _ignored = delete_app.action(Action::DeleteThread, &fixture.fleet);
    let effects = delete_app.reduce(press(Code::Char('y')), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DeleteThread { key }] if *key == fixture.active_key
    ));
    let effects = delete_app.reduce(
        Msg::ThreadDeleted {
            key: fixture.active_key.clone(),
            result: Ok(ThreadDeleted::Removed {
                path: "/tmp/worktree".into(),
            }),
        },
        &fixture.fleet,
    );
    assert!(delete_app.tabs.is_empty());
    assert!(
        effects
            .iter()
            .position(|effect| matches!(effect, Effect::ClearDraft { .. }))
            .is_some_and(|draft| effects
                .iter()
                .position(|effect| matches!(effect, Effect::Restore))
                .is_none_or(|restore| draft < restore)),
        "draft is cleared before restore: {effects:?}"
    );
    assert!(delete_app.notice.contains("worktree removed"));
}

#[test]
fn opening_unread_thread_auto_marks_read_without_clobbering_manual_unread() {
    let fixture = Fixture::new();
    let idle_key = ThreadKey::new(
        fixture.local_env.clone(),
        ThreadId::parse("thr_01900000-0000-7000-8000-000000000006").expect("fixture id"),
    );
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let effects = app.open(&idle_key, &fixture.fleet);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::UpdateMetadata {
            change: MetadataChange::AutoRead,
            ..
        }
    )));
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: idle_key.clone(),
            change: MetadataChange::AutoRead,
            result: Ok(fixture.fleet.summary(&idle_key).expect("summary").clone()),
        },
        &fixture.fleet,
    );
    let mut read_fleet = fixture.fleet.clone();
    let env = read_fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    for summary in &mut snapshot.threads {
        if summary.id == idle_key.id {
            summary.unread = false;
        }
    }
    env.workspace = viz_app::Workspace::from_snapshot(snapshot);
    let effects = app.action(Action::ToggleUnread, &read_fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateMetadata {
            change: MetadataChange::SetUnread(true),
            ..
        }]
    ));
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: idle_key.clone(),
            change: MetadataChange::SetUnread(true),
            result: Ok(fixture.fleet.summary(&idle_key).expect("summary").clone()),
        },
        &read_fleet,
    );
    assert_eq!(app.notice, "marked unread");
    assert!(app.reduce(Msg::Refresh, &read_fleet).is_empty());
}

fn unread_idle_key(fixture: &Fixture) -> ThreadKey {
    ThreadKey::new(
        fixture.local_env.clone(),
        ThreadId::parse("thr_01900000-0000-7000-8000-000000000006").expect("fixture id"),
    )
}

fn has_auto_read(effects: &[Effect]) -> bool {
    effects.iter().any(|effect| {
        matches!(
            effect,
            Effect::UpdateMetadata {
                change: MetadataChange::AutoRead,
                ..
            }
        )
    })
}

#[test]
fn offline_unread_focus_emits_zero_auto_read_effects_and_does_not_spin() {
    let fixture = Fixture::new();
    let idle_key = unread_idle_key(&fixture);
    let mut offline = fixture.fleet.clone();
    let env = offline
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    env.status = viz_app::ConnectionStatus::Reconnecting {
        error: "offline".into(),
        retry_in: Some(std::time::Duration::from_secs(5)),
    };
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    for _ in 0..3 {
        let effects = app.reduce(Msg::Refresh, &offline);
        assert!(!has_auto_read(&effects), "{effects:?}");
    }
    let effects = app.reduce(Msg::Open(idle_key.clone()), &offline);
    assert!(
        !has_auto_read(&effects),
        "offline focus must not emit AutoRead: {effects:?}"
    );
    assert!(!app.workflow.unread_clearing.contains(&idle_key));
    for _ in 0..3 {
        let effects = app.reduce(Msg::Refresh, &offline);
        assert!(
            !has_auto_read(&effects),
            "offline refresh must not spin AutoRead: {effects:?}"
        );
    }
}

#[test]
fn failed_auto_read_rpc_does_not_retrigger_on_refresh() {
    let fixture = Fixture::new();
    let idle_key = unread_idle_key(&fixture);
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let effects = app.reduce(Msg::Open(idle_key.clone()), &fixture.fleet);
    assert!(has_auto_read(&effects), "{effects:?}");
    assert!(app.workflow.unread_clearing.contains(&idle_key));
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: idle_key.clone(),
            change: MetadataChange::AutoRead,
            result: Err("injected offline failure".into()),
        },
        &fixture.fleet,
    );
    assert!(app.notice.contains("unread: injected offline failure"));
    assert!(
        app.workflow.unread_clearing.contains(&idle_key),
        "failed AutoRead must not clear its clearing guard"
    );
    let effects = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::UpdateMetadata { .. })),
        "failed AutoRead must not re-trigger on Refresh: {effects:?}"
    );
}

#[test]
fn failed_auto_read_guard_clears_on_genuine_tab_switch_and_rearms() {
    let fixture = Fixture::new();
    let idle_key = unread_idle_key(&fixture);
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let effects = app.reduce(Msg::Open(idle_key.clone()), &fixture.fleet);
    assert!(has_auto_read(&effects), "{effects:?}");
    assert!(app.workflow.unread_clearing.contains(&idle_key));
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: idle_key.clone(),
            change: MetadataChange::AutoRead,
            result: Err("offline".into()),
        },
        &fixture.fleet,
    );
    let effects = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(!has_auto_read(&effects), "{effects:?}");
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    assert!(!app.workflow.unread_clearing.contains(&idle_key));
    let effects = app.reduce(Msg::Open(idle_key), &fixture.fleet);
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(
                effect,
                Effect::UpdateMetadata {
                    change: MetadataChange::AutoRead,
                    ..
                }
            ))
            .count(),
        1,
        "returning to the unread tab must emit exactly one AutoRead: {effects:?}"
    );
}

#[test]
fn refresh_prunes_unread_clearing_once_summary_is_read() {
    let fixture = Fixture::new();
    let idle_key = unread_idle_key(&fixture);
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let effects = app.reduce(Msg::Open(idle_key.clone()), &fixture.fleet);
    assert!(has_auto_read(&effects), "{effects:?}");
    assert!(app.workflow.unread_clearing.contains(&idle_key));
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    assert!(!app.workflow.unread_clearing.contains(&idle_key));
    let effects = app.reduce(Msg::Open(idle_key.clone()), &fixture.fleet);
    assert!(has_auto_read(&effects), "{effects:?}");
    assert!(app.workflow.unread_clearing.contains(&idle_key));
    let mut read_fleet = fixture.fleet.clone();
    let env = read_fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    for summary in &mut snapshot.threads {
        if summary.id == idle_key.id {
            summary.unread = false;
        }
    }
    env.workspace = viz_app::Workspace::from_snapshot(snapshot);
    env.workspace_rev = env.workspace.workspace_rev();
    let effects = app.reduce(Msg::Refresh, &read_fleet);
    assert!(!has_auto_read(&effects), "{effects:?}");
    assert!(
        !app.workflow.unread_clearing.contains(&idle_key),
        "Refresh must prune unread_clearing once the summary is read"
    );
}

#[test]
fn reselecting_active_or_closing_other_tab_preserves_manual_unread() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let _ignored = app.action(Action::ToggleUnread, &fixture.fleet);
    assert!(
        app.workflow.manual_unread.contains(&fixture.active_key),
        "marking unread records manual_unread"
    );
    let effects = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    assert!(
        app.workflow.manual_unread.contains(&fixture.active_key),
        "re-selecting the active tab must preserve manual_unread: {effects:?}"
    );
    let _ignored = app.action(Action::CloseOtherTabs, &fixture.fleet);
    assert_eq!(app.active(), Some(&fixture.active_key));
    assert_eq!(app.tabs.len(), 1);
    assert!(
        app.workflow.manual_unread.contains(&fixture.active_key),
        "closing an unrelated tab must preserve manual_unread"
    );
    let _ignored = app.action(Action::NextTab, &fixture.fleet);
    let _ignored = app.action(Action::PrevTab, &fixture.fleet);
    assert!(
        app.workflow.manual_unread.contains(&fixture.active_key),
        "cycling a single tab must preserve manual_unread"
    );
}
