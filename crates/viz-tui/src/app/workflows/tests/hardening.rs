//! Hardening regression scenarios for dialogs, request ids, history, and usage.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "tests extract specific effect and message variants"
)]

use super::*;

#[test]
fn delete_confirmation_requires_explicit_unmodified_press() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.action(Action::DeleteThread, &fixture.fleet);
    let Some(Dialog::Confirm(confirm)) = app.dialogs.top() else {
        panic!("confirm dialog");
    };
    assert_eq!(
        confirm.selected,
        crate::dialog::ConfirmChoice::Cancel,
        "delete must default to Cancel"
    );
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty(), "default Enter cancels, never deletes");
    assert!(app.dialogs.top().is_none());

    let _ignored = app.action(Action::DeleteThread, &fixture.fleet);
    let _ignored = app.reduce(press(Code::Right), &fixture.fleet);
    let mut repeated = KeyEvent::new(Code::Enter, Mods::NONE);
    repeated.kind = KeyEventKind::Repeat;
    let effects = app.reduce(Msg::Input(Event::Key(repeated)), &fixture.fleet);
    assert!(effects.is_empty(), "repeated Enter must not confirm delete");
    assert!(matches!(app.dialogs.top(), Some(Dialog::Confirm(_))));
    for modifiers in [Mods::CONTROL, Mods::ALT] {
        let effects = app.reduce(key(Code::Char('y'), modifiers), &fixture.fleet);
        assert!(effects.is_empty(), "modified y must not confirm delete");
        assert!(matches!(app.dialogs.top(), Some(Dialog::Confirm(_))));
    }

    let _ignored = app.reduce(
        Msg::Rendered(Geometry {
            form_safe: Some(false),
            ..Geometry::default()
        }),
        &fixture.fleet,
    );
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty(), "clipped modal must not confirm");
    let effects = app.reduce(press(Code::Char('y')), &fixture.fleet);
    assert!(effects.is_empty(), "clipped modal must not confirm with y");
    assert!(matches!(app.dialogs.top(), Some(Dialog::Confirm(_))));
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    assert!(app.dialogs.top().is_none());
}

#[test]
fn thread_missing_closes_pending_tab_without_clearing_draft() {
    let (fixture, mut app) = fixture_app();
    let missing = ThreadKey::new(fixture.local_env.clone(), ThreadId::new());
    let effects = app.reduce(Msg::Open(missing.clone()), &fixture.fleet);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Open(key) if key == &missing))
    );
    assert!(app.tabs.contains(&missing));
    let effects = app.reduce(
        Msg::ThreadMissing {
            key: missing.clone(),
            message: "thread missing".into(),
        },
        &fixture.fleet,
    );
    assert!(!app.tabs.contains(&missing));
    assert_eq!(app.notice, "thread missing");
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::ClearDraft { .. }))
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Close(key) if key == &missing
    )));
}

#[test]
fn delete_confirmation_buttons_are_clickable_and_warn_about_ignored_files() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.action(Action::DeleteThread, &fixture.fleet);
    let mut terminal = Terminal::new(TestBackend::new(132, 48)).expect("terminal");
    let mut rendered = None;
    terminal
        .draw(|frame| {
            rendered = Some(app.view(frame, &fixture.fleet, &Drafts::new()));
        })
        .expect("draw");
    let geometry = rendered.expect("geometry");
    let text = render(&app, &fixture);
    assert!(
        text.contains(".env"),
        "worktree warning must mention ignored files:\n{text}"
    );
    assert!(
        text.contains("@local"),
        "delete modal must show environment:\n{text}"
    );
    assert!(
        text.contains(&fixture.active_key.id.to_string()),
        "delete modal must show the full thread identity:\n{text}"
    );
    let delete_rect = geometry
        .hits
        .iter()
        .find_map(|(rect, hit)| {
            matches!(
                hit,
                crate::app::Hit::Confirm(crate::dialog::ConfirmChoice::Delete)
            )
            .then_some(*rect)
        })
        .expect("delete button hit rect");
    let cancel_rect = geometry
        .hits
        .iter()
        .find_map(|(rect, hit)| {
            matches!(
                hit,
                crate::app::Hit::Confirm(crate::dialog::ConfirmChoice::Cancel)
            )
            .then_some(*rect)
        })
        .expect("cancel button hit rect");
    assert!(delete_rect.width > 0 && cancel_rect.width > 0);
    let _ignored = app.reduce(Msg::Rendered(geometry), &fixture.fleet);
    let click = |column: u16, row: u16| {
        Msg::Input(Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: Mods::NONE,
        }))
    };
    let effects = app.reduce(
        click(
            delete_rect.x.saturating_add(delete_rect.width / 2),
            delete_rect.y,
        ),
        &fixture.fleet,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::DeleteThread { key }] if *key == fixture.active_key
    ));
    assert!(app.dialogs.top().is_none());
}

#[test]
fn delete_confirmation_warns_only_for_owned_managed_worktrees() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.action(Action::DeleteThread, &fixture.fleet);
    let Some(Dialog::Confirm(confirm)) = app.dialogs.top() else {
        panic!("confirm dialog");
    };
    assert_eq!(
        confirm.worktree.as_deref(),
        Some("/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver")
    );
    let text = render(&app, &fixture);
    assert!(text.contains("Managed worktree checkout"), "{text}");
    assert!(text.contains(".env"), "ignored files warning:\n{text}");

    let fixture = Fixture::new();
    let key = fixture.active_key.clone();
    let subdir = "/home/viz/work/viz/crates/viz-tui";
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    let summary = snapshot
        .threads
        .iter_mut()
        .find(|summary| summary.id == key.id)
        .expect("active summary");
    summary.worktree = None;
    summary.cwd = subdir.into();
    summary.repo = "/home/viz/work/viz".into();
    env.workspace = viz_app::Workspace::from_snapshot(snapshot);
    env.workspace_rev = env.workspace.workspace_rev();
    let fixture = Fixture { fleet, ..fixture };
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(key.clone()), &fixture.fleet);
    let _ignored = app.action(Action::DeleteThread, &fixture.fleet);
    let Some(Dialog::Confirm(confirm)) = app.dialogs.top() else {
        panic!("confirm dialog");
    };
    assert_eq!(confirm.worktree, None);
    let text = render(&app, &fixture);
    assert!(!text.contains("Managed worktree checkout"), "{text}");
    assert!(!text.contains(".env"), "{text}");
}

#[test]
fn search_request_ids_remain_monotonic_across_reopen() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(key(Code::Char('f'), Mods::CONTROL), &fixture.fleet);
    let first = app.reduce(paste("resolver"), &fixture.fleet);
    let (first_id, _, _) = search_effect(&first);
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('f'), Mods::CONTROL), &fixture.fleet);
    let second = app.reduce(paste("resolver"), &fixture.fleet);
    let (second_id, _, _) = search_effect(&second);
    assert!(second_id > first_id, "reopening search must not reset ids");
    let entry = fixture.active_view().entries()[0].clone();
    let row = hit_row(
        &fixture,
        &fixture.active_key,
        "Refactor session resolver",
        entry.id,
        "resolver snippet",
    );
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id: first_id,
            result: Ok(vec![row.clone()]),
            warning: None,
        },
        &fixture.fleet,
    );
    let Some(Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert!(
        search.hits().is_empty(),
        "old dialog response must be dropped"
    );
    assert!(search.loading());
    let _ignored = app.reduce(
        Msg::SearchResults {
            request_id: second_id,
            result: Ok(vec![row]),
            warning: Some("@studio: offline".into()),
        },
        &fixture.fleet,
    );
    let Some(Dialog::Search(search)) = app.dialogs.top() else {
        panic!("search dialog");
    };
    assert_eq!(search.hits().len(), 1);
    let text = render(&app, &fixture);
    assert!(text.contains("@studio: offline"), "{text}");
    assert!(text.contains("Refactor session resolver"), "{text}");
    assert!(text.contains("1 match"), "{text}");
}

#[test]
fn worktree_picker_errors_do_not_morph_and_closed_dialogs_ignore_results() {
    let (fixture, mut app) = fixture_app();
    let effects = app.action(Action::OpenWorktreePicker, &fixture.fleet);
    let request_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::LoadWorktrees { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("load worktrees effect");
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    assert!(app.dialogs.top().is_none());
    let _ignored = app.action(Action::NewThread, &fixture.fleet);
    let before = workflow_labels(&app);
    let _ignored = app.reduce(
        Msg::WorktreesLoaded {
            request_id,
            result: Ok(vec![GitWorktree {
                path: "/tmp/late".into(),
                branch: Some("late".into()),
                main: false,
                bare: false,
            }]),
        },
        &fixture.fleet,
    );
    assert_eq!(workflow_title(&app), "New thread");
    assert_eq!(workflow_labels(&app), before);

    let (fixture2, mut second) = fixture_app();
    let effects = second.action(Action::OpenWorktreePicker, &fixture2.fleet);
    let request_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::LoadWorktrees { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("load worktrees effect");
    let _ignored = second.reduce(
        Msg::WorktreesLoaded {
            request_id,
            result: Err("not a git repository".into()),
        },
        &fixture2.fleet,
    );
    assert!(second.dialogs.top().is_none());
    assert!(
        second.notice.contains("worktrees: not a git repository"),
        "{}",
        second.notice
    );
}

#[test]
fn history_results_resolve_pending_focus_and_tab_switch_clears_it() {
    let (fixture, mut app) = fixture_app();
    let entry = fixture.active_view().entries()[0].clone();
    let pending = crate::app::workflows::PendingFocus {
        key: fixture.active_key.clone(),
        entry_id: EntryId::new(),
        entry_seq: -1,
        history_requested: true,
    };
    app.workflow.focus = Some(pending.clone());
    let effects = app.reduce(
        Msg::HistoryLoaded {
            key: fixture.active_key.clone(),
            target: pending.entry_id,
            outcome: Ok(crate::HistoryOutcome::Exhausted),
        },
        &fixture.fleet,
    );
    assert!(effects.is_empty());
    assert!(app.pending_focus_entry(&fixture.active_key).is_none());
    assert!(app.notice.contains("no longer in the loaded transcript"));

    let pending = crate::app::workflows::PendingFocus {
        key: fixture.active_key.clone(),
        entry_id: EntryId::new(),
        entry_seq: -1,
        history_requested: true,
    };
    app.workflow.focus = Some(pending);
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    assert!(app.pending_focus_entry(&fixture.active_key).is_none());
    let _ignored = app.reduce(
        Msg::HistoryLoaded {
            key: fixture.active_key.clone(),
            target: entry.id,
            outcome: Err("offline".into()),
        },
        &fixture.fleet,
    );
    assert_eq!(app.active(), Some(&fixture.studio_child_key));
}

#[test]
fn stale_usage_refresh_does_not_mutate_reopened_dialog() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(key(Code::Char('u'), Mods::ALT), &fixture.fleet);
    let effects = app.reduce(press(Code::Char('r')), &fixture.fleet);
    let first = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::RefreshUsage { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("refresh usage effect");
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('u'), Mods::ALT), &fixture.fleet);
    let effects = app.reduce(press(Code::Char('r')), &fixture.fleet);
    let second = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::RefreshUsage { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("second refresh usage effect");
    assert!(second > first);
    let _ignored = app.reduce(
        Msg::UsageRefreshed {
            request_id: first,
            result: Err("stale failure".into()),
        },
        &fixture.fleet,
    );
    let Some(Dialog::Usage(usage)) = app.dialogs.top() else {
        panic!("usage dialog");
    };
    assert!(usage.loading());
    assert!(usage.error.is_none());
    let _ignored = app.reduce(
        Msg::UsageRefreshed {
            request_id: second,
            result: Ok(()),
        },
        &fixture.fleet,
    );
    let Some(Dialog::Usage(usage)) = app.dialogs.top() else {
        panic!("usage dialog");
    };
    assert!(!usage.loading());
    assert!(usage.error.is_none());
}
