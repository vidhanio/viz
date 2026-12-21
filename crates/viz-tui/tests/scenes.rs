use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Drafts, Fixture,
    theme::{Appearance, Scheme},
};
use viz_tui::{App, Msg};

fn scene(width: u16, height: u16, overlay: Option<Msg>) -> String {
    let fixture = Fixture::new();
    let mut app = App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark));
    for key in [
        fixture.active_key.clone(),
        fixture.studio_child_key,
        fixture.active_key,
    ] {
        let _effects = app.reduce(Msg::Open(key), &fixture.fleet);
    }
    if let Some(msg) = overlay {
        let _effects = app.reduce(msg, &fixture.fleet);
    }
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            app.view(frame, &fixture.fleet, &Drafts::new());
        })
        .expect("render");
    terminal
        .backend()
        .buffer()
        .content
        .chunks(usize::from(width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[test]
fn wide_dual_dock() {
    insta::assert_snapshot!(scene(180, 48, None));
}
#[test]
fn standard_layout() {
    insta::assert_snapshot!(scene(130, 40, None));
}
#[test]
fn narrow_layout() {
    insta::assert_snapshot!(scene(92, 30, None));
}
#[test]
fn command_palette_open() {
    insta::assert_snapshot!(scene(
        130,
        40,
        Some(Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL
        ))))
    ));
}
#[test]
fn elicitation_form_open() {
    insta::assert_snapshot!(scene(130, 40, Some(Msg::Refresh)));
}
#[test]
fn keybindings_help_open() {
    insta::assert_snapshot!(scene(
        130,
        40,
        Some(Msg::Input(Event::Key(KeyCode::F(1).into())))
    ));
}
