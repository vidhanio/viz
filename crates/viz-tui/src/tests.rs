use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use viz_app::{
    Drafts, Fixture, ThreadKey,
    protocol::QuestionAnswer,
    theme::{Appearance, Scheme},
};

use crate::{App, Effect, Msg, keymap};

fn shell(fixture: &Fixture) -> App {
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Light),
    );
    let effects = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Restore, Effect::Open(_)]
    ));
    app
}
fn press(code: KeyCode) -> Msg {
    Msg::Input(Event::Key(code.into()))
}
#[test]
fn chords_are_unique_and_intercept_composer_input() {
    for (index, binding) in keymap::ACTIONS.iter().enumerate() {
        let key = KeyEvent::new(binding.code, binding.modifiers);
        assert_eq!(keymap::lookup(key), Some(binding.command));
        assert!(
            !keymap::ACTIONS[..index]
                .iter()
                .any(|other| other.modifiers == key.modifiers && other.code == key.code)
        );
    }
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let palette = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert!(
        app.reduce(Msg::Input(Event::Key(palette)), &fixture.fleet)
            .is_empty()
    );
    let id = fixture.studio_child_key.id.to_string();
    assert!(
        app.reduce(Msg::Input(Event::Paste(id)), &fixture.fleet)
            .is_empty()
    );
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(
        matches!(effects.as_slice(),[Effect::Restore,Effect::Open(key)] if *key==fixture.studio_child_key)
    );
    assert_eq!(app.composer.lines(), [""]);
}
#[test]
fn busy_enter_preserves_later_edits_and_peer_draft() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    assert!(app.busy(&fixture.fleet));
    let mut drafts = Drafts::new();
    let key = &fixture.active_key;
    let peer = ThreadKey::new(fixture.studio_env, key.id.clone());
    drafts.set_text(&peer, "studio");
    let input = app.reduce(Msg::Input(Event::Paste("steer".into())), &fixture.fleet);
    if let [Effect::Save(text)] = input.as_slice() {
        drafts.set_text(key, text);
    }
    let newline = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    assert!(
        matches!(app.reduce(Msg::Input(Event::Key(newline)),&fixture.fleet).as_slice(),[Effect::Save(text)] if text=="steer\n")
    );
    assert!(
        matches!(app.reduce(press(KeyCode::Enter),&fixture.fleet).as_slice(),[Effect::Send(thread)] if thread==key)
    );
    let submitted = drafts.begin_submission(key).expect("steer");
    drafts.set_text(key, "new edit");
    assert!(!drafts.ack_submission(key, submitted.revision));
    assert_eq!(drafts.text(key), "new edit");
    assert_eq!(drafts.text(&peer), "studio");
}
#[test]
fn form_keeps_edits_on_refresh_and_traps_enter() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    for msg in [
        Msg::Refresh,
        press(KeyCode::Left),
        press(KeyCode::Tab),
        press(KeyCode::Char('!')),
        Msg::Refresh,
        press(KeyCode::Tab),
        press(KeyCode::Char(' ')),
    ] {
        assert!(app.reduce(msg, &fixture.fleet).is_empty());
    }
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(
        matches!(effects.as_slice(),[Effect::Answer(_,_,QuestionAnswer::Accept{fields})] if fields["strategy"]=="cancel"&&fields["note"]=="Preserve the steer slot!"&&fields["notify"]==false)
    );
    assert!(app.reduce(Msg::Refresh, &fixture.fleet).is_empty());
    assert!(app.dialogs.top().is_none());
}

#[test]
fn modal_ignores_background_clicks_and_selects_with_the_mouse() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;

    use crate::{Geometry, app::Hit};
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let palette = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    let _effects = app.reduce(Msg::Input(Event::Key(palette)), &fixture.fleet);
    let id = fixture.studio_child_key.id.to_string();
    let _effects = app.reduce(Msg::Input(Event::Paste(id)), &fixture.fleet);
    let geometry = Geometry {
        area: Rect::new(0, 0, 130, 40),
        hits: vec![
            (
                Rect::new(0, 0, 32, 1),
                Hit::Open(fixture.studio_child_key.clone()),
            ),
            (Rect::new(20, 10, 50, 1), Hit::Pick(0)),
        ],
        max_scroll: 0,
    };
    let _effects = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    let click = |row| {
        Msg::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 25,
            row,
            modifiers: KeyModifiers::NONE,
        }))
    };
    assert!(app.reduce(click(0), &fixture.fleet).is_empty());
    assert_eq!(app.active(), Some(&fixture.active_key));
    let _effects = app.reduce(click(10), &fixture.fleet);
    assert_eq!(app.active(), Some(&fixture.studio_child_key));
}
