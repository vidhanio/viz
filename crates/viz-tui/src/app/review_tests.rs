#![expect(
    clippy::too_many_lines,
    reason = "review regression scenarios stay linear per behavior"
)]

use std::collections::BTreeMap;

use crossterm::event::{Event, KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    ConnectionStatus, Drafts, Fixture, Workspace,
    protocol::{
        FileEntry, FileEntryKind, HarnessOption, Knowledge, OptionCategory, OptionChoice,
        OptionKind, Patch, SubscriptionId, ThreadBaseline, ThreadSettings, ThreadStatus,
    },
    theme::{Appearance, Scheme},
};

use super::App;
use crate::{
    Effect, Msg,
    app::Focus,
    attach::AttachmentMeta,
    pickers::{DraftTarget, PickerAction},
    popup::InlinePopup,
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

fn slash_labels(app: &App) -> Vec<String> {
    match app.popup.as_ref().expect("slash popup") {
        InlinePopup::Slash(slash) => slash
            .items()
            .iter()
            .map(|item| item.label.clone())
            .collect(),
        InlinePopup::Mention(_) => panic!("expected slash popup"),
    }
}

fn choice(value: &str, name: &str) -> OptionChoice {
    OptionChoice {
        value: value.into(),
        name: name.into(),
        description: None,
        group: None,
    }
}

fn live_thinking_fleet(
    fixture: &Fixture,
    catalog: &BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
    live_choices: Vec<OptionChoice>,
) -> viz_app::FleetState {
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let summary = env
        .workspace
        .thread_summary(&fixture.active_key.id)
        .expect("active summary")
        .clone();
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    for harness in &mut snapshot.harnesses {
        if harness.id == "claude" {
            harness.model_thinking = catalog.clone();
        }
    }
    let mut workspace = Workspace::from_snapshot(snapshot);
    let mut detail = env
        .workspace
        .thread(&summary.id)
        .expect("active view")
        .detail()
        .clone();
    detail.summary.status = ThreadStatus::Idle;
    detail.summary.harness = Some("claude".into());
    detail.summary.settings = ThreadSettings {
        model: Some("live-model".into()),
        thinking: Some("high".into()),
        options: BTreeMap::new(),
    };
    detail.running_turn = None;
    detail.available_options = vec![
        HarnessOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some(OptionCategory::Model),
            kind: OptionKind::Select {
                value: "live-model".into(),
                choices: vec![
                    choice("live-model", "Live"),
                    choice("known-dest", "Known"),
                    choice("unsupported-dest", "Unsupported"),
                    choice("unknown-dest", "Unknown"),
                ],
            },
        },
        HarnessOption {
            id: "effort".into(),
            name: "Effort".into(),
            description: None,
            category: Some(OptionCategory::ThoughtLevel),
            kind: OptionKind::Select {
                value: "high".into(),
                choices: live_choices,
            },
        },
    ];
    let baseline = ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries: Vec::new(),
        turns: Vec::new(),
        overlay: None,
        has_more: false,
    };
    workspace.insert_view(summary.id, viz_client::ThreadView::from_baseline(baseline));
    env.workspace = workspace;
    env.workspace_rev = env.workspace.workspace_rev();
    fleet
}

#[test]
fn switching_from_live_known_clears_incompatible_thinking() {
    let fixture = Fixture::new();
    let cases = [
        (
            "known-dest",
            Some(Knowledge::Known(vec![choice("medium", "Medium")])),
        ),
        ("unsupported-dest", Some(Knowledge::Unsupported)),
        ("unknown-dest", None),
    ];
    for (destination, knowledge) in cases {
        let mut catalog = BTreeMap::new();
        if let Some(knowledge) = knowledge {
            let _previous = catalog.insert(destination.to_owned(), knowledge);
        }
        let fleet = live_thinking_fleet(
            &fixture,
            &catalog,
            vec![choice("low", "Low"), choice("high", "High")],
        );
        let mut app = App::new(
            fixture.local_env.clone(),
            &Scheme::default_for(Appearance::Dark),
        );
        let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fleet);
        let effects = app.dispatch_picker_action(
            PickerAction::ChooseModel {
                target: DraftTarget::Thread(fixture.active_key.clone()),
                model: Some(destination.into()),
            },
            &fleet,
        );
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::UpdateThread { settings, .. }]
                    if settings.model.as_deref() == Some(destination)
                        && settings.thinking.is_none()
            ),
            "{destination}: {effects:?}"
        );
    }
}

#[test]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "test helper scans effects for the first browse request"
)]
fn empty_and_failed_mention_popups_do_not_trap_keys() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(paste("@qqqqzzzz"), &fixture.fleet);
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(mention.items().len(), 0);
    for (code, modifiers) in [
        (Code::Up, Mods::NONE),
        (Code::Down, Mods::NONE),
        (Code::Tab, Mods::NONE),
        (Code::Enter, Mods::NONE),
        (Code::Char('p'), Mods::CONTROL),
        (Code::Char('n'), Mods::CONTROL),
    ] {
        assert!(
            app.popup_key(KeyEvent::new(code, modifiers), &fixture.fleet)
                .is_none(),
            "zero-row mention popup trapped {code:?}"
        );
    }
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Send(key)] if *key == fixture.active_key
    ));

    let (fixture, mut failed) = fixture_app();
    let effects = failed.reduce(paste("@qqqqzzzz"), &fixture.fleet);
    let (env, root, query, request_id) = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::BrowseFiles {
                env,
                root,
                query,
                request_id,
            } => Some((env.clone(), root.clone(), query.clone(), *request_id)),
            _ => None,
        })
        .expect("browse effect");
    let _ignored = failed.reduce(
        Msg::MentionFilesLoaded {
            request_id,
            env,
            root,
            query,
            result: Err("disconnected".into()),
        },
        &fixture.fleet,
    );
    assert!(failed.notice.contains("mention: disconnected"));
    let Some(InlinePopup::Mention(mention)) = failed.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(mention.items().len(), 0);
    let effects = failed.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(effects.as_slice(), [Effect::Send(_)]));

    let (fixture, mut empty_result) = fixture_app();
    let effects = empty_result.reduce(paste("@qqqqzzzz"), &fixture.fleet);
    let (env, root, query, request_id) = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::BrowseFiles {
                env,
                root,
                query,
                request_id,
            } => Some((env.clone(), root.clone(), query.clone(), *request_id)),
            _ => None,
        })
        .expect("browse effect");
    let _ignored = empty_result.reduce(
        Msg::MentionFilesLoaded {
            request_id,
            env,
            root,
            query,
            result: Ok(vec![FileEntry {
                name: "other.txt".into(),
                path: "other.txt".into(),
                kind: FileEntryKind::File,
                size: 1,
            }]),
        },
        &fixture.fleet,
    );
    let Some(InlinePopup::Mention(mention)) = empty_result.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(mention.items().len(), 0);
    let effects = empty_result.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(effects.as_slice(), [Effect::Send(_)]));
}

#[test]
fn disconnected_mention_popup_does_not_trap_keys() {
    let fixture = Fixture::new();
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    env.status = ConnectionStatus::Reconnecting {
        error: "offline".into(),
        retry_in: None,
    };
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fleet);
    let _ignored = app.reduce(paste("@qqqqzzzz"), &fleet);
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(mention.items().len(), 0);
    assert!(
        app.popup_key(KeyEvent::new(Code::Enter, Mods::NONE), &fleet)
            .is_none()
    );
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fleet);
    assert!(effects.is_empty());
    assert!(app.notice.contains("disconnected"));
}

#[test]
fn failed_new_command_keeps_visible_composer_and_draft_in_sync() {
    let (fixture, mut app) = fixture_app();
    let meta = AttachmentMeta {
        name: "clip.png".into(),
        mime: "image/png".into(),
        size: 128,
    };
    let _ignored = app.reduce(Msg::Restore("saved draft".into()), &fixture.fleet);
    let _ignored = app.reduce(Msg::DraftAttachments(vec![meta]), &fixture.fleet);
    app.set_composer("", 0);
    let _ignored = app.reduce(paste("/"), &fixture.fleet);
    let _ignored = app.reduce(paste("new fix the build"), &fixture.fleet);
    assert_eq!(app.composer_text(), "/new fix the build");
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.iter().any(|effect| {
        matches!(effect, Effect::LaunchNew { prompt, .. } if prompt == "fix the build")
    }));
    assert_eq!(app.composer_text(), "saved draft");
    assert_eq!(app.draft_attachments.len(), 1);

    let effects = app.reduce(
        Msg::Launched {
            env: fixture.local_env.clone(),
            origin: crate::LaunchOrigin::NewThread,
            result: Err("rejected".into()),
        },
        &fixture.fleet,
    );
    assert!(effects.is_empty());
    assert!(app.notice.contains("new thread: rejected"));
    assert_eq!(app.composer_text(), "/new fix the build");
    assert_eq!(app.persisted_text, "saved draft");
    assert_eq!(app.command_base.as_deref(), Some("saved draft"));
    assert_eq!(app.draft_attachments.len(), 1);
    let effects = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert_eq!(app.composer_text(), "saved draft");
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Send(key)] if *key == fixture.active_key
    ));
}

#[test]
fn only_exact_single_line_local_commands_skip_draft_saving() {
    let (fixture, mut app) = fixture_app();
    let effects = app.reduce(paste("/model"), &fixture.fleet);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Save(_)))
    );
    assert_eq!(app.persisted_text, "");

    let (fixture, mut harness) = fixture_app();
    let effects = harness.reduce(paste("/compact"), &fixture.fleet);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Save(text) if text == "/compact"))
    );
    let effects = harness.reduce(paste("\nwith context"), &fixture.fleet);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Save(text) if text == "/compact\nwith context"))
    );
    assert_eq!(harness.persisted_text, "/compact\nwith context");
}

#[test]
fn new_draft_slash_suggestions_follow_pending_harness() {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let target = DraftTarget::New(fixture.local_env.clone());
    let _effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: target.clone(),
            harness: "codex".into(),
        },
        &fixture.fleet,
    );
    let _ignored = app.reduce(paste("/"), &fixture.fleet);
    let labels = slash_labels(&app);
    assert!(labels.iter().any(|label| label == "/review"), "{labels:?}");
    assert!(
        !labels.iter().any(|label| label == "/compact"),
        "{labels:?}"
    );

    let _effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target,
            harness: "codex".into(),
        },
        &fixture.fleet,
    );
    assert_eq!(
        app.pending_new_settings(&fixture.local_env)
            .harness
            .as_deref(),
        Some("codex")
    );
}

#[test]
fn reselecting_effective_new_thread_harness_preserves_pending_settings() {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let target = DraftTarget::New(fixture.local_env.clone());
    let _effects = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: target.clone(),
            model: Some("claude-opus-4".into()),
        },
        &fixture.fleet,
    );
    let _effects = app.dispatch_picker_action(
        PickerAction::ChooseThinking {
            target: target.clone(),
            thinking: Some("high".into()),
        },
        &fixture.fleet,
    );
    let effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target,
            harness: "claude".into(),
        },
        &fixture.fleet,
    );
    assert!(effects.is_empty());
    let pending = app.pending_new_settings(&fixture.local_env);
    assert_eq!(pending.model.as_deref(), Some("claude-opus-4"));
    assert_eq!(pending.thinking.as_deref(), Some("high"));
}

#[test]
fn rapid_thread_updates_queue_and_merge_until_accepted() {
    let (fixture, mut app) = fixture_app();
    let active = DraftTarget::Thread(fixture.active_key.clone());
    let first = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: active.clone(),
            model: Some("claude-sonnet-4".into()),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        first.as_slice(),
        [Effect::UpdateThread { settings, .. }]
            if settings.model.as_deref() == Some("claude-sonnet-4")
                && settings.thinking.as_deref() == Some("high")
    ));
    let second = app.dispatch_picker_action(
        PickerAction::ChooseThinking {
            target: active,
            thinking: Some("low".into()),
        },
        &fixture.fleet,
    );
    assert!(second.is_empty(), "second update waits for the first ack");

    let mut accepted_high = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("active summary")
        .clone();
    accepted_high.settings = ThreadSettings {
        model: Some("claude-sonnet-4".into()),
        thinking: Some("high".into()),
        options: accepted_high.settings.options.clone(),
    };
    let queued = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key.clone(),
            result: Ok(accepted_high),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        queued.as_slice(),
        [Effect::UpdateThread { settings, .. }]
            if settings.model.as_deref() == Some("claude-sonnet-4")
                && settings.thinking.as_deref() == Some("low")
    ));

    let mut accepted_low = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("active summary")
        .clone();
    accepted_low.settings = ThreadSettings {
        model: Some("claude-sonnet-4".into()),
        thinking: Some("low".into()),
        options: accepted_low.settings.options.clone(),
    };
    let settled = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key.clone(),
            result: Ok(accepted_low),
        },
        &fixture.fleet,
    );
    assert!(settled.is_empty());
    assert_eq!(app.notice, "settings updated");
}

#[test]
fn completion_popup_renders_only_when_composer_is_focused() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(paste("/"), &fixture.fleet);
    let render = |app: &App| -> String {
        let mut terminal = Terminal::new(TestBackend::new(130, 40)).expect("terminal");
        terminal
            .draw(|frame| {
                let _geometry = app.view(frame, &fixture.fleet, &Drafts::new());
            })
            .expect("render");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    };
    assert!(render(&app).contains("Commands ·"));
    app.focus = Focus::Sidebar;
    assert!(!render(&app).contains("Commands ·"));
}

#[test]
fn attach_action_captures_non_local_slash_draft_as_command_base() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(paste("/"), &fixture.fleet);
    let _ignored = app.reduce(paste("compact review the changes"), &fixture.fleet);
    assert_eq!(app.composer_text(), "/compact review the changes");
    assert_eq!(app.persisted_text, "/compact review the changes");
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    assert_eq!(
        app.command_base.as_deref(),
        Some("/compact review the changes")
    );
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(
        app.command_base.as_deref(),
        Some("/compact review the changes")
    );
    let _ignored = app.reduce(paste("notes.txt"), &fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::AttachFile { path, .. }] if path == "notes.txt"
    ));
    assert_eq!(app.composer_text(), "/compact review the changes");
    assert_eq!(app.persisted_text, "/compact review the changes");
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::Save(_)))
    );
}

#[test]
fn repeated_attach_action_preserves_original_draft_base() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(paste("draft base"), &fixture.fleet);
    assert_eq!(app.composer_text(), "draft base");
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.command_base.as_deref(), Some("draft base"));
    let _ignored = app.reduce(key(Code::Char('a'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    assert_eq!(app.command_base.as_deref(), Some("draft base"));
    let _ignored = app.reduce(paste("notes.txt"), &fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::AttachFile { path, .. }] if path == "notes.txt"
    ));
    assert_eq!(app.composer_text(), "draft base");
    assert_eq!(app.persisted_text, "draft base");
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::Save(_)))
    );
}

#[test]
fn late_launch_failure_does_not_touch_switched_tab_composer() {
    let (fixture, mut app) = fixture_app();
    app.set_composer("/new first prompt", "/new first prompt".len());
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(effects.as_slice(), [Effect::LaunchNew { .. }]));

    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    let _ignored = app.reduce(Msg::Restore("studio draft".into()), &fixture.fleet);
    app.set_composer("/attach ", "/attach ".len());
    let _ignored = app.composer_changed(&fixture.fleet);
    assert_eq!(app.composer_text(), "/attach ");
    assert_eq!(app.persisted_text, "studio draft");

    let effects = app.reduce(
        Msg::Launched {
            env: fixture.local_env.clone(),
            origin: crate::LaunchOrigin::NewThread,
            result: Err("late failure".into()),
        },
        &fixture.fleet,
    );
    assert_eq!(
        effects.len(),
        1,
        "switched-tab failure must recover into the new-thread draft"
    );
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::RecoverNewThreadDraft { env, text }]
                if *env == fixture.local_env && text == "/new first prompt"
        ),
        "{effects:?}"
    );
    assert_eq!(app.composer_text(), "/attach ");
    assert_eq!(app.persisted_text, "studio draft");
    assert!(app.notice.contains("new thread: late failure"));
    assert!(
        app.notice.contains("prompt saved in new-thread draft"),
        "{}",
        app.notice
    );
}

#[test]
fn queued_harness_switch_is_preserved_when_selecting_model_before_first_ack() {
    let fixture = Fixture::new();
    let fleet = live_thinking_fleet(&fixture, &BTreeMap::new(), Vec::new());
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fleet);
    let active = DraftTarget::Thread(fixture.active_key.clone());
    let first = app.dispatch_picker_action(
        PickerAction::ChooseThinking {
            target: active.clone(),
            thinking: Some("low".into()),
        },
        &fleet,
    );
    assert!(matches!(
        first.as_slice(),
        [Effect::UpdateThread { settings, .. }] if settings.thinking.as_deref() == Some("low")
    ));
    let harness = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: active.clone(),
            harness: "codex".into(),
        },
        &fleet,
    );
    assert!(harness.is_empty());
    let model = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: active,
            model: Some("gpt-6.3-astra".into()),
        },
        &fleet,
    );
    assert!(model.is_empty());

    let mut accepted_low = fleet.summary(&fixture.active_key).expect("summary").clone();
    accepted_low.harness = Some("claude".into());
    accepted_low.settings = ThreadSettings {
        model: Some("live-model".into()),
        thinking: Some("low".into()),
        options: BTreeMap::new(),
    };
    let queued = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key.clone(),
            result: Ok(accepted_low),
        },
        &fleet,
    );
    assert!(matches!(
        queued.as_slice(),
        [Effect::UpdateThread {
            harness: Patch::Set(id),
            settings,
            ..
        }] if id == "codex"
            && settings.model.as_deref() == Some("gpt-6.3-astra")
    ));

    let mut accepted_switch = fleet.summary(&fixture.active_key).expect("summary").clone();
    accepted_switch.harness = Some("codex".into());
    accepted_switch.settings = ThreadSettings {
        model: Some("gpt-6.3-astra".into()),
        thinking: None,
        options: BTreeMap::new(),
    };
    let settled = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key,
            result: Ok(accepted_switch),
        },
        &fleet,
    );
    assert!(settled.is_empty());
}
