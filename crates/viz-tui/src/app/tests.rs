#![expect(
    clippy::too_many_lines,
    reason = "app interaction scenarios verify responsive docking and attachment fetch lifecycles"
)]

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

use super::{App, Focus, Hit};
use crate::{Effect, Geometry, Msg, view::dock_visible};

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
        form_safe: None,
    })
}

fn press_mod(code: KeyCode, modifiers: KeyModifiers) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(code, modifiers)))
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
        assert_eq!(app.context, Some(true));
        assert_eq!(app.sidebar_dock, Some(false));
        let (left, right) = dock_visible(width, app.context, app.sidebar_dock);
        assert_eq!((left, right), (false, true));
        assert!(width - 30 >= 80, "context dock leaves chat >= 80 cols");

        let _ignored = app.reduce(
            press_mod(KeyCode::Char('b'), KeyModifiers::CONTROL),
            &fixture.fleet,
        );
        assert_eq!(app.context, Some(false));
        assert_eq!(app.sidebar_dock, Some(true));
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
    assert_eq!(dock_visible(140, None, None), (true, false));
    assert_eq!(dock_visible(140, Some(true), None), (true, true));
    assert_eq!(dock_visible(168, None, None), (true, true));
    assert_eq!(dock_visible(168, Some(false), None), (true, false));
    assert_eq!(dock_visible(168, Some(true), Some(false)), (false, true));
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
            form_safe: None,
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
                name: "screenshot.png".into(),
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
fn image_attachment_fetch_is_deduplicated_until_completed() {
    let fixture = Fixture::new();
    let (fleet, key) = fleet_with_image_attachment(&fixture);
    let mut app = App::new(fixture.local_env, &Scheme::default_for(Appearance::Dark));
    let effects = app.reduce(Msg::Open(key.clone()), &fleet);
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::FetchAttachment { key: request, digest, name }
                if *request == key && digest == "blake3-image" && name == "screenshot.png"
        )),
        "opening an image prompt requests the attachment once: {effects:?}"
    );
    assert!(
        app.reduce(Msg::Refresh, &fleet).is_empty(),
        "in-flight attachment fetch is deduplicated"
    );
    let _ignored = app.reduce(
        Msg::AttachmentLoaded {
            key,
            digest: "blake3-image".into(),
            ok: true,
        },
        &fleet,
    );
    assert!(
        app.reduce(Msg::Refresh, &fleet).is_empty(),
        "completed attachment fetch is not repeated"
    );
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).expect("terminal");
    terminal
        .draw(|frame| {
            let _ignored = app.view(frame, &fleet, &Drafts::new());
        })
        .expect("render");
    let text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(text.contains("[image: screenshot.png]"), "{text}");
}
