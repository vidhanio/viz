//! Tab strip state and metadata projection tests.

use viz_app::{
    Drafts, EnvId, Tabs, ThreadKey, fixture,
    protocol::{ThreadId, ThreadStatus},
};

fn parsed_thread(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}")).expect("valid thread id")
}

fn key(env: &EnvId, number: u64) -> ThreadKey {
    ThreadKey::new(env.clone(), parsed_thread(number))
}

#[test]
fn open_focus_close_uses_mru_fallback_for_active_tab() {
    let env = EnvId::local();
    let first = key(&env, 1);
    let second = key(&env, 2);
    let third = key(&env, 3);
    let mut tabs = Tabs::new();
    assert!(tabs.is_empty());
    assert!(tabs.open_or_focus(&first));
    assert!(tabs.open_or_focus(&second));
    assert!(tabs.open_or_focus(&third));
    assert!(
        !tabs.open_or_focus(&second),
        "focusing an open tab adds nothing"
    );
    assert_eq!(tabs.open(), &[first.clone(), second.clone(), third.clone()]);
    assert_eq!(tabs.active(), Some(&second));
    assert!(tabs.focus(&first));
    assert!(!tabs.focus(&key(&env, 99)));
    assert_eq!(tabs.active(), Some(&first));
    assert!(tabs.close(&first));
    assert_eq!(
        tabs.active(),
        Some(&second),
        "MRU after closing first is second"
    );
    assert!(tabs.close(&third), "closing inactive tab works");
    assert_eq!(tabs.active(), Some(&second));
    assert!(tabs.close(&second));
    assert!(tabs.is_empty());
    assert_eq!(tabs.active(), None);
    assert!(!tabs.close(&second));
}

#[test]
fn next_prev_and_select_index_cycle_and_wrap() {
    let env = EnvId::local();
    let first = key(&env, 1);
    let second = key(&env, 2);
    let third = key(&env, 3);
    let mut tabs = Tabs::new();
    assert!(tabs.next().is_none());
    let _opened = tabs.open_or_focus(&first);
    let _opened = tabs.open_or_focus(&second);
    let _opened = tabs.open_or_focus(&third);
    assert_eq!(tabs.active(), Some(&third));
    assert_eq!(tabs.next(), Some(&first), "next wraps");
    assert_eq!(tabs.active(), Some(&first));
    assert_eq!(tabs.next(), Some(&second));
    assert_eq!(tabs.prev(), Some(&first));
    assert_eq!(tabs.prev(), Some(&third), "prev wraps");
    assert_eq!(tabs.select_index(1), Some(&second));
    assert_eq!(tabs.active(), Some(&second));
    assert_eq!(tabs.select_index(9), None);
    assert_eq!(tabs.active(), Some(&second));
}

#[test]
fn close_others_keeps_only_target_and_returns_closed_tabs() {
    let env = EnvId::local();
    let first = key(&env, 1);
    let second = key(&env, 2);
    let third = key(&env, 3);
    let mut tabs = Tabs::new();
    let _opened = tabs.open_or_focus(&first);
    let _opened = tabs.open_or_focus(&second);
    let _opened = tabs.open_or_focus(&third);
    let closed = tabs.close_others(&second);
    assert_eq!(closed, vec![first.clone(), third.clone()]);
    assert_eq!(tabs.open(), std::slice::from_ref(&second));
    assert_eq!(tabs.active(), Some(&second));
    assert_eq!(tabs.close_others(&first).len(), 0);
    assert_eq!(tabs.open(), std::slice::from_ref(&second));
}

#[test]
fn prune_drops_deleted_threads_and_selects_fallback() {
    let fixture = fixture::Fixture::new();
    let mut tabs = Tabs::new();
    let missing_local = key(&fixture.local_env, 999);
    let missing_env = key(&EnvId::parse("gone").expect("env"), 1);
    let _opened = tabs.open_or_focus(&fixture.active_key);
    let _opened = tabs.open_or_focus(&missing_local);
    let _opened = tabs.open_or_focus(&fixture.studio_child_key);
    let _opened = tabs.open_or_focus(&missing_env);
    let removed = tabs.prune(&fixture.fleet);
    assert_eq!(removed, vec![missing_local.clone(), missing_env.clone()]);
    assert_eq!(
        tabs.open(),
        &[fixture.active_key.clone(), fixture.studio_child_key.clone()]
    );
    assert_eq!(tabs.active(), Some(&fixture.studio_child_key));
    assert!(!tabs.contains(&missing_local));
}

#[test]
fn pending_open_tab_is_exempt_from_prune_until_resolved() {
    let fixture = fixture::Fixture::new();
    let pending = key(&fixture.local_env, 999);
    let mut tabs = Tabs::new();
    let _opened = tabs.open_or_focus(&fixture.active_key);
    let _opened = tabs.open_or_focus(&pending);
    tabs.mark_pending(&pending);
    assert_eq!(tabs.prune(&fixture.fleet).len(), 0);
    assert!(tabs.contains(&pending));
    tabs.resolve_pending(&pending);
    assert_eq!(tabs.prune(&fixture.fleet), vec![pending.clone()]);
    assert!(!tabs.contains(&pending));
}

#[test]
fn prune_keeps_tabs_for_environments_without_a_snapshot_yet() {
    use viz_app::{EnvState, protocol::WorkspaceSnapshot};
    use viz_client::{ConnectionStatus, Endpoint, SocketPath, Workspace};

    let env_id = EnvId::parse("loading").expect("env");
    let env = EnvState {
        id: env_id.clone(),
        endpoint: Endpoint::Unix(
            SocketPath::new(std::path::PathBuf::from("/tmp/viz-tabs-test.sock")).expect("socket"),
        ),
        local: false,
        status: ConnectionStatus::Connecting,
        workspace: Workspace::default(),
        workspace_rev: 0,
        canonical_environment: None,
    };
    let fleet = viz_app::FleetState::new(vec![env], EnvId::local());
    let pending = key(&env_id, 1);
    let mut tabs = Tabs::new();
    let _opened = tabs.open_or_focus(&pending);
    assert_eq!(tabs.prune(&fleet).len(), 0);
    assert!(tabs.contains(&pending));

    let snapshot = WorkspaceSnapshot {
        threads: Vec::new(),
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    };
    let loaded = EnvState {
        id: env_id.clone(),
        status: ConnectionStatus::Connecting,
        workspace: Workspace::from_snapshot(snapshot),
        ..fleet.env(&env_id).expect("env").clone()
    };
    let fleet = viz_app::FleetState::new(vec![loaded], EnvId::local());
    assert_eq!(tabs.prune(&fleet), vec![pending]);
}

#[test]
fn tab_views_project_title_env_badge_status_presence_and_dirty_drafts() {
    let fixture = fixture::Fixture::new();
    let mut drafts = Drafts::new();
    let active_target = viz_app::DraftTarget::Thread(fixture.active_key.clone());
    let _revision = drafts.set_text(&active_target, "typing a follow-up");
    let tabs = fixture.tabs();
    let views = tabs.views(&fixture.fleet, &drafts);
    assert_eq!(views.len(), 2);
    let active = &views[0];
    assert_eq!(active.key, fixture.active_key);
    assert_eq!(active.title, "Refactor session resolver");
    assert_eq!(active.env_badge.as_deref(), Some("@local"));
    assert_eq!(active.status, ThreadStatus::WaitingQuestion);
    assert!(active.attention);
    assert!(!active.unread);
    assert_eq!(active.presence, viz_app::protocol::HarnessPresence::Ready);
    assert!(active.dirty);

    let studio = &views[1];
    assert_eq!(studio.key, fixture.studio_child_key);
    assert_eq!(studio.title, "Peer review resolver");
    assert_eq!(studio.env_badge.as_deref(), Some("@studio"));
    assert_eq!(studio.status, ThreadStatus::Working);
    assert!(!studio.attention);
    assert_eq!(studio.presence, viz_app::protocol::HarnessPresence::Opening);
    assert!(!studio.dirty);

    let single_env =
        viz_app::FleetState::new(fixture.fleet.envs[..1].to_vec(), fixture.local_env.clone());
    let single_views = tabs.views(&single_env, &drafts);
    assert_eq!(single_views[0].env_badge, None);
    assert_eq!(
        tabs.view(&fixture.active_key, &fixture.fleet, &drafts)
            .map(|view| view.dirty),
        Some(true)
    );
    assert_eq!(
        tabs.view(&key(&fixture.local_env, 999), &fixture.fleet, &drafts),
        None
    );
}

#[test]
fn unread_tabs_report_unread_without_attention() {
    use viz_app::{EnvState, FleetState, protocol::WorkspaceSnapshot};
    use viz_client::{ConnectionStatus, Endpoint, SocketPath, Workspace};

    let env_id = EnvId::local();
    let mut summary = fixture::Fixture::new()
        .fleet
        .summary(&fixture::Fixture::new().active_key)
        .cloned()
        .expect("fixture summary");
    summary.unread = true;
    summary.status = ThreadStatus::Idle;
    let workspace = Workspace::from_snapshot(WorkspaceSnapshot {
        threads: vec![summary],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    });
    let env = EnvState {
        id: env_id.clone(),
        endpoint: Endpoint::Unix(
            SocketPath::new(std::path::PathBuf::from("/tmp/viz-tabs-test.sock")).expect("socket"),
        ),
        local: true,
        status: ConnectionStatus::Connecting,
        workspace,
        workspace_rev: 0,
        canonical_environment: None,
    };
    let key = key(&env_id, 1);
    let fleet = FleetState::new(vec![env], env_id);
    let mut tabs = Tabs::new();
    let _opened = tabs.open_or_focus(&key);
    let view = tabs.view(&key, &fleet, &Drafts::new()).expect("tab view");
    assert!(view.unread);
    assert!(
        !view.attention,
        "unread renders separately from attention marks"
    );
}
