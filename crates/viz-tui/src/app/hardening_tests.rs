use crossterm::event::{Event, KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Drafts, Fixture, Workspace,
    theme::{Appearance, Scheme},
};

use super::App;
use crate::{
    Effect, Msg,
    pickers::{DraftTarget, PickerAction},
};

fn fixture_app() -> (Fixture, App) {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    (fixture, app)
}

fn key(code: Code, modifiers: Mods) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(code, modifiers)))
}

fn paste(text: &str) -> Msg {
    Msg::Input(Event::Paste(text.to_owned()))
}

fn render_text(app: &App, fixture: &Fixture) -> String {
    let mut terminal = Terminal::new(TestBackend::new(132, 48)).expect("terminal");
    terminal
        .draw(|frame| {
            let _geometry = app.view(frame, &fixture.fleet, &Drafts::new());
        })
        .expect("render");
    let buffer = terminal.backend().buffer();
    (0..48)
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

#[test]
fn incoming_question_does_not_steal_composer_typing() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(paste("keep the "), &fixture.fleet);
    let _ignored = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(
        app.dialogs.top().is_none(),
        "an incoming question must not hijack mid-typing focus"
    );
    let rendered = render_text(&app, &fixture);
    assert!(
        rendered.contains("Question waiting — press Alt+Q to answer"),
        "{rendered}"
    );
    let _ignored = app.reduce(paste("tests"), &fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(
        matches!(effects.as_slice(), [Effect::Send(key)] if *key == fixture.active_key),
        "{effects:?}"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Answer(..))),
        "typed prompt must not be swallowed as a question answer"
    );
    assert!(app.dialogs.top().is_none());
    let _ignored = app.reduce(key(Code::Char('q'), Mods::ALT), &fixture.fleet);
    assert!(
        matches!(app.dialogs.top(), Some(crate::dialog::Dialog::Form(_))),
        "Alt+Q opens the pending question explicitly"
    );
}

#[test]
fn slash_command_backspace_keeps_base_draft_and_esc_restores_it() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(Msg::Restore("saved draft".into()), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    assert_eq!(app.command_base.as_deref(), Some("saved draft"));
    let _ignored = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attac");
    assert_eq!(app.persisted_text, "saved draft");
    let effects = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::Save(_))),
        "backspacing a local slash command must not save: {effects:?}"
    );
    assert_eq!(app.composer_text(), "/atta");
    assert_eq!(app.persisted_text, "saved draft");
    let effects = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert_eq!(app.composer_text(), "saved draft");
    assert!(app.command_base.is_none());

    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    let effects = app.reduce(paste("notes.txt"), &fixture.fleet);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::Save(_))),
        "{effects:?}"
    );
    let _ignored = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert_eq!(app.composer_text(), "saved draft");
    assert_eq!(app.persisted_text, "saved draft");
}

#[test]
fn new_command_recovers_prompt_when_disconnected() {
    let fixture = Fixture::offline();
    let mut app = App::new(
        fixture.studio_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    app.set_composer("/new fix the build", 18);
    let _ignored = app.composer_changed(&fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.notice.contains("disconnected"));
    assert_eq!(app.composer_text(), "/new fix the build");
    assert_eq!(app.command_base.as_deref(), Some(""));
    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert_eq!(app.composer_text(), "");
}

#[test]
fn external_fleet_update_clears_stale_accepted_settings() {
    let (fixture, mut app) = fixture_app();
    let target = DraftTarget::Thread(fixture.active_key.clone());
    let effects = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target,
            model: Some("claude-sonnet-4".into()),
        },
        &fixture.fleet,
    );
    assert!(matches!(effects.as_slice(), [Effect::UpdateThread { .. }]));
    let mut accepted = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("active summary")
        .clone();
    accepted.settings.model = Some("claude-sonnet-4".into());
    let _ignored = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key.clone(),
            result: Ok(accepted),
        },
        &fixture.fleet,
    );
    assert!(
        app.thread_updates
            .get(&fixture.active_key)
            .is_some_and(|state| state.accepted.is_some())
    );

    let mut external = fixture.fleet.clone();
    let env = external
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    for summary in &mut snapshot.threads {
        if summary.id == fixture.active_key.id {
            summary.settings.model = Some("external-model".into());
        }
    }
    env.workspace = Workspace::from_snapshot(snapshot);
    env.workspace_rev = env.workspace.workspace_rev();
    let _ignored = app.reduce(Msg::Refresh, &external);
    assert!(
        app.thread_updates
            .get(&fixture.active_key)
            .is_none_or(|state| state.accepted.is_none()),
        "stale accepted settings must be cleared when fleet changes externally"
    );
}

#[test]
fn rename_does_not_clear_inflight_unread_clearing() {
    let (fixture, mut app) = fixture_app();
    let source = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("summary")
        .clone();
    let _inserted = app
        .workflow
        .unread_clearing
        .insert(fixture.active_key.clone());
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: crate::effect::MetadataChange::Rename {
                title: "Renamed".into(),
            },
            result: Ok(source.clone()),
        },
        &fixture.fleet,
    );
    assert!(
        app.workflow.unread_clearing.contains(&fixture.active_key),
        "Rename must not clear a concurrent unread-clearing marker"
    );
    let _ignored = app.reduce(
        Msg::MetadataUpdated {
            key: fixture.active_key.clone(),
            change: crate::effect::MetadataChange::AutoRead,
            result: Ok(source),
        },
        &fixture.fleet,
    );
    assert!(!app.workflow.unread_clearing.contains(&fixture.active_key));
}

#[test]
fn partial_slash_command_cannot_submit_hidden_saved_draft() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(Msg::Restore("saved draft".into()), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    let _ignored = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attac");
    let _ignored = app.action(viz_app::actions::Action::OpenModelPicker, &fixture.fleet);
    assert!(app.dialogs.top().is_some());
    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(app.dialogs.top().is_none());
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(
        effects.is_empty(),
        "partial slash command must not submit hidden draft: {effects:?}"
    );
    assert_eq!(app.composer_text(), "/attac");
    assert_eq!(app.persisted_text, "saved draft");
    assert!(
        app.notice.contains("unrecognized command"),
        "{}",
        app.notice
    );
    let effects = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert_eq!(app.composer_text(), "saved draft");
    assert_eq!(app.persisted_text, "saved draft");
}

#[test]
fn backspacing_transient_slash_command_to_empty_restores_base_draft() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(Msg::Restore("saved draft".into()), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    for _ in 0..8 {
        let effects = app.reduce(key(Code::Backspace, Mods::NONE), &fixture.fleet);
        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, Effect::Save(text) if text.is_empty())),
            "backspacing through the slash must never save an empty draft"
        );
    }
    assert_eq!(app.composer_text(), "saved draft");
    assert_eq!(app.persisted_text, "saved draft");
    assert!(app.command_base.is_none());
}

#[test]
fn stale_snapshot_refresh_keeps_newly_opened_and_forked_tabs() {
    let (fixture, mut app) = fixture_app();
    let new_key = viz_app::ThreadKey::new(
        fixture.local_env.clone(),
        viz_app::protocol::ThreadId::new(),
    );
    let _ignored = app.reduce(Msg::Open(new_key.clone()), &fixture.fleet);
    assert!(app.tabs.contains(&new_key));
    let effects = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(
        app.tabs.contains(&new_key),
        "stale workspace snapshots must not prune an unobserved new tab"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Close(key) if key == &new_key)),
        "{effects:?}"
    );
    let _ignored = app.reduce(
        Msg::OpenFailed {
            key: new_key.clone(),
            not_found: true,
        },
        &fixture.fleet,
    );
    let effects = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(!app.tabs.contains(&new_key));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Close(key) if key == &new_key)),
        "{effects:?}"
    );

    let fork_key = viz_app::ThreadKey::new(
        fixture.local_env.clone(),
        viz_app::protocol::ThreadId::new(),
    );
    let _ignored = app.reduce(
        Msg::Forked {
            result: Ok(fork_key.clone()),
        },
        &fixture.fleet,
    );
    assert!(app.tabs.contains(&fork_key));
    let _ignored = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(
        app.tabs.contains(&fork_key),
        "a just-forked tab must survive a stale snapshot refresh"
    );
}

#[test]
fn remote_mention_browsing_omits_local_cwd() {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.studio_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(
        Msg::WorkspaceCwd("/laptop/workspace".into()),
        &fixture.fleet,
    );
    let effects = app.reduce(paste("@"), &fixture.fleet);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::BrowseFiles { .. })),
        "remote mention browsing must not use the laptop default cwd: {effects:?}"
    );
    let Some(crate::popup::InlinePopup::Mention(popup)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(popup.root(), "");

    let mut active_app = App::new(
        fixture.studio_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = active_app.reduce(
        Msg::WorkspaceCwd("/laptop/workspace".into()),
        &fixture.fleet,
    );
    let _ignored = active_app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    let _ignored = active_app.reduce(paste("@"), &fixture.fleet);
    let Some(crate::popup::InlinePopup::Mention(popup)) = active_app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_ne!(popup.root(), "/laptop/workspace");
}
