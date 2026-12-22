//! Workspace tree projection tests: multi-env grouping, pinned repos,
//! recursive subagents, cross-env badges, cycle/orphan safety, and rollups.
#![expect(
    clippy::too_many_lines,
    clippy::needless_collect,
    reason = "tree tests keep each projection scenario in one linear readable test"
)]

use std::{collections::BTreeSet, path::PathBuf};

use proptest::prelude::*;
use viz_app::{
    EnvId, EnvState, FleetState, ThreadKey, fixture,
    protocol::{
        BotInfo, HarnessPresence, Hello, PROTOCOL_VERSION, SubscriptionId, ThreadBaseline,
        ThreadDetail, ThreadId, ThreadRef, ThreadStatus, ThreadSummary, WorkspaceSnapshot,
    },
    tree::{AttentionRollup, TreeFilter, WorkspaceTree},
};
use viz_client::{ConnectionStatus, Endpoint, SocketPath, ThreadView, Workspace};

fn env_id(name: &str) -> EnvId {
    EnvId::parse(name).expect("valid env id")
}

fn thread_id(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}")).expect("valid thread id")
}

#[derive(Clone)]
struct ThreadSpec {
    number: u64,
    title: &'static str,
    repo: &'static str,
    status: ThreadStatus,
    unread: bool,
    archived: bool,
    parent: Option<(&'static str, u64)>,
    bot: Option<&'static str>,
    updated_at: i64,
}

impl ThreadSpec {
    fn new(number: u64, title: &'static str, repo: &'static str) -> Self {
        Self {
            number,
            title,
            repo,
            status: ThreadStatus::Idle,
            unread: false,
            archived: false,
            parent: None,
            bot: None,
            updated_at: 100 + i64::try_from(number).expect("small fixture id"),
        }
    }

    const fn status(mut self, status: ThreadStatus) -> Self {
        self.status = status;
        self
    }

    const fn unread(mut self, unread: bool) -> Self {
        self.unread = unread;
        self
    }

    const fn archived(mut self, archived: bool) -> Self {
        self.archived = archived;
        self
    }

    const fn parent(mut self, env: &'static str, number: u64) -> Self {
        self.parent = Some((env, number));
        self
    }

    const fn bot(mut self, handle: &'static str) -> Self {
        self.bot = Some(handle);
        self
    }

    fn build(&self) -> ThreadSummary {
        ThreadSummary {
            id: thread_id(self.number),
            title: self.title.into(),
            repo: self.repo.into(),
            cwd: self.repo.into(),
            worktree: None,
            harness: Some("claude".into()),
            settings: viz_app::protocol::ThreadSettings::default(),
            parent: self.parent.map(|(env, number)| ThreadRef {
                env: env.into(),
                thread_id: thread_id(number),
            }),
            bot: self.bot.map(str::to_owned),
            archived: self.archived,
            unread: self.unread,
            status: self.status,
            updated_at: self.updated_at,
        }
    }
}

fn make_env(
    name: &str,
    local: bool,
    threads: Vec<ThreadSummary>,
    pinned_repos: Vec<&str>,
    bots: Vec<BotInfo>,
) -> EnvState {
    let snapshot = WorkspaceSnapshot {
        threads,
        pinned_repos: pinned_repos.into_iter().map(str::to_owned).collect(),
        harnesses: Vec::new(),
        bots,
        subscriptions: Vec::new(),
    };
    let workspace = Workspace::from_snapshot(snapshot);
    EnvState {
        id: env_id(name),
        endpoint: Endpoint::Unix(
            SocketPath::new(PathBuf::from("/tmp/viz-tree-test.sock")).expect("socket path"),
        ),
        local,
        status: ConnectionStatus::Connecting,
        workspace_rev: workspace.workspace_rev(),
        workspace,
        canonical_environment: None,
    }
}

fn fleet(local: EnvState, studio: Option<EnvState>) -> FleetState {
    let default_env = local.id.clone();
    let mut envs = vec![local];
    if let Some(studio) = studio {
        envs.push(studio);
    }
    FleetState {
        envs,
        default_env,
        fleet_rev: 1,
    }
}

fn collect_keys(nodes: &[viz_app::tree::ThreadNode], out: &mut Vec<ThreadKey>) {
    for node in nodes {
        out.push(node.key.clone());
        collect_keys(&node.children, out);
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies grouping, pinned order, bots, nesting, and cross-env badges"
)]
fn tree_groups_envs_pins_repos_nests_subagents_and_marks_cross_env_children() {
    let local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(1, "Active resolver", "/work/app")
                .status(ThreadStatus::WaitingQuestion)
                .build(),
            ThreadSpec::new(2, "Extract parser", "/work/app")
                .parent("local", 1)
                .build(),
            ThreadSpec::new(3, "Write parser tests", "/work/app")
                .parent("local", 2)
                .build(),
            ThreadSpec::new(5, "Fix flaky test", "/work/other")
                .status(ThreadStatus::Working)
                .build(),
            ThreadSpec::new(7, "Maya", "/state/bots/maya")
                .bot("maya")
                .unread(true)
                .build(),
        ],
        vec!["/work/app", "/work/empty-pinned"],
        vec![BotInfo {
            handle: "maya".into(),
            name: "Maya".into(),
            home_thread: thread_id(7),
            avatar: None,
            discord_connected: true,
        }],
    );
    let studio = make_env(
        "studio",
        false,
        vec![
            ThreadSpec::new(4, "Peer review", "/srv/studio/infra")
                .parent("local", 1)
                .build(),
            ThreadSpec::new(9, "Studio deploy", "/srv/studio/infra").build(),
        ],
        vec!["/srv/studio/infra"],
        Vec::new(),
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, Some(studio)));
    assert_eq!(
        tree.envs
            .iter()
            .map(|env| env.id.as_str())
            .collect::<Vec<_>>(),
        vec!["local", "studio"]
    );
    assert!(tree.envs[0].local);
    assert!(!tree.envs[1].local);

    let local_env = tree.env(&EnvId::local()).expect("local env");
    assert_eq!(local_env.bots.len(), 1);
    let bot = &local_env.bots[0];
    assert_eq!(bot.info.handle, "maya");
    assert_eq!(bot.home, ThreadKey::new(EnvId::local(), thread_id(7)));
    assert_eq!(bot.status, ThreadStatus::Idle);
    assert!(bot.unread);
    assert_eq!(bot.attention.unread, 1);
    let repo_names: Vec<&str> = local_env
        .repos
        .iter()
        .map(|repo| repo.repo.as_str())
        .collect();
    assert_eq!(
        repo_names,
        vec!["/work/app", "/work/empty-pinned", "/work/other"]
    );
    assert!(local_env.repos[0].pinned);
    assert_eq!(local_env.repos[0].label, "app");
    assert!(local_env.repos[1].pinned);
    assert_eq!(local_env.repos[1].threads.len(), 0);
    assert!(!local_env.repos[2].pinned);
    assert_eq!(local_env.repos[2].label, "other");
    assert!(local_env.repos[0].color_index < 9);

    let active = &local_env.repos[0].threads[0];
    assert_eq!(active.key, ThreadKey::new(EnvId::local(), thread_id(1)));
    assert_eq!(active.children.len(), 2);
    let child = active
        .children
        .iter()
        .find(|node| node.key.id == thread_id(2))
        .expect("local child");
    assert!(child.cross_env.is_none());
    let grandchild = &child.children[0];
    assert_eq!(grandchild.key.id, thread_id(3));
    let peer = active
        .children
        .iter()
        .find(|node| node.key.id == thread_id(4))
        .expect("cross-env child");
    assert_eq!(peer.key.env.as_str(), "studio");
    assert_eq!(peer.cross_env, Some(env_id("studio")));
    assert_eq!(peer.badge().as_deref(), Some("@studio"));
    assert!(tree.find_thread(&peer.key).is_some());
    assert!(tree.find_thread(&grandchild.key).is_some());

    let studio_env = tree.env(&env_id("studio")).expect("studio env");
    let studio_roots: Vec<ThreadKey> = studio_env
        .repos
        .iter()
        .flat_map(|repo| repo.threads.iter().map(|node| node.key.clone()))
        .collect();
    assert_eq!(
        studio_roots,
        vec![ThreadKey::new(env_id("studio"), thread_id(9))]
    );
}

#[test]
fn cycles_self_parents_and_missing_parents_never_recurse_or_drop_threads() {
    let specs = vec![
        ThreadSpec::new(1, "Cycle A", "/r/cycle").parent("local", 2),
        ThreadSpec::new(2, "Cycle B", "/r/cycle").parent("local", 1),
        ThreadSpec::new(3, "Self parent", "/r/self").parent("local", 3),
        ThreadSpec::new(4, "Missing parent", "/r/orphan").parent("local", 99),
        ThreadSpec::new(5, "Unparseable parent", "/r/orphan").parent("bad env name", 1),
        ThreadSpec::new(6, "Cross-env orphan", "/r/orphan").parent("studio", 50),
    ];
    let expected: BTreeSet<ThreadKey> = specs
        .iter()
        .map(|spec| ThreadKey::new(EnvId::local(), thread_id(spec.number)))
        .collect();
    let local = make_env(
        "local",
        true,
        specs.into_iter().map(|spec| spec.build()).collect(),
        vec![],
        vec![],
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let mut found = Vec::new();
    for env in &tree.envs {
        for repo in &env.repos {
            collect_keys(&repo.threads, &mut found);
        }
    }
    assert_eq!(
        found.len(),
        expected.len(),
        "each thread appears exactly once"
    );
    let unique: BTreeSet<ThreadKey> = found.into_iter().collect();
    assert_eq!(unique, expected);
    for key in &expected {
        let node = tree.find_thread(key).expect("thread reachable");
        assert!(node.children.len() <= 1);
    }
    // A cycle broken deterministically leaves one member as root with the
    // other nested beneath it.
    let cycle_a = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(1)))
        .expect("A");
    let cycle_b = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(2)))
        .expect("B");
    assert!(
        cycle_a
            .children
            .iter()
            .any(|child| child.key.id == thread_id(2))
            || cycle_b
                .children
                .iter()
                .any(|child| child.key.id == thread_id(1))
    );
    let orphan = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(6)))
        .expect("cross-env orphan root");
    assert!(orphan.cross_env.is_none());
}

#[test]
fn attention_rollups_sum_waiting_error_working_and_unread_through_every_level() {
    let specs = vec![
        ThreadSpec::new(1, "Root", "/r/app")
            .status(ThreadStatus::WaitingQuestion)
            .unread(true),
        ThreadSpec::new(2, "Child error", "/r/app")
            .parent("local", 1)
            .status(ThreadStatus::Error),
        ThreadSpec::new(3, "Grandchild working", "/r/app")
            .parent("local", 2)
            .status(ThreadStatus::Working)
            .unread(true),
    ];
    let local = make_env(
        "local",
        true,
        specs.into_iter().map(|spec| spec.build()).collect(),
        vec!["/r/app"],
        vec![BotInfo {
            handle: "maya".into(),
            name: "Maya".into(),
            home_thread: thread_id(14),
            avatar: None,
            discord_connected: true,
        }],
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let env = &tree.envs[0];
    let repo = &env.repos[0];
    let root = &repo.threads[0];
    let child = &root.children[0];
    let grandchild = &child.children[0];
    assert_eq!(
        grandchild.attention,
        AttentionRollup {
            waiting_question: 0,
            error: 0,
            working: 1,
            unread: 1,
        }
    );
    assert_eq!(
        child.attention,
        AttentionRollup {
            waiting_question: 0,
            error: 1,
            working: 1,
            unread: 1,
        }
    );
    assert_eq!(
        root.attention,
        AttentionRollup {
            waiting_question: 1,
            error: 1,
            working: 1,
            unread: 2,
        }
    );
    assert_eq!(repo.attention, root.attention);
    assert_eq!(env.attention, root.attention);
    assert_eq!(tree.attention(), root.attention);
    assert!(env.attention.needs_attention());
}

#[test]
fn archived_and_query_filters_keep_ancestors_without_losing_threads() {
    let specs = vec![
        ThreadSpec::new(1, "Active resolver", "/r/app").build(),
        ThreadSpec::new(2, "Extract parser", "/r/app")
            .parent("local", 1)
            .build(),
        ThreadSpec::new(3, "Old experiment", "/r/old")
            .archived(true)
            .build(),
        ThreadSpec::new(4, "Other work", "/r/other").build(),
    ];
    let local = make_env(
        "local",
        true,
        specs,
        vec!["/r/app", "/r/pinned-empty"],
        Vec::new(),
    );
    let fleet = fleet(local, None);
    let default_tree = WorkspaceTree::from_fleet(&fleet);
    assert!(
        default_tree
            .find_thread(&ThreadKey::new(EnvId::local(), thread_id(3)))
            .is_none(),
        "archived hidden by default"
    );
    assert_eq!(default_tree.envs[0].repos.len(), 3);

    let all = WorkspaceTree::filtered(&fleet, &TreeFilter::with_archived(true));
    assert!(
        all.find_thread(&ThreadKey::new(EnvId::local(), thread_id(3)))
            .is_some(),
        "archived visible when requested"
    );

    let filtered = WorkspaceTree::filtered(&fleet, &TreeFilter::with_query("parser"));
    let env = &filtered.envs[0];
    let roots: Vec<&str> = env
        .repos
        .iter()
        .flat_map(|repo| repo.threads.iter())
        .map(|thread| thread.summary.title.as_str())
        .collect();
    assert_eq!(roots, vec!["Active resolver"]);
    assert_eq!(roots.len(), 1);
    let active = filtered
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(1)))
        .expect("matching descendant keeps ancestor");
    assert_eq!(active.children.len(), 1);
    assert_eq!(active.children[0].summary.title, "Extract parser");
    assert_eq!(env.repos.len(), 1);
    assert_eq!(env.repos[0].repo, "/r/app");
}

#[test]
fn fixture_tree_contains_bots_pinned_repos_and_cross_env_child() {
    let fixture = fixture::Fixture::new();
    let tree = fixture.tree();
    let local = tree.env(&fixture.local_env).expect("local env");
    assert_eq!(local.bots.len(), 1);
    assert_eq!(local.bots[0].info.handle, "maya");
    assert!(local.repos[0].pinned);
    assert_eq!(local.repos[0].repo, "/home/viz/work/viz");
    assert!(local.repos[1].pinned);
    assert_eq!(local.repos[1].threads.len(), 0);
    let active = tree
        .find_thread(&fixture.active_key)
        .expect("active thread");
    assert!(
        active
            .children
            .iter()
            .any(|child| child.badge().as_deref() == Some("@studio"))
    );
    let studio = tree.env(&fixture.studio_env).expect("studio env");
    assert!(!studio.local);
    assert_eq!(studio.repos[0].repo, "/srv/studio/infra");
}

#[test]
fn hello_environment_resolves_to_local_fleet_key_for_parent_and_cross_env_children() {
    let mut local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(1, "Parent", "/r/app").build(),
            ThreadSpec::new(2, "Local child", "/r/app")
                .parent("workstation", 1)
                .build(),
        ],
        vec![],
        vec![],
    );
    local.status = ConnectionStatus::Connected {
        hello: Hello {
            protocol_version: PROTOCOL_VERSION,
            environment: "workstation".into(),
            version: "0.1.0".into(),
            server_instance_id: "local-instance".into(),
        },
    };
    let studio = make_env(
        "studio",
        false,
        vec![
            ThreadSpec::new(3, "Remote child", "/srv/studio")
                .parent("workstation", 1)
                .build(),
        ],
        vec![],
        vec![],
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, Some(studio)));
    let parent = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(1)))
        .expect("parent");
    assert_eq!(parent.children.len(), 2);
    let local_child = parent
        .children
        .iter()
        .find(|child| child.key.id == thread_id(2))
        .expect("local child");
    assert!(local_child.cross_env.is_none());
    let remote = parent
        .children
        .iter()
        .find(|child| child.key.id == thread_id(3))
        .expect("remote child");
    assert_eq!(remote.cross_env, Some(env_id("studio")));
    assert_eq!(remote.badge().as_deref(), Some("@studio"));
    let studio_env = tree.env(&env_id("studio")).expect("studio env");
    assert_eq!(
        studio_env.repos.len(),
        0,
        "remote child nests under parent only"
    );
    assert!(
        tree.find_thread(&ThreadKey::new(env_id("studio"), thread_id(3)))
            .is_some()
    );
}

#[test]
fn bot_children_nest_and_roll_attention_up_to_bot_node() {
    let local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(7, "Maya", "/state/bots/maya")
                .bot("maya")
                .unread(true)
                .build(),
            ThreadSpec::new(8, "Bot child", "/r/app")
                .parent("local", 7)
                .status(ThreadStatus::Error)
                .build(),
            ThreadSpec::new(9, "Bot grandchild", "/r/app")
                .parent("local", 8)
                .status(ThreadStatus::Working)
                .unread(true)
                .build(),
        ],
        vec![],
        vec![BotInfo {
            handle: "maya".into(),
            name: "Maya".into(),
            home_thread: thread_id(7),
            avatar: None,
            discord_connected: true,
        }],
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let env = &tree.envs[0];
    assert_eq!(env.bots.len(), 1);
    let bot = &env.bots[0];
    assert_eq!(bot.children.len(), 1);
    let child = &bot.children[0];
    assert_eq!(child.key.id, thread_id(8));
    assert_eq!(child.children.len(), 1);
    assert_eq!(child.children[0].key.id, thread_id(9));
    assert_eq!(
        bot.attention,
        AttentionRollup {
            waiting_question: 0,
            error: 1,
            working: 1,
            unread: 2,
        }
    );
    assert_eq!(env.attention, bot.attention);
    assert_eq!(env.repos.len(), 0);
    assert!(
        tree.find_thread(&ThreadKey::new(EnvId::local(), thread_id(9)))
            .is_some()
    );
}

#[test]
fn archived_bot_home_hides_bot_node_and_promotes_children_cleanly() {
    let local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(10, "Old bot", "/state/bots/old")
                .bot("old")
                .archived(true)
                .build(),
            ThreadSpec::new(11, "Orphaned bot child", "/r/app")
                .parent("local", 10)
                .status(ThreadStatus::Working)
                .build(),
        ],
        vec![],
        vec![BotInfo {
            handle: "old".into(),
            name: "Old".into(),
            home_thread: thread_id(10),
            avatar: None,
            discord_connected: false,
        }],
    );
    let fleet = fleet(local, None);
    let hidden = WorkspaceTree::from_fleet(&fleet);
    assert_eq!(hidden.envs[0].bots.len(), 0);
    let roots: Vec<ThreadKey> = hidden.envs[0]
        .repos
        .iter()
        .flat_map(|repo| repo.threads.iter().map(|node| node.key.clone()))
        .collect();
    assert_eq!(roots, vec![ThreadKey::new(EnvId::local(), thread_id(11))]);
    assert!(
        hidden
            .find_thread(&ThreadKey::new(EnvId::local(), thread_id(11)))
            .is_some()
    );
    assert_eq!(hidden.envs[0].attention.working, 1);

    let shown = WorkspaceTree::filtered(&fleet, &TreeFilter::with_archived(true));
    assert_eq!(shown.envs[0].bots.len(), 1);
    let bot = &shown.envs[0].bots[0];
    assert_eq!(bot.children.len(), 1);
    assert_eq!(bot.children[0].key.id, thread_id(11));
    assert_eq!(bot.attention.working, 1);
    assert_eq!(shown.envs[0].repos.len(), 0);
}

#[test]
fn deep_parent_chain_builds_and_searches_without_recursion() {
    let depth = 2_500_u64;
    let specs: Vec<ThreadSummary> = (1..=depth)
        .map(|number| {
            let mut spec = ThreadSpec::new(number, "Deep", "/r/deep");
            if number > 1 {
                spec = spec.parent("local", number - 1);
            }
            if number == depth {
                spec = spec.status(ThreadStatus::Working);
            }
            spec.build()
        })
        .collect();
    let local = make_env("local", true, specs, vec![], vec![]);
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let leaf_key = ThreadKey::new(EnvId::local(), thread_id(depth));
    assert!(tree.find_thread(&leaf_key).is_some());
    let mut stack = vec![&tree.envs[0].repos[0].threads[0]];
    let mut found = 0_usize;
    while let Some(node) = stack.pop() {
        found += 1;
        stack.extend(node.children.iter());
    }
    assert_eq!(found, usize::try_from(depth).expect("depth fits usize"));
    assert_eq!(tree.envs[0].attention.working, 1);
}

#[test]
fn find_thread_includes_bot_home_and_summary_status_matches_node() {
    let fixture = fixture::Fixture::new();
    let tree = fixture.tree();
    let local = tree.env(&fixture.local_env).expect("local");
    let bot = &local.bots[0];
    let home = tree.find_thread(&bot.home).expect("bot home node");
    assert_eq!(home.key, bot.home);
    assert_eq!(home.status, bot.status);
    assert_eq!(home.summary.status, bot.status);
    assert_eq!(home.children.len(), bot.children.len());

    let mut fleet = fixture.fleet.clone();
    let key = fixture.active_key.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut loaded = env
        .workspace
        .thread_summary(&key.id)
        .expect("summary")
        .clone();
    loaded.status = ThreadStatus::Error;
    let baseline = ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(ThreadDetail {
            summary: loaded,
            available_options: Vec::new(),
            commands: Vec::new(),
            pending_question: None,
            running_turn: None,
            presence: HarnessPresence::Ready,
        }),
        entries: Vec::new(),
        turns: Vec::new(),
        overlay: None,
        has_more: false,
    };
    env.workspace
        .insert_view(key.id.clone(), ThreadView::from_baseline(baseline));
    let tree = WorkspaceTree::from_fleet(&fleet);
    let node = tree.find_thread(&key).expect("loaded thread node");
    assert_eq!(node.status, ThreadStatus::Error);
    assert_eq!(node.summary.status, ThreadStatus::Error);
}

#[test]
fn unconfigured_bot_home_with_matching_child_survives_query_filter() {
    let local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(20, "Maya", "/state/bots/maya")
                .bot("maya")
                .build(),
            ThreadSpec::new(21, "Investigate latency", "/r/app")
                .parent("local", 20)
                .build(),
        ],
        vec![],
        vec![],
    );
    let tree = WorkspaceTree::filtered(&fleet(local, None), &TreeFilter::with_query("latency"));
    let env = &tree.envs[0];
    assert_eq!(env.bots.len(), 1);
    let bot = &env.bots[0];
    assert_eq!(bot.info.handle, "maya");
    assert_eq!(bot.children.len(), 1);
    assert_eq!(bot.children[0].summary.title, "Investigate latency");
    assert!(
        tree.find_thread(&ThreadKey::new(EnvId::local(), thread_id(21)))
            .is_some()
    );
}

#[test]
fn reconnecting_env_retains_canonical_hello_environment_for_parent_resolution() {
    let mut local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(30, "Parent", "/r/app").build(),
            ThreadSpec::new(31, "Child", "/r/app")
                .parent("workstation", 30)
                .build(),
        ],
        vec![],
        vec![],
    );
    local.status = ConnectionStatus::Reconnecting {
        error: "daemon restarting".into(),
        retry_in: None,
    };
    local.canonical_environment = Some("workstation".into());
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let parent = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(30)))
        .expect("parent");
    assert_eq!(parent.children.len(), 1);
    assert_eq!(parent.children[0].key.id, thread_id(31));
}

#[test]
fn steering_stays_distinct_and_counts_as_working_attention() {
    let local = make_env(
        "local",
        true,
        vec![
            ThreadSpec::new(32, "Working", "/r/app")
                .status(ThreadStatus::Working)
                .build(),
            ThreadSpec::new(33, "Steering", "/r/app")
                .status(ThreadStatus::Steering)
                .build(),
        ],
        vec![],
        vec![],
    );
    let tree = WorkspaceTree::from_fleet(&fleet(local, None));
    let steering = tree
        .find_thread(&ThreadKey::new(EnvId::local(), thread_id(33)))
        .expect("steering thread");
    assert_eq!(steering.status, ThreadStatus::Steering);
    assert_eq!(steering.attention.working, 1);
    assert_eq!(tree.envs[0].attention.working, 2);
}

proptest! {
    #[test]
    fn arbitrary_parent_graphs_keep_every_thread_exactly_once(
        parents in prop::collection::vec(prop::option::of(0_u64..8), 1..=8),
    ) {
        let count = parents.len();
        let specs: Vec<ThreadSpec> = parents
            .iter()
            .enumerate()
            .map(|(index, parent)| {
                let number = u64::try_from(index + 1).expect("small thread id");
                let mut spec = ThreadSpec::new(number, "Thread", "/r/graph");
                if let Some(target) = parent {
                    spec = spec.parent("local", target + 1);
                }
                spec
            })
            .collect();
        let expected: BTreeSet<ThreadKey> = (1..=count)
            .map(|index| {
                ThreadKey::new(
                    EnvId::local(),
                    thread_id(u64::try_from(index).expect("small thread id")),
                )
            })
            .collect();
        let local = make_env(
            "local",
            true,
            specs.into_iter().map(|spec| spec.build()).collect(),
            vec![],
            vec![],
        );
        let tree = WorkspaceTree::from_fleet(&fleet(local, None));
        let mut found = Vec::new();
        for env in &tree.envs {
            for repo in &env.repos {
                collect_keys(&repo.threads, &mut found);
            }
        }
        prop_assert_eq!(found.len(), expected.len());
        let unique: BTreeSet<ThreadKey> = found.into_iter().collect();
        prop_assert_eq!(unique, expected);
    }
}
