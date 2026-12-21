#![expect(
    clippy::too_many_lines,
    reason = "synchronous reducer interaction tests cover slash, mention, picker, and attachment paths"
)]

use base64::Engine as _;
use crossterm::event::{Event, KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Drafts, Fixture,
    protocol::{AttachmentInput, FileEntry, FileEntryKind, OptionValue, Patch, ThreadSettings},
    theme::{Appearance, Scheme},
};

use super::{App, Focus, Hit};
use crate::{
    Effect, Msg,
    attach::AttachmentMeta,
    dialog::Dialog,
    pickers::{DraftTarget, NewThreadSettings, PickerAction},
    popup::InlinePopup,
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

#[test]
fn slash_popup_filters_navigates_traps_esc_and_accepts_with_tab() {
    let (fixture, mut app) = fixture_app();
    let _effects = app.reduce(paste("/"), &fixture.fleet);
    assert_eq!(
        slash_labels(&app),
        vec![
            "/new",
            "/model",
            "/thinking",
            "/attach",
            "/detach",
            "/compact",
            "/plan"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>()
    );
    assert!(app.dialogs.top().is_none());
    let _ignored = app.reduce(key(Code::Down, Mods::NONE), &fixture.fleet);
    let Some(InlinePopup::Slash(slash)) = app.popup.as_ref() else {
        panic!("slash popup");
    };
    assert_eq!(slash.selected(), 1);
    let _ignored = app.reduce(key(Code::Up, Mods::NONE), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('n'), Mods::CONTROL), &fixture.fleet);
    let Some(InlinePopup::Slash(slash)) = app.popup.as_ref() else {
        panic!("slash popup");
    };
    assert_eq!(slash.selected(), 1);
    let _ignored = app.reduce(key(Code::Char('p'), Mods::CONTROL), &fixture.fleet);
    let Some(InlinePopup::Slash(slash)) = app.popup.as_ref() else {
        panic!("slash popup");
    };
    assert_eq!(slash.selected(), 0);

    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(app.popup.is_none());
    assert_eq!(app.active(), Some(&fixture.active_key));
    assert_eq!(app.notice, "");

    let _ignored = app.reduce(paste("th"), &fixture.fleet);
    assert_eq!(slash_labels(&app), vec!["/thinking"]);
    let effects = app.reduce(key(Code::Tab, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty(), "local command completion stays unsaved");
    assert_eq!(app.composer_text(), "/thinking ");
    assert!(app.popup.is_none());

    app.set_composer("/mo", 3);
    let mut effects = Vec::new();
    app.sync_completion(&fixture.fleet, &mut effects);
    assert_eq!(slash_labels(&app), vec!["/model"]);
    let _ignored = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert_eq!(app.composer_text(), "/model ");
    assert!(app.popup.is_none());
}

#[test]
fn slash_enter_dispatches_local_commands_and_passes_harness_commands() {
    let (fixture, mut app) = fixture_app();
    app.set_composer("/model", 6);
    let mut effects = Vec::new();
    app.sync_completion(&fixture.fleet, &mut effects);
    assert!(matches!(app.popup.as_ref(), Some(InlinePopup::Slash(_))));
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    let Some(Dialog::Catalog(select)) = app.dialogs.top() else {
        panic!("model picker dialog");
    };
    assert_eq!(select.title(), "Choose model");
    assert!(select.visible().any(|item| item.label == "Claude Opus 4"));
    assert!(select.visible().any(|item| item.label == "Claude Sonnet 4"));
    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);

    app.set_composer("/thinking", 9);
    let _effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    let Some(Dialog::Catalog(select)) = app.dialogs.top() else {
        panic!("thinking picker dialog");
    };
    assert_eq!(select.title(), "Thinking level");
    assert!(select.visible().any(|item| item.label == "Default"));
    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);

    app.set_composer("/attach /tmp/shot.png", 21);
    let before = app.persisted_text.clone();
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert_eq!(before, "");
    assert!(matches!(
        effects.as_slice(),
        [Effect::AttachFile {
            target: DraftTarget::Thread(key),
            path,
        }] if *key == fixture.active_key && path == "/tmp/shot.png"
    ));
    assert_eq!(app.composer_text(), before);

    app.set_composer("/attach", 7);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.notice.contains("usage /attach <path>"));

    app.set_composer("/new fix the build", 18);
    let persisted = app.persisted_text.clone();
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchNew { env, prompt }]
            if *env == fixture.local_env && prompt == "fix the build"
    ));
    assert_eq!(app.composer_text(), "");
    assert_eq!(app.persisted_text, persisted);
    let _ignored = app.reduce(
        Msg::Launched {
            env: fixture.local_env.clone(),
            origin: crate::LaunchOrigin::NewThread,
            result: Err("launch failed".into()),
        },
        &fixture.fleet,
    );
    assert!(app.notice.contains("new thread: launch failed"));

    let (empty_fixture, mut empty) = {
        let fixture = Fixture::new();
        let app = App::new(
            fixture.local_env.clone(),
            &Scheme::default_for(Appearance::Dark),
        );
        (fixture, app)
    };
    empty.set_composer("/new", 4);
    let effects = empty.reduce(key(Code::Enter, Mods::NONE), &empty_fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::CreateEmptyThread(env)] if *env == empty_fixture.local_env
    ));

    app.set_composer("/compact now", 12);
    let _saved = app.reduce(paste(""), &fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Send(key)] if *key == fixture.active_key
    ));
}

#[test]
fn detach_command_handles_single_multiple_name_index_and_picker() {
    let (fixture, mut app) = fixture_app();
    let meta = |name: &str| AttachmentMeta {
        name: name.into(),
        mime: "image/png".into(),
        size: 1024,
    };
    let _ignored = app.reduce(
        Msg::DraftAttachments(vec![meta("one.png"), meta("two.png")]),
        &fixture.fleet,
    );
    app.set_composer("/detach", 7);
    let _effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    let Some(Dialog::Catalog(select)) = app.dialogs.top() else {
        panic!("detach picker");
    };
    assert_eq!(select.title(), "Remove attachment");
    assert!(select.visible().any(|item| item.label == "one.png"));
    assert!(select.visible().any(|item| item.label == "two.png"));
    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);

    app.set_composer("/detach two.png", 15);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::DetachAttachment {
                target: DraftTarget::Thread(_),
                index: 1,
            }]
        ),
        "{effects:?}"
    );

    app.set_composer("/detach #1", 10);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DetachAttachment { index: 0, .. }]
    ));

    app.set_composer("/detach missing", 15);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.notice.contains("detach: no attachment matches"));

    let _ignored = app.reduce(
        Msg::DraftAttachments(vec![meta("only.png")]),
        &fixture.fleet,
    );
    app.set_composer("/detach", 7);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DetachAttachment { index: 0, .. }]
    ));
}

#[test]
fn mention_popup_replaces_unicode_token_drills_down_and_drops_stale_results() {
    let (fixture, mut app) = fixture_app();
    let prefix = "检查 ";
    let text = "检查 @src 好";
    app.set_composer(text, prefix.len() + 4);
    let mut effects = Vec::new();
    app.sync_completion(&fixture.fleet, &mut effects);
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert_eq!(mention.query(), "src");
    let request_id = mention.request_id();
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::BrowseFiles {
                env,
                root,
                query,
                request_id: id,
            } if *env == fixture.local_env
                && root == "/home/viz/work/viz"
                && query == "src"
                && *id == request_id
        )),
        "{effects:?}"
    );
    let root = mention.root().to_owned();
    let directory = FileEntry {
        name: "src".into(),
        path: "src".into(),
        kind: FileEntryKind::Directory,
        size: 0,
    };
    let _ignored = app.reduce(
        Msg::MentionFilesLoaded {
            request_id,
            env: fixture.local_env.clone(),
            root: root.clone(),
            query: "src".into(),
            result: Ok(vec![directory]),
        },
        &fixture.fleet,
    );
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    let first = mention.selected_item().expect("selected file");
    assert_eq!(first.badge(), "dir");
    assert_eq!(first.insert, "@src/");

    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Save(text) if text == "检查 @src/ 好"
    )));
    assert_eq!(app.composer_text(), "检查 @src/ 好");
    assert_eq!(app.composer_caret(), prefix.len() + 5);
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("directory drill-down keeps popup open");
    };
    assert_eq!(mention.query(), "src/");
    let next_id = mention.request_id();
    assert!(next_id > request_id);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::BrowseFiles {
            query,
            request_id: id,
            ..
        } if query == "src/" && *id == next_id
    )));

    let nested = FileEntry {
        name: "main.rs".into(),
        path: "src/main.rs".into(),
        kind: FileEntryKind::File,
        size: 10,
    };
    let _ignored = app.reduce(
        Msg::MentionFilesLoaded {
            request_id,
            env: fixture.local_env.clone(),
            root: root.clone(),
            query: "src".into(),
            result: Ok(vec![FileEntry {
                name: "stale.rs".into(),
                path: "src/stale.rs".into(),
                kind: FileEntryKind::File,
                size: 1,
            }]),
        },
        &fixture.fleet,
    );
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert!(
        mention.items().iter().all(|item| item.label != "stale.rs"),
        "stale browse response must be dropped"
    );
    let _ignored = app.reduce(
        Msg::MentionFilesLoaded {
            request_id: next_id,
            env: fixture.local_env.clone(),
            root,
            query: "src/".into(),
            result: Ok(vec![nested]),
        },
        &fixture.fleet,
    );
    let Some(InlinePopup::Mention(mention)) = app.popup.as_ref() else {
        panic!("mention popup");
    };
    assert!(
        mention
            .items()
            .iter()
            .any(|item| item.label == "main.rs" && item.badge() == "file")
    );

    let _ignored = app.reduce(key(Code::Esc, Mods::NONE), &fixture.fleet);
    assert!(app.popup.is_none());
    assert_eq!(app.notice, "");
}

#[test]
fn attachment_only_drafts_submit_and_chips_detach_through_pointer_hits() {
    let (fixture, mut app) = fixture_app();
    app.set_composer("", 0);
    assert!(
        app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet)
            .is_empty()
    );
    let meta = AttachmentMeta {
        name: "shot.png".into(),
        mime: "image/png".into(),
        size: 12 * 1024,
    };
    let _ignored = app.reduce(Msg::DraftAttachments(vec![meta]), &fixture.fleet);
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Send(key)] if *key == fixture.active_key
    ));

    let (empty_fixture, mut empty) = {
        let fixture = Fixture::new();
        (
            fixture.clone(),
            App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark)),
        )
    };
    let _ignored = empty.reduce(
        Msg::DraftAttachments(vec![AttachmentMeta {
            name: "shot.png".into(),
            mime: "image/png".into(),
            size: 12 * 1024,
        }]),
        &empty_fixture.fleet,
    );
    let effects = empty.reduce(key(Code::Enter, Mods::NONE), &empty_fixture.fleet);
    assert!(matches!(effects.as_slice(), [Effect::LaunchDraft { .. }]));

    let mut drafts = Drafts::new();
    let _revision = drafts.add_attachment(
        &fixture.active_key,
        AttachmentInput {
            name: "shot.png".into(),
            mime: "image/png".into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(vec![0_u8; 12 * 1024]),
        },
    );
    let mut terminal = Terminal::new(TestBackend::new(130, 40)).expect("terminal");
    let mut geometry = None;
    terminal
        .draw(|frame| {
            geometry = Some(app.view(frame, &fixture.fleet, &drafts));
        })
        .expect("render");
    let geometry = geometry.expect("geometry");
    let buffer = terminal.backend().buffer();
    let rendered: String = buffer
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        rendered.contains("📎") && rendered.contains("shot.png · 12 KB"),
        "{rendered}"
    );
    let (rect, _) = geometry
        .hits
        .iter()
        .find(|(_, hit)| matches!(hit, Hit::Detach(0)))
        .expect("chip hit");
    let column = rect.x.saturating_add(1);
    let row = rect.y;
    let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    let click = Msg::Input(Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column,
        row,
        modifiers: Mods::NONE,
    }));
    let effects = app.reduce(click, &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DetachAttachment {
            target: DraftTarget::Thread(key),
            index: 0,
        }] if *key == fixture.active_key
    ));
    assert_eq!(app.focus, Focus::Composer);
}

#[test]
fn picker_actions_validate_and_update_active_and_new_draft_targets() {
    let (fixture, mut app) = fixture_app();
    let active = DraftTarget::Thread(fixture.active_key.clone());
    let effects = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: active.clone(),
            model: Some("claude-sonnet-4".into()),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateThread {
            key,
            harness: Patch::Unchanged,
            settings: ThreadSettings {
                model: Some(model),
                thinking: Some(thinking),
                ..
            },
        }] if *key == fixture.active_key
            && model == "claude-sonnet-4"
            && thinking == "high"
    ));

    let effects = app.dispatch_picker_action(
        PickerAction::ChooseThinking {
            target: active.clone(),
            thinking: None,
        },
        &fixture.fleet,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateThread { settings, .. }] if settings.thinking.is_none()
    ));

    let effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: active.clone(),
            harness: "codex".into(),
        },
        &fixture.fleet,
    );
    assert!(
        effects.is_empty(),
        "busy active thread blocks harness switch"
    );
    assert!(app.notice.contains("cannot switch harness"));

    let effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: active,
            harness: "dsh".into(),
        },
        &fixture.fleet,
    );
    assert!(effects.is_empty());
    assert!(app.notice.contains("unavailable"));

    let new_target = DraftTarget::New(fixture.local_env.clone());
    let effects = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: new_target.clone(),
            harness: "claude".into(),
        },
        &fixture.fleet,
    );
    assert!(effects.is_empty());
    let _ignored = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: new_target.clone(),
            model: Some("claude-opus-4".into()),
        },
        &fixture.fleet,
    );
    let _ignored = app.dispatch_picker_action(
        PickerAction::ChooseThinking {
            target: new_target.clone(),
            thinking: Some("high".into()),
        },
        &fixture.fleet,
    );
    let _ignored = app.dispatch_picker_action(
        PickerAction::ChooseOption {
            target: new_target.clone(),
            id: "speed".into(),
            value: OptionValue::Select("fast".into()),
        },
        &fixture.fleet,
    );
    let pending = app.pending_new_settings(&fixture.local_env);
    assert_eq!(pending.harness.as_deref(), Some("claude"));
    assert_eq!(pending.model.as_deref(), Some("claude-opus-4"));
    assert_eq!(pending.thinking.as_deref(), Some("high"));
    assert_eq!(
        pending.options.get("speed"),
        Some(&OptionValue::Select("fast".into()))
    );
    let _ignored = app.dispatch_picker_action(
        PickerAction::ChooseModel {
            target: new_target.clone(),
            model: Some("missing-model".into()),
        },
        &fixture.fleet,
    );
    let pending = app.pending_new_settings(&fixture.local_env);
    assert!(pending.thinking.is_none(), "incompatible thinking reset");
    let _ignored = app.dispatch_picker_action(
        PickerAction::ChooseHarness {
            target: new_target,
            harness: "codex".into(),
        },
        &fixture.fleet,
    );
    let pending = app.pending_new_settings(&fixture.local_env);
    assert_eq!(
        pending,
        NewThreadSettings {
            harness: Some("codex".into()),
            ..NewThreadSettings::default()
        }
    );

    let effects = app.dispatch_picker_action(
        PickerAction::RefreshCatalog {
            env: fixture.local_env.clone(),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::RefreshHarnesses { env }] if *env == fixture.local_env
    ));
    let _ignored = app.reduce(
        Msg::ThreadUpdated {
            key: fixture.active_key.clone(),
            result: Err("invalid_input: bad option".into()),
        },
        &fixture.fleet,
    );
    assert!(app.notice.contains("invalid_input: bad option"));
}

#[test]
fn text_option_dialog_submits_a_custom_option_value() {
    let (fixture, mut app) = fixture_app();
    let active = DraftTarget::Thread(fixture.active_key.clone());
    let _effects = app.dispatch_picker_action(
        PickerAction::OpenTextOption {
            target: active,
            id: "custom_text".into(),
        },
        &fixture.fleet,
    );
    assert!(matches!(app.dialogs.top(), Some(Dialog::Text(_))));
    for ch in "terse".chars() {
        let _ignored = app.reduce(key(Code::Char(ch), Mods::NONE), &fixture.fleet);
    }
    let effects = app.reduce(key(Code::Enter, Mods::NONE), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::UpdateThread { settings, .. }]
            if settings.options.get("custom_text")
                == Some(&OptionValue::Select("terse".into()))
    ));
    assert!(app.dialogs.top().is_none());
}
