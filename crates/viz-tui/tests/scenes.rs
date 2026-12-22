#![expect(
    clippy::panic,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "snapshot tests assert against known fixture colors and states"
)]

use base64::Engine as _;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};
use viz_app::{
    DraftTarget, Drafts, Fixture, ThreadKey,
    protocol::{AttachmentInput, EntryId, FileEntry, FileEntryKind, ThreadId},
    theme::{Appearance, LEGIBLE, Rgba, Roles, Scheme},
};
use viz_tui::{App, Effect, Images, Msg, SearchHitRow};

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
    render_buffer_with(app, fixture, width, height, &Images::headless())
}

fn render_with_drafts(
    app: &App,
    fixture: &Fixture,
    drafts: &Drafts,
    width: u16,
    height: u16,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let _geometry = app.view_with(frame, &fixture.fleet, drafts, &Images::headless());
        })
        .expect("render");
    let buffer = terminal.backend().buffer().clone();
    buffer_text(&buffer, width)
}

fn render_buffer_with(
    app: &App,
    fixture: &Fixture,
    width: u16,
    height: u16,
    images: &Images,
) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let _geometry = app.view_with(frame, &fixture.fleet, &Drafts::new(), images);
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
            geometry =
                Some(app.view_with(frame, &fixture.fleet, &Drafts::new(), &Images::headless()));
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

const fn alt(ch: char) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(
        KeyCode::Char(ch),
        KeyModifiers::ALT,
    )))
}

fn fixture_thread_id(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture thread id")
}

fn dense_roles(appearance: Appearance) -> Roles<Color> {
    let roles = Roles::derive(&Scheme::default_for(appearance));
    let canvas = roles.canvas;
    roles.map(&|color| {
        let [red, green, blue] = color.flatten(canvas).to_srgb8();
        Color::Rgb(red, green, blue)
    })
}

#[test]
fn rich_transcript() {
    insta::assert_snapshot!(scene(132, 72, None));
}

#[test]
fn wide_dual_dock() {
    insta::assert_snapshot!(scene(180, 48, None));
}

#[test]
fn wide_bot_context_panel() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let bot_key = ThreadKey::new(fixture.local_env.clone(), fixture_thread_id(7));
    let _effects = app.reduce(Msg::Open(bot_key), &fixture.fleet);
    let _ignored = app.reduce(
        Msg::BotTimersLoaded {
            env: fixture.local_env.clone(),
            bot: "maya".into(),
            result: Ok(fixture.timers.clone()),
        },
        &fixture.fleet,
    );
    let buffer = render_buffer(&app, &fixture, 180, 48);
    insta::assert_snapshot!(buffer_text(&buffer, 180));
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
fn narrow_context_drawer_open() {
    insta::assert_snapshot!(scene(92, 30, Some(ctrl(']'))));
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
fn standard_context_panel_auto_hides_sidebar() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let before = render_synced(&mut app, &fixture, 130, 40);
    assert!(before.contains("REPOSITORIES"));
    assert!(!before.contains("CONTEXT & COST"));
    let _effects = app.reduce(ctrl(']'), &fixture.fleet);
    let after = render_synced(&mut app, &fixture, 130, 40);
    assert!(!after.contains("REPOSITORIES"));
    assert!(!after.contains("BOTS"));
    assert!(after.contains("CONTEXT"));
    assert!(after.contains("PLAN"));
    assert!(after.contains("SUBAGENTS"));
    assert!(after.contains("CONTEXT & COST"));
    assert!(after.contains("SESSION"));
    insta::assert_snapshot!(after);
    let _effects = app.reduce(ctrl(']'), &fixture.fleet);
    let restored = render_synced(&mut app, &fixture, 130, 40);
    assert!(restored.contains("REPOSITORIES"));
    assert!(!restored.contains("CONTEXT & COST"));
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
fn search_dialog_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(ctrl('f'), &fixture.fleet);
    let effects = app.reduce(Msg::Input(Event::Paste("resolver".into())), &fixture.fleet);
    let request_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Search { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("search effect");
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id,
            warning: None,
            result: Ok(vec![
                SearchHitRow {
                    env: fixture.local_env.clone(),
                    thread_id: fixture.active_key.id.clone(),
                    entry_id: EntryId::parse("ent_01900000-0000-7000-8000-000000000014")
                        .expect("entry id"),
                    entry_seq: 14,
                    thread_title: "Refactor session resolver".into(),
                    snippet:
                        "The resolver picks the next session transition and checks the event loop."
                            .into(),
                },
                SearchHitRow {
                    env: fixture.studio_env.clone(),
                    thread_id: fixture.studio_child_key.id.clone(),
                    entry_id: EntryId::parse("ent_01900000-0000-7000-8000-000000000203")
                        .expect("entry id"),
                    entry_seq: 3,
                    thread_title: "Peer review resolver".into(),
                    snippet: "review: resolver targets stay isolated per environment".into(),
                },
                SearchHitRow {
                    env: fixture.local_env.clone(),
                    thread_id: fixture_thread_id(5),
                    entry_id: EntryId::parse("ent_01900000-0000-7000-8000-000000000055")
                        .expect("entry id"),
                    entry_seq: 5,
                    thread_title: "Fix flaky steering test".into(),
                    snippet: "steering waits for the resolver boundary before cancelling".into(),
                },
            ]),
        },
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn usage_overlay_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(alt('u'), &fixture.fleet);
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn delete_confirmation_dialog_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(ctrl('p'), &fixture.fleet);
    let _ignored = app.reduce(
        Msg::Input(Event::Paste("Delete thread".into())),
        &fixture.fleet,
    );
    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))),
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn fork_title_prompt_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(alt('f'), &fixture.fleet);
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn fork_worktree_picker_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(alt('f'), &fixture.fleet);
    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))),
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn new_thread_worktree_picker_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(ctrl('n'), &fixture.fleet);
    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))),
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 132, 48);
    insta::assert_snapshot!(text);
}

#[test]
fn slash_command_popup_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(Msg::Input(Event::Paste("/".into())), &fixture.fleet);
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 130, 40);
    insta::assert_snapshot!(text);
}

#[test]
fn mention_popup_and_attachment_chip() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let mut drafts = Drafts::new();
    let _revision = drafts.add_attachment(
        &DraftTarget::Thread(fixture.active_key.clone()),
        AttachmentInput {
            name: "screenshot.png".into(),
            mime: "image/png".into(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(vec![0_u8; 12 * 1024]),
        },
    );
    let effects = app.reduce(Msg::Input(Event::Paste("@".into())), &fixture.fleet);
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
        .expect("mention browse effect");
    let _ignored = app.reduce(
        Msg::MentionFilesLoaded {
            request_id,
            env,
            root,
            query,
            result: Ok(vec![
                FileEntry {
                    name: "main.rs".into(),
                    path: "src/main.rs".into(),
                    kind: FileEntryKind::File,
                    size: 2048,
                },
                FileEntry {
                    name: "src".into(),
                    path: "src".into(),
                    kind: FileEntryKind::Directory,
                    size: 0,
                },
            ]),
        },
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &drafts, 132, 56);
    insta::assert_snapshot!(text);
}

#[test]
fn catalog_model_picker_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(Msg::Input(Event::Paste("/model".into())), &fixture.fleet);
    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))),
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 130, 40);
    insta::assert_snapshot!(text);
}

#[test]
fn catalog_harness_picker_open() {
    let fixture = Fixture::new();
    let mut app = fixture_app(&fixture, Appearance::Dark);
    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::ALT,
        ))),
        &fixture.fleet,
    );
    let text = render_with_drafts(&app, &fixture, &Drafts::new(), 130, 40);
    insta::assert_snapshot!(text);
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

#[test]
fn light_and_dark_syntax_diff_and_context_roles_meet_legible_contrast() {
    for appearance in [Appearance::Light, Appearance::Dark] {
        let fixture = Fixture::new();
        let app = fixture_app(&fixture, appearance);
        let buffer = render_buffer(&app, &fixture, 180, 90);
        let text = buffer_text(&buffer, 180);
        for needle in [
            "Resolver notes",
            "Module",
            "fn step",
            "choose next transition",
            "PLAN",
            "SUBAGENTS",
            "CONTEXT & COST",
            "SESSION",
        ] {
            assert!(text.contains(needle), "{appearance:?} missing {needle:?}");
        }
        let ink = dense_roles(appearance);
        assert_buffer_role_contrast(&buffer, &ink, 180, appearance);

        let bot_key = ThreadKey::new(fixture.local_env.clone(), fixture_thread_id(7));
        let mut bot_app = fixture_app(&fixture, appearance);
        let _effects = bot_app.reduce(Msg::Open(bot_key), &fixture.fleet);
        let _ignored = bot_app.reduce(
            Msg::BotTimersLoaded {
                env: fixture.local_env.clone(),
                bot: "maya".into(),
                result: Ok(fixture.timers.clone()),
            },
            &fixture.fleet,
        );
        let bot_buffer = render_buffer(&bot_app, &fixture, 180, 48);
        let bot_text = buffer_text(&bot_buffer, 180);
        for needle in [
            "BOT",
            "Maya (maya)",
            "online",
            "Next timer",
            "Check the deployment",
        ] {
            assert!(
                bot_text.contains(needle),
                "{appearance:?} bot panel missing {needle:?}\n{bot_text}"
            );
        }
        assert_context_contrast(&bot_buffer, &ink, 180, appearance);
    }
}

fn assert_buffer_role_contrast(
    buffer: &Buffer,
    ink: &Roles<Color>,
    width: u16,
    appearance: Appearance,
) {
    let syntax_colors = [
        ink.syntax.keyword,
        ink.syntax.string,
        ink.syntax.constant,
        ink.syntax.comment,
        ink.syntax.type_name,
        ink.syntax.function,
        ink.syntax.property,
        ink.syntax.punctuation,
        ink.syntax.inserted,
        ink.syntax.deleted,
        ink.syntax.plain,
        ink.syntax.regex,
    ];
    for required in [
        ink.syntax.keyword,
        ink.syntax.string,
        ink.syntax.comment,
        ink.syntax.type_name,
        ink.syntax.function,
    ] {
        assert!(
            buffer.content.iter().any(|cell| cell.fg == required),
            "{appearance:?} missing syntax role {required:?}"
        );
    }
    for wash in [ink.added, ink.added_word, ink.removed, ink.removed_word] {
        assert!(
            buffer.content.iter().any(|cell| cell.bg == wash),
            "{appearance:?} missing diff wash {wash:?}"
        );
    }
    let mut checked = 0_usize;
    for row in buffer.area.y..buffer.area.bottom() {
        for column in buffer.area.x..buffer.area.right() {
            let cell = &buffer[(column, row)];
            let symbol = cell.symbol();
            if symbol.trim().is_empty() {
                continue;
            }
            let in_context = column >= width.saturating_sub(36);
            let is_syntax = syntax_colors.contains(&cell.fg);
            let is_diff =
                [ink.added, ink.added_word, ink.removed, ink.removed_word].contains(&cell.bg);
            if !(in_context || is_syntax || is_diff) {
                continue;
            }
            if cell.fg == ink.hairline {
                continue;
            }
            let fg = rgb(cell.fg);
            let bg = rgb(cell.bg);
            let contrast = fg.contrast(bg);
            assert!(
                contrast >= LEGIBLE,
                "{appearance:?} role cell {symbol:?} contrast {contrast:.2} < {LEGIBLE} (fg={:?}, bg={:?})",
                cell.fg,
                cell.bg
            );
            checked += 1;
        }
    }
    assert!(
        checked > 100,
        "{appearance:?} checked only {checked} role cells"
    );
}

fn assert_context_contrast(
    buffer: &Buffer,
    ink: &Roles<Color>,
    width: u16,
    appearance: Appearance,
) {
    let mut checked = 0_usize;
    for row in buffer.area.y..buffer.area.bottom() {
        for column in width.saturating_sub(36)..width {
            let cell = &buffer[(column, row)];
            let symbol = cell.symbol();
            if symbol.trim().is_empty() || cell.fg == ink.hairline {
                continue;
            }
            let fg = rgb(cell.fg);
            let bg = rgb(cell.bg);
            let contrast = fg.contrast(bg);
            assert!(
                contrast >= LEGIBLE,
                "{appearance:?} context cell {symbol:?} contrast {contrast:.2} < {LEGIBLE} (fg={:?}, bg={:?})",
                cell.fg,
                cell.bg
            );
            checked += 1;
        }
    }
    assert!(
        checked > 40,
        "{appearance:?} checked only {checked} context cells"
    );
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
