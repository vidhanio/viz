//! Additional W5.4 workflow state-machine tests.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "tests extract specific effect variants"
)]

use super::*;

#[test]
fn fork_and_new_thread_worktree_flows_emit_expected_effects() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.action(Action::ForkThread, &fixture.fleet);
    assert_eq!(prompt(&app).title, "Fork thread");
    let _ignored = app.reduce(key(Code::Char('u'), Mods::CONTROL), &fixture.fleet);
    let _ignored = app.reduce(paste("Forked"), &fixture.fleet);
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    assert_eq!(workflow_title(&app), "Fork worktree");
    assert_eq!(
        workflow_labels(&app),
        vec!["Same checkout", "New worktree…"]
    );
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    assert_eq!(prompt(&app).title, "Fork branch name");
    let _ignored = app.reduce(paste("bad branch"), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(effects.is_empty());
    assert!(prompt(&app).error.is_some());
    let _ignored = app.reduce(key(Code::Char('u'), Mods::CONTROL), &fixture.fleet);
    let _ignored = app.reduce(paste("feature/fork"), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::ForkThread {
            source,
            title,
            worktree_branch
        }] if *source == fixture.active_key
            && title.as_deref() == Some("Forked")
            && worktree_branch.as_deref() == Some("feature/fork")
    ));
    let fork_key = ThreadKey::new(fixture.local_env.clone(), ThreadId::new());
    let effects = app.reduce(
        Msg::Forked {
            result: Ok(fork_key.clone()),
        },
        &fixture.fleet,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::Restore, Effect::Open(open)] if *open == fork_key
    ));
    assert_eq!(app.active(), Some(&fork_key));
    assert_eq!(app.notice, "thread forked");

    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let _ignored = app.action(Action::ForkThread, &fixture.fleet);
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::ForkThread {
                worktree_branch: None,
                ..
            }]
        ),
        "{effects:?}"
    );
}

#[test]
fn new_thread_worktree_and_branch_flow_uses_git_listings_and_settings() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.action(Action::NewThread, &fixture.fleet);
    assert_eq!(workflow_title(&app), "New thread");
    assert!(
        workflow_labels(&app)
            .iter()
            .any(|label| label == "Enter directory…")
    );
    let _ignored = app.reduce(paste("/home/viz/work/viz"), &fixture.fleet);
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    assert_eq!(workflow_title(&app), "Worktree");
    assert_eq!(
        workflow_labels(&app),
        vec![
            "Current checkout",
            "Existing worktree…",
            "New branch / worktree…"
        ]
    );
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    let request_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::LoadBranches {
                request_id,
                env,
                path,
            } => {
                assert_eq!(env, &fixture.local_env);
                assert_eq!(path, "/home/viz/work/viz");
                Some(*request_id)
            }
            _ => None,
        })
        .expect("load branches effect");
    assert_eq!(workflow_labels(&app), vec!["Loading branches…"]);
    let _ignored = app.reduce(
        Msg::BranchesLoaded {
            request_id,
            result: Ok(vec![
                GitBranch {
                    name: "main".into(),
                    remote: false,
                    current: true,
                },
                GitBranch {
                    name: "feature/x".into(),
                    remote: false,
                    current: false,
                },
                GitBranch {
                    name: "origin/main".into(),
                    remote: true,
                    current: false,
                },
            ]),
        },
        &fixture.fleet,
    );
    assert_eq!(workflow_title(&app), "New worktree branch");
    assert_eq!(
        workflow_labels(&app),
        vec!["Enter branch name…", "feature/x"]
    );
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchThreadIn {
            env,
            cwd,
            worktree_branch,
            ..
        }] if *env == fixture.local_env
            && cwd == "/home/viz/work/viz"
            && worktree_branch.as_deref() == Some("feature/x")
    ));

    let target = crate::pickers::DraftTarget::New(fixture.local_env.clone());
    let _effects = app.dispatch_picker_action(
        crate::pickers::PickerAction::ChooseModel {
            target,
            model: Some("claude-sonnet-4".into()),
        },
        &fixture.fleet,
    );
    let (_, settings) = app.launch_settings(&fixture.local_env, None);
    assert_eq!(settings.model.as_deref(), Some("claude-sonnet-4"));

    let (fixture2, mut second) = fixture_app();
    let _ignored = second.action(Action::NewThread, &fixture2.fleet);
    let _ignored = second.reduce(press(Code::Enter), &fixture2.fleet);
    let _ignored = second.reduce(press(Code::Down), &fixture2.fleet);
    let effects = second.reduce(press(Code::Enter), &fixture2.fleet);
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
            result: Ok(vec![
                GitWorktree {
                    path: "/home/viz/work/viz".into(),
                    branch: Some("main".into()),
                    main: true,
                    bare: false,
                },
                GitWorktree {
                    path: "/home/viz/work/viz-feature".into(),
                    branch: Some("feature".into()),
                    main: false,
                    bare: false,
                },
            ]),
        },
        &fixture2.fleet,
    );
    assert_eq!(workflow_title(&second), "Existing worktree");
    assert_eq!(workflow_labels(&second), vec!["feature"]);
    let effects = second.reduce(press(Code::Enter), &fixture2.fleet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::LaunchThreadIn {
            cwd,
            worktree_branch: None,
            ..
        }] if cwd == "/home/viz/work/viz-feature"
    ));
    let _ignored = second.action(Action::NewThread, &fixture2.fleet);
    let _ignored = second.reduce(paste("Enter directory"), &fixture2.fleet);
    let _ignored = second.reduce(press(Code::Enter), &fixture2.fleet);
    assert_eq!(prompt(&second).title, "New thread directory");
    let _ignored = second.reduce(paste("relative/path"), &fixture2.fleet);
    let effects = second.reduce(press(Code::Enter), &fixture2.fleet);
    assert!(effects.is_empty());
    assert!(
        prompt(&second)
            .error
            .as_deref()
            .is_some_and(|error| error.contains("absolute"))
    );
}

#[test]
fn worktree_picker_switches_to_existing_thread_or_creates_branch() {
    let (fixture, mut app) = fixture_app();
    let effects = app.action(Action::OpenWorktreePicker, &fixture.fleet);
    let request_id = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::LoadWorktrees { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("load worktrees effect");
    let worktree = GitWorktree {
        path: "/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver".into(),
        branch: Some("session-resolver".into()),
        main: false,
        bare: false,
    };
    let _ignored = app.reduce(
        Msg::WorktreesLoaded {
            request_id,
            result: Ok(vec![worktree]),
        },
        &fixture.fleet,
    );
    assert_eq!(workflow_title(&app), "Worktrees");
    let labels = workflow_labels(&app);
    assert!(labels.contains(&"session-resolver".to_owned()));
    assert!(labels.contains(&"New branch / worktree…".to_owned()));
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(app.dialogs.top().is_none());
    assert_eq!(app.active(), Some(&fixture.active_key));

    let _ignored = app.action(Action::OpenWorktreePicker, &fixture.fleet);
    let _ignored = app.reduce(
        Msg::WorktreesLoaded {
            request_id: app.workflow.git_next,
            result: Ok(vec![GitWorktree {
                path: "/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver".into(),
                branch: Some("session-resolver".into()),
                main: false,
                bare: false,
            }]),
        },
        &fixture.fleet,
    );
    let _ignored = app.reduce(press(Code::Down), &fixture.fleet);
    let effects = app.reduce(press(Code::Enter), &fixture.fleet);
    assert!(
        matches!(effects.as_slice(), [Effect::LoadBranches { .. }]),
        "{effects:?}"
    );
}

#[test]
fn subagent_switcher_and_parent_jump_cross_environments() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(key(Code::Char('s'), Mods::ALT), &fixture.fleet);
    assert_eq!(workflow_title(&app), "Subagents");
    let labels = workflow_labels(&app);
    assert!(
        labels
            .iter()
            .any(|label| label.contains("Extract parser state machine")),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|label| label.contains("Peer review resolver"))
    );
    let hints = workflow_hints(&app);
    assert!(
        hints.iter().any(|hint| hint.contains("@studio")),
        "{hints:?}"
    );
    let _ignored = app.reduce(paste("Peer review"), &fixture.fleet);
    let _ignored = app.reduce(press(Code::Enter), &fixture.fleet);
    assert_eq!(app.active(), Some(&fixture.studio_child_key));

    let _ignored = app.reduce(key(Code::Char('s'), Mods::ALT), &fixture.fleet);
    let labels = workflow_labels(&app);
    assert!(
        labels
            .iter()
            .any(|label| label.contains("Jump to parent thread")),
        "{labels:?}"
    );
    let _ignored = app.reduce(press(Code::Esc), &fixture.fleet);
    let _ignored = app.reduce(key(Code::Char('p'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.active(), Some(&fixture.active_key));
    let _ignored = app.reduce(key(Code::Char('p'), Mods::ALT), &fixture.fleet);
    assert_eq!(app.notice, "parent: this thread has no parent");
}

#[test]
fn usage_overlay_renders_fleet_windows_and_refreshes() {
    let (fixture, mut app) = fixture_app();
    let _ignored = app.reduce(key(Code::Char('u'), Mods::ALT), &fixture.fleet);
    assert!(matches!(app.dialogs.top(), Some(Dialog::Usage(_))));
    let text = render(&app, &fixture);
    for needle in [
        "Subscription usage",
        "Claude",
        "Max",
        "@local",
        "✓ Available",
        "5h",
        "42%",
        "weekly",
        "18.5%",
        "resets 2023-11-14 23:13 UTC",
        "OpenAI",
        "Plus",
        "! Stale",
        "probe timed out",
        "63%",
        "r refresh",
    ] {
        assert!(
            text.contains(needle),
            "usage overlay missing {needle:?}:\n{text}"
        );
    }
    assert!(text.contains('█') && text.contains('░'), "{text}");

    let effects = app.reduce(press(Code::Char('r')), &fixture.fleet);
    let (first_request, envs) = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::RefreshUsage { request_id, envs } => Some((*request_id, envs.clone())),
            _ => None,
        })
        .expect("refresh usage effect");
    assert_eq!(envs.len(), 2);
    let loading = render(&app, &fixture);
    assert!(loading.contains("Refreshing usage…"), "{loading}");
    assert!(
        app.reduce(press(Code::Char('r')), &fixture.fleet)
            .is_empty(),
        "refresh is ignored while loading"
    );
    let _ignored = app.reduce(
        Msg::UsageRefreshed {
            request_id: first_request,
            result: Err("network down".into()),
        },
        &fixture.fleet,
    );
    let failed = render(&app, &fixture);
    assert!(failed.contains("network down"), "{failed}");
    assert!(!failed.contains("Refreshing usage…"));
    let effects = app.reduce(press(Code::Char('r')), &fixture.fleet);
    let second_request = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::RefreshUsage { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .expect("second refresh usage effect");
    assert!(second_request > first_request);
    let _ignored = app.reduce(
        Msg::UsageRefreshed {
            request_id: second_request,
            result: Ok(()),
        },
        &fixture.fleet,
    );
    let finished = render(&app, &fixture);
    assert!(!finished.contains("network down"));
    assert!(!finished.contains("Refreshing usage…"));
}

#[test]
fn remote_new_thread_targets_never_suggest_local_default_cwd() {
    let fixture = Fixture::new();
    let mut app = App::new(
        fixture.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(
        Msg::WorkspaceCwd("/laptop/workspace".into()),
        &fixture.fleet,
    );
    let _ignored = app.reduce(Msg::Open(fixture.studio_child_key.clone()), &fixture.fleet);
    assert_eq!(app.env, fixture.studio_env);
    let _ignored = app.action(Action::NewThread, &fixture.fleet);
    let labels = workflow_labels(&app);
    assert!(
        !labels
            .iter()
            .any(|label| label.contains("/laptop/workspace")),
        "remote directory choices must not include the laptop cwd: {labels:?}"
    );
    let _ignored = app.reduce(Msg::Open(fixture.active_key.clone()), &fixture.fleet);
    let _ignored = app.action(Action::NewThread, &fixture.fleet);
    let labels = workflow_labels(&app);
    assert!(
        labels
            .iter()
            .any(|label| label.contains("/laptop/workspace")),
        "local directory choices still include the workspace cwd: {labels:?}"
    );
}
