#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "snapshot tests assert against known fixture colors and states"
)]

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};
use viz_app::{
    Drafts, Fixture,
    theme::{Appearance, LEGIBLE, Rgba, Scheme},
};
use viz_tui::{App, Msg};

fn fixture_app(fixture: &Fixture, appearance: Appearance) -> App {
    let mut app = App::new(fixture.local_env.clone(), &Scheme::default_for(appearance));
    for key in [
        fixture.active_key.clone(),
        fixture.studio_child_key.clone(),
        fixture.active_key.clone(),
    ] {
        let _effects = app.reduce(Msg::Open(key), &fixture.fleet);
    }
    app
}

fn render_buffer(app: &App, fixture: &Fixture, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let _geometry = app.view(frame, &fixture.fleet, &Drafts::new());
        })
        .expect("render");
    terminal.backend().buffer().clone()
}

fn buffer_text(buffer: &Buffer, width: u16) -> String {
    buffer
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

fn render_synced(app: &mut App, fixture: &Fixture, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let mut geometry = None;
    terminal
        .draw(|frame| {
            geometry = Some(app.view(frame, &fixture.fleet, &Drafts::new()));
        })
        .expect("render");
    let buffer = terminal.backend().buffer().clone();
    let _effects = app.reduce(
        Msg::Rendered(geometry.expect("geometry recorded")),
        &fixture.fleet,
    );
    buffer_text(&buffer, width)
}

fn scene(width: u16, height: u16, overlay: Option<Msg>) -> String {
    scene_with_appearance(width, height, overlay, Appearance::Dark)
}

fn scene_with_appearance(
    width: u16,
    height: u16,
    overlay: Option<Msg>,
    appearance: Appearance,
) -> String {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, appearance);
    if let Some(msg) = overlay {
        let _effects = app.reduce(msg, &fixture.fleet);
    }
    let buffer = render_buffer(&app, &fixture, width, height);
    buffer_text(&buffer, width)
}

const fn ctrl(ch: char) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(
        KeyCode::Char(ch),
        KeyModifiers::CONTROL,
    )))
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
fn narrow_sidebar_drawer_open() {
    insta::assert_snapshot!(scene(92, 30, Some(ctrl('b'))));
}

#[test]
fn ctrl_b_toggles_docked_sidebar_visibility() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let visible = render_synced(&mut app, &fixture, 130, 40);
    assert!(visible.contains("REPOSITORIES"));
    assert!(visible.contains("BOTS"));
    let _effects = app.reduce(ctrl('b'), &fixture.fleet);
    let hidden = render_synced(&mut app, &fixture, 130, 40);
    assert!(!hidden.contains("REPOSITORIES"));
    assert!(!hidden.contains("BOTS"));
    let _effects = app.reduce(ctrl('b'), &fixture.fleet);
    let restored = render_synced(&mut app, &fixture, 130, 40);
    assert!(restored.contains("REPOSITORIES"));
    assert!(restored.contains("BOTS"));
}

#[test]
fn command_palette_open() {
    insta::assert_snapshot!(scene(130, 40, Some(ctrl('p'))));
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

#[test]
fn light_and_dark_labels_meet_legible_contrast() {
    for appearance in [Appearance::Light, Appearance::Dark] {
        let fixture = Fixture::new();
        let scheme = Scheme::default_for(appearance);
        let idle = App::new(fixture.local_env.clone(), &scheme);
        let buffer = render_buffer(&idle, &fixture, 130, 40);
        assert_label_contrast(&buffer, "send", appearance);
        assert_label_contrast(&buffer, "Start", appearance);

        let busy = fixture_app(&fixture, appearance);
        let buffer = render_buffer(&busy, &fixture, 130, 40);
        assert_label_contrast(&buffer, "steer", appearance);
        assert_label_contrast(&buffer, "Steer", appearance);
    }
}

fn assert_label_contrast(buffer: &Buffer, needle: &str, appearance: Appearance) {
    let area = buffer.area;
    for row in area.y..area.bottom() {
        let line: String = (area.x..area.right())
            .map(|column| buffer[(column, row)].symbol())
            .collect();
        let Some(byte) = line.find(needle) else {
            continue;
        };
        let end = byte + needle.len();
        let mut offset = 0;
        let mut checked = 0;
        for column in area.x..area.right() {
            let symbol = buffer[(column, row)].symbol();
            let start = offset;
            offset += symbol.len();
            if start < byte || offset > end {
                continue;
            }
            let cell = &buffer[(column, row)];
            let fg = rgb(cell.fg);
            let bg = rgb(cell.bg);
            let contrast = fg.contrast(bg);
            assert!(
                contrast >= LEGIBLE,
                "{appearance:?} label {needle:?} cell {symbol:?} contrast {contrast:.2} < {LEGIBLE} (fg={:?}, bg={:?})",
                cell.fg,
                cell.bg
            );
            checked += 1;
        }
        assert_eq!(checked, needle.chars().count());
        return;
    }
    panic!("label {needle:?} missing from {appearance:?}-mode frame");
}

fn rgb(color: Color) -> Rgba {
    match color {
        Color::Rgb(red, green, blue) => Rgba::from_srgb8([red, green, blue]),
        other => panic!("expected an exact RGB role, got {other:?}"),
    }
}
