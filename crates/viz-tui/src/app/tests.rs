#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "app interaction scenarios verify responsive docking and attachment fetch lifecycles"
)]

use base64::Engine as _;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use viz_app::{
    ConnectionStatus, Drafts, EnvState, Fixture, FleetState, ThreadKey, Workspace,
    protocol::{
        AttachmentRef, Entry, EntryData, EntryId, HarnessPresence, SubscriptionId, ThreadBaseline,
        ThreadDetail, ThreadSettings, ThreadStatus, ThreadSummary,
    },
    theme::{Appearance, Scheme},
};
use viz_client::{Endpoint, SocketPath};

use super::{App, DockPreference, Focus, Hit};
use crate::{
    Effect, Geometry, Msg,
    images::{AttachmentKey, Images, decode_attachment_data},
    view::dock_visible,
};

fn shell(fixture: &Fixture) -> App {
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    app
}

fn rendered(width: u16, height: u16) -> Msg {
    Msg::Rendered(Geometry {
        area: Rect::new(0, 0, width, height),
        hits: Vec::new(),
        max_scroll: 0,
        sidebar_rect: Rect::default(),
        context_rect: Rect::default(),
        context_max_scroll: 0,
        form_safe: None,
        visible_attachments: Vec::new(),
        focus_scroll: None,
    })
}

fn press_mod(code: KeyCode, modifiers: KeyModifiers) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(code, modifiers)))
}

fn draw_geometry(app: &App, fixture: &Fixture, width: u16, height: u16) -> Geometry {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("terminal");
    let mut geometry = None;
    terminal
        .draw(|frame| {
            geometry =
                Some(app.view_with(frame, &fixture.fleet, &Drafts::new(), &Images::headless()));
        })
        .expect("render");
    geometry.expect("geometry")
}

fn click_msg(column: u16, row: u16) -> Msg {
    Msg::Input(Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }))
}

fn wheel_msg(up: bool, column: u16, row: u16) -> Msg {
    Msg::Input(Event::Mouse(crossterm::event::MouseEvent {
        kind: if up {
            crossterm::event::MouseEventKind::ScrollUp
        } else {
            crossterm::event::MouseEventKind::ScrollDown
        },
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }))
}

#[test]
fn responsive_docking_enforces_mutual_exclusion_below_140() {
    let fixture = Fixture::new();
    let scheme = Scheme::default_for(Appearance::Dark);
    for width in [110_u16, 125, 139] {
        let mut app = App::new(fixture.local_env.clone(), &scheme);
        let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
        let _ignored = app.reduce(rendered(width, 40), &fixture.fleet);
        assert_eq!(
            dock_visible(width, app.context, app.sidebar_dock),
            (true, false)
        );
        let _ignored = app.reduce(
            press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        assert_eq!(app.context, DockPreference::Shown);
        assert_eq!(app.sidebar_dock, DockPreference::Auto);
        let (left, right) = dock_visible(width, app.context, app.sidebar_dock);
        assert_eq!((left, right), (false, true));
        assert!(width - 30 >= 80, "context dock leaves chat >= 80 cols");

        let _ignored = app.reduce(
            press_mod(KeyCode::Char('b'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        assert_eq!(app.context, DockPreference::Hidden);
        assert_eq!(app.sidebar_dock, DockPreference::Shown);
        assert_eq!(
            dock_visible(width, app.context, app.sidebar_dock),
            (true, false)
        );

        let _ignored = app.reduce(
            press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        let _ignored = app.reduce(
            press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        assert_eq!(
            dock_visible(width, app.context, app.sidebar_dock),
            (true, false)
        );
    }
    assert_eq!(
        dock_visible(140, DockPreference::Auto, DockPreference::Auto),
        (true, false)
    );
    assert_eq!(
        dock_visible(140, DockPreference::Shown, DockPreference::Auto),
        (true, true)
    );
    assert_eq!(
        dock_visible(168, DockPreference::Auto, DockPreference::Auto),
        (true, true)
    );
    assert_eq!(
        dock_visible(168, DockPreference::Hidden, DockPreference::Auto),
        (true, false)
    );
    assert_eq!(
        dock_visible(168, DockPreference::Shown, DockPreference::Hidden),
        (false, true)
    );
    let mut wide = App::new(fixture.local_env.clone(), &scheme);
    let _ignored = wide.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let _ignored = wide.reduce(rendered(180, 48), &fixture.fleet);
    assert_eq!(
        dock_visible(180, wide.context, wide.sidebar_dock),
        (true, true)
    );
    let _ignored = wide.reduce(
        press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    assert_eq!(
        dock_visible(180, wide.context, wide.sidebar_dock),
        (true, false)
    );
}

#[test]
fn narrow_drawers_are_mutually_exclusive_and_trap_clicks() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = app.reduce(rendered(92, 30), &fixture.fleet);
    let _ignored = app.reduce(
        press_mod(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    assert_eq!(app.focus, Focus::Sidebar);
    let _ignored = app.reduce(
        press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    assert_eq!(
        app.focus,
        Focus::Context,
        "opening context closes sidebar drawer"
    );
    let click = |column| {
        Msg::Input(Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }))
    };
    let _ignored = app.reduce(click(60), &fixture.fleet);
    assert_eq!(
        app.focus,
        Focus::Context,
        "clicks inside drawer keep it open"
    );
    let _ignored = app.reduce(click(2), &fixture.fleet);
    assert_eq!(app.focus, Focus::Composer, "click outside closes drawer");
    let _ignored = app.reduce(
        Msg::Rendered(Geometry {
            area: Rect::new(0, 0, 92, 30),
            hits: vec![(
                Rect::new(54, 10, 30, 1),
                Hit::Open(fixture.studio_child_key.clone()),
            )],
            max_scroll: 0,
            sidebar_rect: Rect::default(),
            context_rect: Rect::default(),
            context_max_scroll: 0,
            form_safe: None,
            visible_attachments: Vec::new(),
            focus_scroll: None,
        }),
        &fixture.fleet,
    );
    let _ignored = app.reduce(
        press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    let _ignored = app.reduce(click(60), &fixture.fleet);
    assert_eq!(app.active(), Some(&fixture.studio_child_key));
}

fn fleet_with_image_attachment(fixture: &Fixture) -> (FleetState, ThreadKey) {
    fleet_with_image_attachment_named(fixture, "screenshot.png")
}

fn fleet_with_image_attachment_named(fixture: &Fixture, name: &str) -> (FleetState, ThreadKey) {
    let key = fixture.active_key.clone();
    let summary = ThreadSummary {
        id: key.id.clone(),
        title: "Image thread".into(),
        repo: "/home/viz/work/viz".into(),
        cwd: "/home/viz/work/viz".into(),
        worktree: None,
        harness: Some("claude".into()),
        settings: ThreadSettings::default(),
        parent: None,
        bot: None,
        archived: false,
        unread: false,
        status: ThreadStatus::Idle,
        updated_at: 1,
    };
    let entry = Entry {
        seq: 1,
        id: EntryId::new(),
        thread_id: key.id.clone(),
        turn_id: None,
        data: EntryData::Prompt {
            text: "Inspect this screenshot".into(),
            attachments: vec![AttachmentRef {
                digest: "blake3-image".into(),
                name: name.into(),
                mime: "image/png".into(),
                size: 32,
            }],
            origin: viz_app::protocol::TurnOrigin::User,
        },
        created_at: 1,
    };
    let detail = ThreadDetail {
        summary: summary.clone(),
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Closed,
    };
    let view = viz_client::ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries: vec![entry],
        turns: Vec::new(),
        overlay: None,
        has_more: false,
    });
    let mut workspace = Workspace::from_snapshot(viz_app::protocol::WorkspaceSnapshot {
        threads: vec![summary],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    });
    workspace.insert_view(key.id.clone(), view);
    let env = EnvState {
        id: viz_app::EnvId::local(),
        endpoint: Endpoint::Unix(
            SocketPath::new(std::path::PathBuf::from("/tmp/viz-tui-image.sock"))
                .expect("socket path"),
        ),
        local: true,
        status: ConnectionStatus::Connecting,
        workspace_rev: workspace.workspace_rev(),
        workspace,
        canonical_environment: None,
    };
    (FleetState::new(vec![env], viz_app::EnvId::local()), key)
}

#[test]
fn context_opening_below_140_hands_off_sidebar_focus_and_resize_restores_it() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = app.reduce(rendered(130, 40), &fixture.fleet);
    app.focus = Focus::Sidebar;
    let _ignored = app.reduce(
        press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    assert_eq!(app.context, DockPreference::Shown);
    assert_eq!(app.sidebar_dock, DockPreference::Auto);
    assert_ne!(
        app.focus,
        Focus::Sidebar,
        "hidden sidebar must not keep focus"
    );
    assert_eq!(
        dock_visible(130, app.context, app.sidebar_dock),
        (false, true)
    );
    let _ignored = app.reduce(rendered(180, 48), &fixture.fleet);
    assert_eq!(
        dock_visible(180, app.context, app.sidebar_dock),
        (true, true),
        "auto-hiding at 130 must not persist as user-hidden at 180"
    );
    app.focus = Focus::Sidebar;
    let _ignored = app.reduce(rendered(130, 40), &fixture.fleet);
    assert_ne!(
        app.focus,
        Focus::Sidebar,
        "resizing below 140 with context open must not keep focus on hidden sidebar"
    );
}

#[test]
fn context_panel_keyboard_wheel_scroll_and_translated_subagent_clicks() {
    for (width, height) in [(130_u16, 12_u16), (92, 10)] {
        let fixture = Fixture::new();
        let mut app = shell(&fixture);
        let initial = draw_geometry(&app, &fixture, width, height);
        let _ignored = app.reduce(Msg::Rendered(initial), &fixture.fleet);
        let _ignored = app.reduce(
            press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        let geometry = draw_geometry(&app, &fixture, width, height);
        let panel = geometry.context_rect;
        assert!(
            !panel.is_empty(),
            "context panel must be visible at {width}"
        );
        assert!(geometry.context_max_scroll > 0);
        let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
        if app.focus != Focus::Context {
            let _ignored = app.reduce(
                click_msg(panel.x.saturating_add(4), panel.y.saturating_add(2)),
                &fixture.fleet,
            );
        }
        assert_eq!(app.focus, Focus::Context);
        let _ignored = app.reduce(
            press_mod(KeyCode::PageDown, KeyModifiers::NONE),
            &fixture.fleet,
        );
        let after_page = app.context_scroll;
        assert!(after_page > 0, "PageDown scrolls context at width {width}");
        let _ignored = app.reduce(
            press_mod(KeyCode::PageUp, KeyModifiers::NONE),
            &fixture.fleet,
        );
        assert_eq!(app.context_scroll, 0);
        let _ignored = app.reduce(
            press_mod(KeyCode::PageDown, KeyModifiers::NONE),
            &fixture.fleet,
        );
        let _ignored = app.reduce(press_mod(KeyCode::Down, KeyModifiers::NONE), &fixture.fleet);
        assert_eq!(app.context_scroll, after_page + 1);
        let _ignored = app.reduce(press_mod(KeyCode::Up, KeyModifiers::NONE), &fixture.fleet);
        assert_eq!(app.context_scroll, after_page);
        let _ignored = app.reduce(
            wheel_msg(false, panel.x.saturating_add(4), panel.y.saturating_add(1)),
            &fixture.fleet,
        );
        assert!(app.context_scroll > after_page);
        let before_wheel_up = app.context_scroll;
        let _ignored = app.reduce(
            wheel_msg(true, panel.x.saturating_add(4), panel.y.saturating_add(1)),
            &fixture.fleet,
        );
        assert!(app.context_scroll < before_wheel_up);
        for _ in 0..20 {
            let _ignored = app.reduce(
                press_mod(KeyCode::PageDown, KeyModifiers::NONE),
                &fixture.fleet,
            );
        }
        let scrolled = draw_geometry(&app, &fixture, width, height);
        let max_scroll = scrolled.context_max_scroll;
        assert_eq!(app.context_scroll, max_scroll);
        let _ignored = app.reduce(Msg::Rendered(scrolled), &fixture.fleet);
        let mut click_target = None;
        for scroll in (0..=max_scroll).rev() {
            app.context_scroll = scroll;
            let geometry = draw_geometry(&app, &fixture, width, height);
            let target = geometry.hits.iter().find_map(|(rect, hit)| {
                if !panel.contains(ratatui::layout::Position::new(rect.x, rect.y)) {
                    return None;
                }
                match hit {
                    Hit::Open(key) => Some((*rect, key.clone())),
                    _ => None,
                }
            });
            if let Some((rect, key)) = target {
                let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
                click_target = Some((rect, key));
                break;
            }
        }
        let (rect, key) = click_target.expect("subagent hit visible at some scroll offset");
        let _ignored = app.reduce(
            click_msg(
                rect.x.saturating_add(1),
                rect.y.saturating_add(rect.height.saturating_sub(1)),
            ),
            &fixture.fleet,
        );
        assert_eq!(app.active(), Some(&key));
    }
}

#[test]
fn partially_scrolled_inline_image_falls_back_to_single_line_frame() {
    let fixture = Fixture::new();
    let (fleet, key) = fleet_with_image_attachment(&fixture);
    let mut app = App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark));
    let _ignored = app.reduce(Msg::Open(key.clone()), &fleet);
    let mut png = Vec::new();
    image::RgbImage::from_fn(20, 200, |x, y| {
        let red = u8::try_from(x * 10).expect("fixture red fits u8");
        let green = u8::try_from((y * 7) % 256).expect("fixture green fits u8");
        image::Rgb([red, green, 200])
    })
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode png");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let mut images = Images::halfblocks();
    let asset =
        decode_attachment_data(&encoded, images.picker_clone().as_ref()).expect("decode image");
    let height = asset.protocol().expect("inline protocol").size().height;
    assert!(height >= 4, "tall fixture image protocol height {height}");
    images.insert_attachment(AttachmentKey::new(&key, "blake3-image"), asset);
    let render = |height: u16| {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, height))
            .expect("terminal");
        terminal
            .draw(|frame| {
                let _geometry = app.view_with(frame, &fleet, &Drafts::new(), &images);
            })
            .expect("render");
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        text
    };
    let partial = render(12);
    assert!(
        partial.contains("[image: screenshot.png]"),
        "partially visible image must show fallback: {partial}"
    );
    assert!(
        !partial.contains('▀') && !partial.contains('▄'),
        "partially visible image must not paint a clipped protocol widget"
    );
    let full = render(28);
    assert!(
        full.contains('▀') || full.contains('▄'),
        "fully visible image paints halfblock protocol: {full}"
    );
    assert!(!full.contains("[image: screenshot.png]"));
}

#[test]
fn geometry_records_visible_attachment_demand_even_when_uncached() {
    let fixture = Fixture::new();
    let (fleet, key) = fleet_with_image_attachment(&fixture);
    let mut app = App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark));
    let _ignored = app.reduce(Msg::Open(key.clone()), &fleet);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).expect("terminal");
    let mut image_geometry = None;
    terminal
        .draw(|frame| {
            image_geometry =
                Some(app.view_with(frame, &fleet, &Drafts::new(), &Images::headless()));
        })
        .expect("render");
    let geometry = image_geometry.expect("geometry");
    let expected = AttachmentKey::new(&key, "blake3-image");
    assert_eq!(geometry.visible_attachments, vec![expected]);
}

#[test]
fn bot_timers_refresh_on_open_context_and_state_change_while_deduping_inflight() {
    let fixture = Fixture::new();
    let bot_key = {
        let summary = fixture
            .fleet
            .env(&fixture.local_env)
            .expect("local env")
            .workspace
            .threads()
            .iter()
            .find(|thread| thread.bot.as_deref() == Some("maya"))
            .expect("fixture bot thread")
            .clone();
        ThreadKey::new(fixture.local_env.clone(), summary.id)
    };
    let has_load = |effects: &[Effect]| {
        effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::LoadBotTimers { env, bot }
                    if *env == fixture.local_env && bot == "maya"
            )
        })
    };
    let loaded = || Msg::BotTimersLoaded {
        env: fixture.local_env.clone(),
        bot: "maya".into(),
        result: Ok(fixture.timers.clone()),
    };
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let opened = app.reduce(Msg::Open(bot_key.clone()), &fixture.fleet);
    assert!(has_load(&opened));
    assert!(app.reduce(Msg::Refresh, &fixture.fleet).is_empty());
    let reopened_while_pending = app.reduce(Msg::Open(bot_key.clone()), &fixture.fleet);
    assert!(!has_load(&reopened_while_pending));
    let _ignored = app.reduce(loaded(), &fixture.fleet);
    assert!(app.reduce(Msg::Refresh, &fixture.fleet).is_empty());
    let reopened = app.reduce(Msg::Open(bot_key), &fixture.fleet);
    assert!(has_load(&reopened));
    assert!(app.reduce(Msg::Refresh, &fixture.fleet).is_empty());
    let _ignored = app.reduce(loaded(), &fixture.fleet);

    let mut advanced = fixture.fleet.clone();
    let env = advanced
        .envs
        .iter_mut()
        .find(|environment| environment.id == fixture.local_env)
        .expect("local env");
    env.workspace_rev = env.workspace_rev.saturating_add(1);
    let refresh = app.reduce(Msg::Refresh, &advanced);
    assert!(has_load(&refresh));
    let mut advanced_again = advanced.clone();
    let env = advanced_again
        .envs
        .iter_mut()
        .find(|environment| environment.id == fixture.local_env)
        .expect("local env");
    env.workspace_rev = env.workspace_rev.saturating_add(1);
    assert!(app.reduce(Msg::Refresh, &advanced_again).is_empty());
    let _ignored = app.reduce(loaded(), &fixture.fleet);
    assert!(has_load(&app.reduce(Msg::Refresh, &advanced_again)));
    let _ignored = app.reduce(loaded(), &fixture.fleet);
    assert!(app.reduce(Msg::Refresh, &advanced_again).is_empty());

    let _ignored = app.reduce(rendered(160, 40), &fixture.fleet);
    let open_context = app.reduce(
        press_mod(KeyCode::Char(']'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    assert!(
        has_load(&open_context),
        "opening the Context Panel refreshes bot timers"
    );
}

#[test]
fn horizontally_clipped_inline_image_falls_back_to_frame() {
    let fixture = Fixture::new();
    let (fleet, key) = fleet_with_image_attachment_named(&fixture, "w.png");
    let mut app = App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark));
    let _ignored = app.reduce(Msg::Open(key.clone()), &fleet);
    let mut png = Vec::new();
    image::RgbImage::from_fn(200, 20, |x, y| {
        let red = u8::try_from(x % 256).expect("fixture red fits u8");
        let green = u8::try_from((y * 10) % 256).expect("fixture green fits u8");
        image::Rgb([red, green, 180])
    })
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode png");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let mut images = Images::halfblocks();
    let asset =
        decode_attachment_data(&encoded, images.picker_clone().as_ref()).expect("decode image");
    let width = asset.protocol().expect("inline protocol").size().width;
    assert!(width >= 20, "wide fixture image protocol width {width}");
    images.insert_attachment(AttachmentKey::new(&key, "blake3-image"), asset);
    let render = |width: u16, height: u16| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("terminal");
        terminal
            .draw(|frame| {
                let _geometry = app.view_with(frame, &fleet, &Drafts::new(), &images);
            })
            .expect("render");
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        text
    };
    let narrow = render(22, 12);
    assert!(
        narrow.contains("[image: w.png]"),
        "horizontally clipped image must show fallback: {narrow}"
    );
    assert!(
        !narrow.contains('▀') && !narrow.contains('▄'),
        "horizontally clipped image must not paint a clipped widget"
    );
    let wide = render(120, 16);
    assert!(
        wide.contains('▀') || wide.contains('▄'),
        "image fitting both axes paints halfblocks: {wide}"
    );
    assert!(!wide.contains("[image: w.png]"));
}

#[test]
fn refresh_prunes_deleted_tabs_and_clamps_sidebar_selection() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    assert!(app.tabs.contains(&fixture.studio_child_key));
    app.sidebar.index = usize::MAX;
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.studio_env)
        .expect("studio env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    snapshot
        .threads
        .retain(|thread| thread.id != fixture.studio_child_key.id);
    env.workspace = Workspace::from_snapshot(snapshot);
    env.workspace_rev = env.workspace.workspace_rev();
    let effects = app.reduce(Msg::Refresh, &fleet);
    assert!(!app.tabs.contains(&fixture.studio_child_key));
    assert_eq!(app.active(), Some(&fixture.active_key));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Close(key) if *key == fixture.studio_child_key)),
        "{effects:?}"
    );
    let len = app.sidebar.rows(&fleet, &app.steering).len();
    assert!(app.sidebar.index < len.max(1));
}

#[test]
fn mouse_wheel_over_docked_sidebar_scrolls_sidebar_not_transcript() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let geometry = draw_geometry(&app, &fixture, 140, 40);
    let sidebar = geometry.sidebar_rect;
    assert!(!sidebar.is_empty(), "140-column layout docks the sidebar");
    let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    app.sidebar.index = 0;
    app.scroll = 0;
    let _ignored = app.reduce(
        wheel_msg(false, sidebar.x + 2, sidebar.y + 5),
        &fixture.fleet,
    );
    assert_eq!(
        app.scroll, 0,
        "wheel over sidebar must not scroll transcript"
    );
    assert_eq!(app.sidebar.index, 1);
    let _ignored = app.reduce(
        wheel_msg(true, sidebar.x + 2, sidebar.y + 5),
        &fixture.fleet,
    );
    assert_eq!(app.sidebar.index, 0);
}

#[test]
fn unfocused_enter_and_modifier_chars_do_not_edit_composer_or_queries() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let geometry = draw_geometry(&app, &fixture, 130, 40);
    let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    app.set_composer("base", 4);
    app.scroll = 0;
    app.focus = Focus::Context;
    for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT, KeyModifiers::ALT] {
        let effects = app.reduce(press_mod(KeyCode::Enter, modifiers), &fixture.fleet);
        assert!(effects.is_empty(), "{modifiers:?}: {effects:?}");
        assert_eq!(app.composer_text(), "base");
    }
    app.focus = Focus::Sidebar;
    for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
        let effects = app.reduce(press_mod(KeyCode::Enter, modifiers), &fixture.fleet);
        assert!(effects.is_empty(), "{modifiers:?}: {effects:?}");
        assert_eq!(app.composer_text(), "base");
    }
    app.sidebar.query.clear();
    let _ignored = app.reduce(
        press_mod(KeyCode::Char('z'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    let _ignored = app.reduce(
        press_mod(KeyCode::Char('z'), KeyModifiers::ALT),
        &fixture.fleet,
    );
    assert_eq!(app.sidebar.query, "");
    let _ignored = app.reduce(Msg::Input(Event::Paste("foo\nbar".into())), &fixture.fleet);
    assert_eq!(app.sidebar.query, "foo bar");

    let _ignored = app.action(viz_app::actions::Action::RenameThread, &fixture.fleet);
    let _ignored = app.reduce(
        press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    let _ignored = app.reduce(
        Msg::Input(Event::Paste("hello\nworld".into())),
        &fixture.fleet,
    );
    let Some(crate::dialog::Dialog::Prompt(prompt)) = app.dialogs.top() else {
        panic!("rename prompt");
    };
    assert_eq!(prompt.input.text(), "hello world");
    let _ignored = app.reduce(press_mod(KeyCode::Esc, KeyModifiers::NONE), &fixture.fleet);
    let _ignored = app.reduce(
        press_mod(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &fixture.fleet,
    );
    let _ignored = app.reduce(
        Msg::Input(Event::Paste("alpha\nbeta".into())),
        &fixture.fleet,
    );
    let Some(crate::dialog::Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert_eq!(search.query(), "alpha beta");
}
