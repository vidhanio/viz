#![expect(
    clippy::too_many_lines,
    reason = "unit test scenarios keep related steps together"
)]

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use viz_app::{
    DraftTarget, Drafts, Fixture, FleetState, ThreadKey, Workspace,
    protocol::{QuestionAnswer, SendOutcome, ThreadId, ThreadStatus, TurnId},
    theme::{Appearance, Scheme},
};

use crate::{
    App, Effect, Geometry, LaunchOrigin, Msg,
    app::{Focus, Hit},
    dialog::Dialog,
    keymap::{self, Chord},
    sidebar::Target,
};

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

fn press_mod(code: KeyCode, modifiers: KeyModifiers) -> Msg {
    Msg::Input(Event::Key(KeyEvent::new(code, modifiers)))
}

/// Types `ctrl+x`, then `code`.
pub fn leader(app: &mut App, code: KeyCode, fleet: &FleetState) -> Vec<Effect> {
    let effects = app.reduce(press_mod(KeyCode::Char('x'), KeyModifiers::CONTROL), fleet);
    assert!(effects.is_empty(), "the leader alone does nothing");
    app.reduce(press(code), fleet)
}

fn rendered(width: u16, height: u16, form_safe: Option<bool>) -> Msg {
    Msg::Rendered(Geometry {
        area: Rect::new(0, 0, width, height),
        hits: Vec::new(),
        max_scroll: 0,
        sidebar_rect: Rect::default(),
        context_rect: Rect::default(),
        context_max_scroll: 0,
        form_safe,
        visible_attachments: Vec::new(),
        focus_scroll: None,
    })
}

fn studio_thread(fixture: &Fixture) -> ThreadKey {
    let env = fixture.fleet.env(&fixture.studio_env).expect("studio env");
    let summary = env
        .workspace
        .threads()
        .iter()
        .find(|thread| thread.title == "Studio deployment")
        .expect("studio thread");
    ThreadKey::new(env.id.clone(), summary.id.clone())
}

fn fleet_with_status(fixture: &Fixture, status: ThreadStatus) -> FleetState {
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    snapshot
        .threads
        .iter_mut()
        .find(|thread| thread.id == fixture.active_key.id)
        .expect("active summary")
        .status = status;
    env.workspace = Workspace::from_snapshot(snapshot);
    fleet
}

#[test]
fn chords_are_unique_and_intercept_composer_input() {
    for (index, binding) in keymap::BINDINGS.iter().enumerate() {
        let found = match binding.chord {
            Chord::Key(code, modifiers) => keymap::lookup(KeyEvent::new(code, modifiers)),
            Chord::Leader(code) => keymap::lookup_leader(code.into()),
        };
        assert_eq!(found, Some(binding.command), "{}", binding.hint);
        assert!(
            !keymap::BINDINGS[..index]
                .iter()
                .any(|other| other.chord == binding.chord),
            "{} is bound twice",
            binding.hint
        );
    }
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let switcher = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(
        app.reduce(Msg::Input(Event::Key(switcher)), &fixture.fleet)
            .is_empty()
    );
    let studio = studio_thread(&fixture);
    assert!(
        app.reduce(
            Msg::Input(Event::Paste("Studio deployment".into())),
            &fixture.fleet
        )
        .is_empty()
    );
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(matches!(effects.as_slice(),[Effect::Restore,Effect::Open(key)] if *key==studio));
    assert_eq!(app.composer.lines(), [""]);
}

#[test]
fn busy_enter_preserves_later_edits_and_peer_draft() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    assert!(app.busy(&fixture.fleet));
    let mut drafts = Drafts::new();
    let key = DraftTarget::Thread(fixture.active_key.clone());
    let peer = DraftTarget::Thread(ThreadKey::new(
        fixture.studio_env.clone(),
        fixture.active_key.id.clone(),
    ));
    drafts.set_text(&peer, "studio");
    let input = app.reduce(Msg::Input(Event::Paste("steer".into())), &fixture.fleet);
    if let [Effect::Save(text)] = input.as_slice() {
        drafts.set_text(&key, text);
    }
    let newline = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    assert!(
        matches!(app.reduce(Msg::Input(Event::Key(newline)),&fixture.fleet).as_slice(),[Effect::Save(text)] if text=="steer\n")
    );
    assert!(
        matches!(app.reduce(press(KeyCode::Enter),&fixture.fleet).as_slice(),[Effect::Send(thread)] if thread==&fixture.active_key)
    );
    // Competing submissions for the same target are rejected while in flight.
    let duplicate = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(duplicate.is_empty());
    let _ignored = app.reduce(
        Msg::Sent {
            key: fixture.active_key.clone(),
            revision: 1,
            outcome: Err("offline".into()),
        },
        &fixture.fleet,
    );
    assert!(app.notice.contains("offline"));
    assert!(
        matches!(app.reduce(press(KeyCode::Enter), &fixture.fleet).as_slice(),[Effect::Send(thread)] if thread==&fixture.active_key)
    );
    let submitted = drafts.begin_submission(&key).expect("steer");
    drafts.set_text(&key, "new edit");
    assert!(!drafts.ack_submission(&key, submitted.revision));
    assert_eq!(drafts.text(&key), "new edit");
    assert_eq!(drafts.text(&peer), "studio");
}

#[test]
fn disconnected_interactive_submissions_fail_fast_and_preserve_drafts() {
    let scheme = Scheme::default_for(Appearance::Light);
    let fixture = Fixture::offline();
    let mut app = App::new(fixture.studio_env.clone(), &scheme);
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    let _ignored = app.reduce(Msg::Input(Event::Paste("keep me".into())), &fixture.fleet);
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.notice.contains("offline"));
    assert_eq!(app.composer.lines(), ["keep me"]);

    let mut fresh = App::new(fixture.studio_env.clone(), &scheme);
    let _ignored = fresh.reduce(Msg::Input(Event::Paste("draft".into())), &fixture.fleet);
    assert!(
        fresh
            .reduce(press(KeyCode::Enter), &fixture.fleet)
            .is_empty()
    );
    assert!(fresh.notice.contains("offline"));
    assert_eq!(fresh.composer.lines(), ["draft"]);
}

#[test]
fn new_thread_and_submit_are_distinct_and_only_submit_consumes_draft() {
    let fixture = Fixture::new();
    let scheme = Scheme::default_for(Appearance::Light);
    let mut app = App::new(fixture.local_env.clone(), &scheme);
    let _ignored = app.reduce(Msg::Input(Event::Paste("unsent".into())), &fixture.fleet);
    let effects = leader(&mut app, KeyCode::Char('N'), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(matches!(app.dialogs.top(), Some(Dialog::Workflow(_))));
    let _effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(matches!(app.dialogs.top(), Some(Dialog::Workflow(_))));
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchThreadIn { env, .. }] if *env == fixture.local_env
    ));
    assert_eq!(app.composer.lines(), ["unsent"]);
    assert!(app.reduce(press(KeyCode::Enter), &fixture.fleet).is_empty());
    let key = ThreadKey::new(fixture.local_env.clone(), ThreadId::new());
    let opened = app.reduce(
        Msg::Launched {
            env: fixture.local_env.clone(),
            origin: LaunchOrigin::NewThread,
            result: Ok(key.clone()),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        opened.as_slice(),
        [Effect::Restore, Effect::Open(open)] if *open == key
    ));

    let mut launch = App::new(fixture.local_env.clone(), &scheme);
    let _ignored = launch.reduce(Msg::Input(Event::Paste("fresh".into())), &fixture.fleet);
    let effects = launch.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchDraft { env, origin: LaunchOrigin::NewThread }] if *env == fixture.local_env
    ));
    assert!(
        launch
            .reduce(press(KeyCode::Enter), &fixture.fleet)
            .is_empty()
    );
    let _ignored = launch.reduce(
        Msg::Launched {
            env: fixture.local_env.clone(),
            origin: LaunchOrigin::NewThread,
            result: Err("offline".into()),
        },
        &fixture.fleet,
    );
    assert!(launch.notice.contains("Couldn't start thread: offline"));
    assert!(matches!(
        launch
            .reduce(press(KeyCode::Enter), &fixture.fleet)
            .as_slice(),
        [Effect::LaunchDraft { .. }]
    ));

    let mut startup = App::new(fixture.local_env.clone(), &scheme);
    let _ignored = startup.reduce(Msg::Restore("cli prompt".into()), &fixture.fleet);
    let effects = startup.reduce(Msg::StartupLaunch, &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchDraft {
            origin: LaunchOrigin::Startup,
            ..
        }]
    ));
}

#[test]
fn busy_steering_affordance_is_distinct_from_live_steering() {
    let fixture = Fixture::new();
    let working = fleet_with_status(&fixture, ThreadStatus::Working);
    let mut app = shell(&fixture);
    let _ignored = app.reduce(Msg::Refresh, &working);
    assert!(app.busy(&working));
    assert!(!app.active_steering(&working));
    let _ignored = app.reduce(Msg::Input(Event::Paste("steer".into())), &working);
    assert!(!app.active_steering(&working));
    let rows = app.sidebar.rows(&working, &app.steering);
    let active = rows
        .iter()
        .find(|row| row.target == Target::Thread(fixture.active_key.clone()))
        .expect("active row");
    assert!(!active.steering);
    assert!(active.text.contains('●'));
    assert!(!active.text.contains('◆'));

    let turn_id = TurnId::new();
    let _ignored = app.reduce(
        Msg::Sent {
            key: fixture.active_key.clone(),
            revision: 1,
            outcome: Ok(SendOutcome::Steering { turn_id }),
        },
        &working,
    );
    assert!(app.active_steering(&working));
    let rows = app.sidebar.rows(&working, &app.steering);
    let active = rows
        .iter()
        .find(|row| row.target == Target::Thread(fixture.active_key.clone()))
        .expect("active row");
    assert!(active.steering);
    assert!(active.text.contains('◆'));

    let idle = fleet_with_status(&fixture, ThreadStatus::Idle);
    let _ignored = app.reduce(Msg::Refresh, &idle);
    assert!(!app.active_steering(&idle));

    let live = fleet_with_status(&fixture, ThreadStatus::Steering);
    let live_app = shell(&fixture);
    assert!(live_app.active_steering(&live));
    let rows = live_app.sidebar.rows(&live, &live_app.steering);
    assert!(
        rows.iter()
            .find(|row| row.target == Target::Thread(fixture.active_key.clone()))
            .is_some_and(|row| row.steering && row.text.contains('◆'))
    );
}

#[test]
fn form_keeps_edits_on_refresh_and_submits_with_typed_ack() {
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
    let Some(Dialog::Form(form)) = app.dialogs.top() else {
        panic!("form should stay open while submitting");
    };
    let request_id = form.id().to_string();
    assert!(form.submitting);
    // Editing keys are trapped while the answer RPC is in flight.
    assert!(
        app.reduce(press(KeyCode::Char('x')), &fixture.fleet)
            .is_empty()
    );
    let _ignored = app.reduce(Msg::Refresh, &fixture.fleet);
    let Some(Dialog::Form(form)) = app.dialogs.top() else {
        panic!("form must stay open while submitting");
    };
    assert!(form.submitting);
    assert_eq!(form.values.display(0), "Cancel and re-prompt");

    let _ignored = app.reduce(
        Msg::Answered {
            key: fixture.active_key.clone(),
            request_id: request_id.clone(),
            outcome: Err("connection lost".into()),
        },
        &fixture.fleet,
    );
    let Some(Dialog::Form(form)) = app.dialogs.top() else {
        panic!("form stays open after failed submission");
    };
    assert!(!form.submitting);
    assert_eq!(form.error, "connection lost");
    assert_eq!(form.values.display(0), "Cancel and re-prompt");
    assert_eq!(form.values.display(1), "Preserve the steer slot!");
    assert_eq!(form.values.display(2), "no");
    assert!(app.notice.contains("Couldn't answer: connection lost"));

    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Answer(_, _, QuestionAnswer::Accept { .. })]
    ));
    let _ignored = app.reduce(
        Msg::Answered {
            key: fixture.active_key.clone(),
            request_id,
            outcome: Ok(()),
        },
        &fixture.fleet,
    );
    assert!(app.dialogs.top().is_none());
    let _ignored = app.reduce(Msg::Notice("server notice".into()), &fixture.fleet);
    let _ignored = app.reduce(Msg::Refresh, &fixture.fleet);
    assert!(app.dialogs.top().is_none());
}

#[test]
fn clipped_question_shows_resize_and_only_cancels() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = app.reduce(Msg::Refresh, &fixture.fleet);
    let _ignored = app.reduce(rendered(24, 6, Some(false)), &fixture.fleet);
    for msg in [
        press(KeyCode::Char('y')),
        press(KeyCode::Char('1')),
        press(KeyCode::Enter),
        press(KeyCode::Down),
        press(KeyCode::Enter),
        Msg::Input(Event::Paste("ignored".into())),
    ] {
        assert!(app.reduce(msg, &fixture.fleet).is_empty());
    }
    let Some(Dialog::Form(form)) = app.dialogs.top() else {
        panic!("clipped form remains open");
    };
    assert_eq!(form.values.display(0), "Wait for safe boundary");
    assert!(!form.submitting);
    let effects = app.reduce(press(KeyCode::Esc), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Answer(_, _, QuestionAnswer::Cancel)]
    ));
}

#[test]
fn help_is_display_only_and_the_sidebar_toggles() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = app.reduce(rendered(130, 40, None), &fixture.fleet);
    let effects = leader(&mut app, KeyCode::Char('?'), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(matches!(app.dialogs.top(), Some(Dialog::Help(_))));
    let _ignored = app.reduce(Msg::Input(Event::Paste("quit".into())), &fixture.fleet);
    let effects = app.reduce(press(KeyCode::Enter), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(app.dialogs.top().is_none(), "help closes without executing");

    let _ignored = leader(&mut app, KeyCode::Char('s'), &fixture.fleet);
    assert_eq!(app.sidebar_dock, crate::app::DockPreference::Shown);
    assert_eq!(app.focus, Focus::Sidebar);
    let _ignored = leader(&mut app, KeyCode::Char('s'), &fixture.fleet);
    assert_eq!(app.sidebar_dock, crate::app::DockPreference::Hidden);
    assert_eq!(app.focus, Focus::Composer);

    let _ignored = app.reduce(rendered(92, 30, None), &fixture.fleet);
    let _ignored = leader(&mut app, KeyCode::Char('s'), &fixture.fleet);
    assert_eq!(app.focus, Focus::Sidebar);
    let _ignored = leader(&mut app, KeyCode::Char('s'), &fixture.fleet);
    assert_eq!(app.focus, Focus::Composer);
}

#[test]
fn reselecting_listed_tab_without_view_retries_open() {
    let fixture = Fixture::new();
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let snapshot = env.workspace.snapshot().expect("snapshot").clone();
    env.workspace = Workspace::from_snapshot(snapshot);
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Light),
    );
    let first = app.reduce(Msg::Open(fixture.active_key.clone()), &fleet);
    assert!(matches!(
        first.as_slice(),
        [Effect::Restore, Effect::Open(_)]
    ));
    let second = app.reduce(Msg::Open(fixture.active_key.clone()), &fleet);
    assert!(
        matches!(second.as_slice(), [Effect::Restore, Effect::Open(key)] if *key == fixture.active_key)
    );
}

#[test]
fn modal_ignores_background_clicks_and_selects_with_the_mouse() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let switcher = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    let _effects = app.reduce(Msg::Input(Event::Key(switcher)), &fixture.fleet);
    let studio = studio_thread(&fixture);
    let _effects = app.reduce(
        Msg::Input(Event::Paste("Studio deployment".into())),
        &fixture.fleet,
    );
    let geometry = Geometry {
        area: Rect::new(0, 0, 130, 40),
        hits: vec![
            (Rect::new(0, 0, 32, 1), Hit::Open(studio.clone())),
            (Rect::new(0, 0, 130, 40), Hit::Backdrop),
            (Rect::new(20, 8, 50, 20), Hit::Dialog),
            (Rect::new(20, 10, 50, 1), Hit::Pick(0)),
        ],
        max_scroll: 0,
        sidebar_rect: Rect::default(),
        context_rect: Rect::default(),
        context_max_scroll: 0,
        form_safe: None,
        visible_attachments: Vec::new(),
        focus_scroll: None,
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
    let _effects = app.reduce(click(9), &fixture.fleet);
    assert!(app.dialogs.top().is_some(), "the panel swallows clicks");
    assert_eq!(app.active(), Some(&fixture.active_key));
    let _effects = app.reduce(click(10), &fixture.fleet);
    assert_eq!(app.active(), Some(&studio));

    let switcher = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    let _effects = app.reduce(Msg::Input(Event::Key(switcher)), &fixture.fleet);
    let _effects = app.reduce(click(0), &fixture.fleet);
    assert!(app.dialogs.top().is_none(), "clicking away closes a dialog");
    assert_eq!(app.active(), Some(&studio), "and does nothing else");
}

#[test]
fn steering_shadow_clears_on_close_and_live_transition() {
    let fixture = Fixture::new();
    let working = fleet_with_status(&fixture, ThreadStatus::Working);
    let steering_fleet = fleet_with_status(&fixture, ThreadStatus::Steering);
    let row = |app: &App, fleet: &FleetState| {
        app.sidebar
            .rows(fleet, &app.steering)
            .into_iter()
            .find(|row| row.target == Target::Thread(fixture.active_key.clone()))
            .expect("active row")
    };

    let mut live = shell(&fixture);
    let _ignored = live.reduce(Msg::Refresh, &working);
    let _ignored = live.reduce(
        Msg::Sent {
            key: fixture.active_key.clone(),
            revision: 1,
            outcome: Ok(SendOutcome::Steering {
                turn_id: TurnId::new(),
            }),
        },
        &working,
    );
    assert!(live.steering.contains_key(&fixture.active_key));
    let _ignored = live.reduce(Msg::Refresh, &steering_fleet);
    assert!(
        live.steering.is_empty(),
        "live Steering status is the single source of truth"
    );
    let active = row(&live, &steering_fleet);
    assert!(active.steering && active.text.contains('◆'));
    let _ignored = live.reduce(Msg::Refresh, &working);
    let settled = row(&live, &working);
    assert!(!settled.steering && !settled.text.contains('◆'));

    let mut closed = shell(&fixture);
    let _ignored = closed.reduce(Msg::Refresh, &working);
    let _ignored = closed.reduce(
        Msg::Sent {
            key: fixture.active_key.clone(),
            revision: 1,
            outcome: Ok(SendOutcome::Steering {
                turn_id: TurnId::new(),
            }),
        },
        &working,
    );
    assert!(closed.steering.contains_key(&fixture.active_key));
    let _ignored = leader(&mut closed, KeyCode::Char('w'), &working);
    assert!(closed.tabs.is_empty());
    assert!(closed.steering.is_empty());
    let _ignored = closed.reduce(Msg::Refresh, &steering_fleet);
    assert!(row(&closed, &steering_fleet).steering);
    let _ignored = closed.reduce(Msg::Refresh, &working);
    assert!(!row(&closed, &working).steering);
}

#[test]
fn clicking_away_never_answers_a_question() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = leader(&mut app, KeyCode::Char('a'), &fixture.fleet);
    assert!(matches!(app.dialogs.top(), Some(Dialog::Form(_))));
    let _ignored = app.reduce(
        Msg::Rendered(Geometry {
            hits: vec![(Rect::new(0, 0, 130, 40), Hit::Backdrop)],
            ..Geometry::default()
        }),
        &fixture.fleet,
    );
    let click = Msg::Input(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.reduce(click, &fixture.fleet).is_empty());
    assert!(matches!(app.dialogs.top(), Some(Dialog::Form(_))));
}

#[test]
fn escape_interrupts_only_when_pressed_twice() {
    let fixture = Fixture::new();
    let working = fleet_with_status(&fixture, ThreadStatus::Working);
    let mut app = shell(&fixture);
    assert!(app.reduce(press(KeyCode::Esc), &working).is_empty());
    let _typed = app.reduce(press(KeyCode::Char('a')), &working);
    assert!(
        app.reduce(press(KeyCode::Esc), &working).is_empty(),
        "another key in between starts over"
    );
    let effects = app.reduce(press(KeyCode::Esc), &working);
    assert!(
        matches!(effects.as_slice(), [Effect::Stop(key)] if *key == fixture.active_key),
        "{effects:?}"
    );
}

#[test]
fn ctrl_c_clears_the_prompt_before_it_quits() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let interrupt = || press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let _typed = app.reduce(Msg::Input(Event::Paste("draft".into())), &fixture.fleet);
    let effects = app.reduce(interrupt(), &fixture.fleet);
    assert!(matches!(effects.as_slice(), [Effect::Save(text)] if text.is_empty()));
    assert_eq!(app.composer.lines(), [""]);
    assert!(matches!(
        app.reduce(interrupt(), &fixture.fleet).as_slice(),
        [Effect::Quit]
    ));
}

#[test]
fn a_new_thread_starts_empty_where_the_last_one_was() {
    let fixture = Fixture::new();
    let mut app = shell(&fixture);
    let _ignored = leader(&mut app, KeyCode::Char('n'), &fixture.fleet);
    assert_eq!(app.active(), None);
    assert!(
        app.tabs.contains(&fixture.active_key),
        "the thread stays open"
    );
    let summary = fixture
        .fleet
        .summary(&fixture.active_key)
        .expect("active summary");
    assert_eq!(app.new_thread_cwd(&fixture.fleet), summary.cwd);
    let (harness, settings) = app.launch_settings(&fixture.local_env, None);
    assert_eq!(harness, summary.harness);
    assert_eq!(settings, summary.settings);
}
