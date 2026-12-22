//! Context panel projection tests: plan progress, subagents, usage/cost,
//! session presence, and read-only bot status with next timer.
#![expect(
    clippy::too_many_lines,
    reason = "fixture-based projection tests stay linear and readable"
)]

use std::path::PathBuf;

use viz_app::{
    EnvState, FleetState, ThreadContext, ThreadKey, fixture,
    protocol::{
        BotInfo, DeltaKind, Entry, EntryData, EntryId, HarnessPresence, Hello, PROTOCOL_VERSION,
        Prompt, StreamOverlay, SubscriptionId, ThreadBaseline, ThreadDetail, ThreadId, ThreadRef,
        ThreadSettings, ThreadStatus, ThreadSummary, Timer, TimerId, TurnId, TurnOrigin,
        TurnOutcome, TurnStatus, TurnSummary, Usage, WorkspaceSnapshot,
    },
};
use viz_client::{ConnectionStatus, Endpoint, SocketPath, ThreadView, Workspace};

fn parsed_thread(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}")).expect("valid thread id")
}

fn fixture_key(env: &viz_app::EnvId, number: u64) -> ThreadKey {
    ThreadKey::new(env.clone(), parsed_thread(number))
}

#[test]
fn active_thread_context_reports_plan_subagents_usage_and_session() {
    let fixture = fixture::Fixture::new();
    let context = fixture.context().expect("active context");
    assert_eq!(context.key, fixture.active_key);
    assert_eq!(context.plan_total(), 3);
    assert_eq!(context.plan_completed(), 1);
    assert_eq!(context.plan_in_progress(), 1);
    assert_eq!(context.plan_counts(), (1, 3));
    assert_eq!(context.plan[0].content, "Inspect the resolver");

    assert_eq!(context.subagents.len(), 2);
    let local_child = context
        .subagents
        .iter()
        .find(|child| child.key.env == fixture.local_env)
        .expect("local child");
    assert_eq!(local_child.key.id, parsed_thread(2));
    assert_eq!(local_child.title, "Extract parser state machine");
    assert_eq!(local_child.status, ThreadStatus::Idle);
    assert!(local_child.env_badge.is_none());
    let studio_child = context
        .subagents
        .iter()
        .find(|child| child.key.env == fixture.studio_env)
        .expect("cross-env child");
    assert_eq!(studio_child.env_badge.as_deref(), Some("@studio"));
    assert_eq!(studio_child.status, ThreadStatus::Working);

    let usage = context.usage.expect("usage from completed turn");
    assert_eq!(usage.context_used, Some(96_000));
    assert_eq!(usage.context_size, Some(200_000));
    let ratio = usage.context_ratio.expect("ratio");
    assert!((ratio - 0.48).abs() < f32::EPSILON);
    assert_eq!(usage.input_tokens, Some(12_000));
    assert_eq!(usage.output_tokens, Some(2_400));
    assert_eq!(usage.cached_read_tokens, Some(48_000));
    assert_eq!(usage.cost_usd, Some(0.42));

    let session = &context.session;
    assert_eq!(session.harness.as_deref(), Some("claude"));
    let info = session.harness_info.as_ref().expect("harness info");
    assert_eq!(info.id, "claude");
    assert_eq!(
        info.probe_state,
        session.probe_state.clone().expect("probe")
    );
    assert!(matches!(
        session.probe_state,
        Some(viz_app::protocol::HarnessProbeState::Ready)
    ));
    assert!(session.model_thinking.contains_key("claude-opus-4"));
    assert_eq!(session.presence, HarnessPresence::Ready);
    assert_ne!(session.available_options.len(), 0);
    assert_eq!(session.settings.model.as_deref(), Some("claude-opus-4"));
    assert_eq!(session.settings.thinking.as_deref(), Some("high"));
    assert!(
        session
            .worktree
            .as_deref()
            .is_some_and(|path| path.ends_with("refactor-session-resolver"))
    );
    assert!(context.bot.is_none());
}

#[test]
fn fixture_presence_variants_and_subagent_links_are_projected() {
    let fixture = fixture::Fixture::new();
    let codex_key = fixture_key(&fixture.local_env, 5);
    let codex = ThreadContext::project(&fixture.fleet, &codex_key, &[]).expect("codex context");
    assert_eq!(codex.session.presence, HarnessPresence::Opening);
    assert_eq!(codex.session.harness.as_deref(), Some("codex"));
    assert_eq!(codex.subagents.len(), 0);
    assert!(codex.usage.is_none());

    let idle_key = fixture_key(&fixture.local_env, 6);
    let idle = ThreadContext::project(&fixture.fleet, &idle_key, &[]).expect("idle context");
    assert_eq!(idle.session.presence, HarnessPresence::Closed);
}

#[test]
fn bot_context_reports_read_only_status_and_earliest_timer() {
    let fixture = fixture::Fixture::new();
    let bot_key = fixture_key(&fixture.local_env, 7);
    let context =
        ThreadContext::project(&fixture.fleet, &bot_key, &fixture.timers).expect("bot context");
    let bot = context.bot.expect("bot context for bot home thread");
    assert_eq!(bot.handle, "maya");
    assert_eq!(bot.name, "Maya");
    assert!(bot.discord_connected);
    assert_eq!(bot.home_thread, bot_key);
    assert_eq!(bot.home_folder, "/home/viz/.local/state/viz/bots/maya");
    let timer = bot.next_timer.expect("earliest timer");
    assert_eq!(
        timer.id.as_str(),
        "tmr_01900000-0000-7000-8000-000000000001"
    );
    assert_eq!(timer.prompt, "Check the deployment");
    assert!(timer.recurrence.is_none());

    let without_timers =
        ThreadContext::project(&fixture.fleet, &bot_key, &[]).expect("bot context without timers");
    assert!(without_timers.bot.expect("bot").next_timer.is_none());

    let non_bot_key = fixture.active_key.clone();
    let non_bot = ThreadContext::project(&fixture.fleet, &non_bot_key, &fixture.timers)
        .expect("active context");
    assert!(non_bot.bot.is_none());
}

#[test]
fn missing_thread_projects_none() {
    let fixture = fixture::Fixture::new();
    let missing = ThreadKey::new(fixture.local_env.clone(), parsed_thread(999));
    assert!(ThreadContext::project(&fixture.fleet, &missing, &[]).is_none());
    let missing_env = ThreadKey::new(
        viz_app::EnvId::parse("nowhere").expect("env"),
        parsed_thread(1),
    );
    assert!(ThreadContext::project(&fixture.fleet, &missing_env, &[]).is_none());
}

#[test]
fn usage_uses_latest_cumulative_cost_and_preserves_latest_context_window() {
    let thread_id = parsed_thread(1);
    let summary = ThreadSummary {
        id: thread_id.clone(),
        title: "Usage thread".into(),
        repo: "/r/app".into(),
        cwd: "/r/app".into(),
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
    let turn_summary = |seq: i64, usage: Option<Usage>| TurnSummary {
        id: TurnId::new(),
        thread_id: thread_id.clone(),
        seq,
        status: TurnStatus::Completed,
        prompt: Prompt {
            text: format!("turn {seq}"),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: None,
        usage,
        created_at: seq,
        ended_at: Some(seq),
    };
    let turns = vec![
        turn_summary(
            1,
            Some(Usage {
                context_used: Some(10),
                context_size: Some(100),
                input_tokens: Some(1),
                output_tokens: Some(2),
                cached_read_tokens: Some(3),
                cost_usd: Some(0.25),
            }),
        ),
        turn_summary(
            2,
            Some(Usage {
                context_used: Some(50),
                context_size: Some(100),
                input_tokens: Some(4),
                output_tokens: Some(5),
                cached_read_tokens: Some(6),
                cost_usd: Some(0.75),
            }),
        ),
        turn_summary(
            3,
            Some(Usage {
                context_used: None,
                context_size: None,
                input_tokens: Some(7),
                output_tokens: Some(8),
                cached_read_tokens: Some(9),
                cost_usd: None,
            }),
        ),
    ];
    let snapshot = WorkspaceSnapshot {
        threads: vec![summary.clone()],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    };
    let mut workspace = Workspace::from_snapshot(snapshot);
    let detail = ThreadDetail {
        summary,
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Ready,
    };
    let view = ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries: Vec::new(),
        turns,
        overlay: None,
        has_more: false,
    });
    workspace.insert_view(thread_id.clone(), view);
    let env = EnvState {
        id: viz_app::EnvId::local(),
        endpoint: Endpoint::Unix(
            SocketPath::new(PathBuf::from("/tmp/viz-context-test.sock")).expect("socket"),
        ),
        local: true,
        status: ConnectionStatus::Connecting,
        workspace_rev: workspace.workspace_rev(),
        workspace,
        canonical_environment: None,
    };
    let fleet = FleetState::new(vec![env], viz_app::EnvId::local());
    let key = ThreadKey::new(viz_app::EnvId::local(), thread_id);
    let context = ThreadContext::project(&fleet, &key, &[]).expect("context");
    let usage = context.usage.expect("usage");
    assert_eq!(usage.context_used, Some(50));
    assert_eq!(usage.context_size, Some(100));
    assert_eq!(usage.context_ratio, Some(0.5));
    assert_eq!(usage.input_tokens, Some(7));
    assert_eq!(usage.output_tokens, Some(8));
    assert_eq!(usage.cached_read_tokens, Some(9));
    assert_eq!(usage.cost_usd, Some(0.75));
    assert_eq!(usage.context_used, Some(50));
    assert_eq!(usage.context_size, Some(100));
    assert_eq!(usage.context_ratio, Some(0.5));
}

#[test]
fn hello_environment_resolves_to_local_fleet_key_for_subagent_dedup() {
    let active_id = parsed_thread(1);
    let local_child_id = parsed_thread(2);
    let studio_child_id = parsed_thread(3);
    let parent_ref = ThreadRef {
        env: "workstation".into(),
        thread_id: active_id.clone(),
    };
    let summary = |id: ThreadId, title: &str, repo: &str, status: ThreadStatus| ThreadSummary {
        id,
        title: title.into(),
        repo: repo.into(),
        cwd: repo.into(),
        worktree: None,
        harness: Some("claude".into()),
        settings: ThreadSettings::default(),
        parent: None,
        bot: None,
        archived: false,
        unread: false,
        status,
        updated_at: 1,
    };
    let active_summary = summary(active_id.clone(), "Active", "/r/app", ThreadStatus::Idle);
    let mut local_child = summary(
        local_child_id.clone(),
        "Live local child",
        "/r/app",
        ThreadStatus::Working,
    );
    local_child.parent = Some(parent_ref.clone());
    let snapshot = WorkspaceSnapshot {
        threads: vec![active_summary.clone(), local_child],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    };
    let mut workspace = Workspace::from_snapshot(snapshot);
    let detail = ThreadDetail {
        summary: active_summary,
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Closed,
    };
    let view = ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries: vec![Entry {
            seq: 1,
            id: EntryId::new(),
            thread_id: active_id.clone(),
            turn_id: None,
            data: EntryData::TaskResult {
                child: ThreadRef {
                    env: "workstation".into(),
                    thread_id: local_child_id.clone(),
                },
                title: "Task title".into(),
                status: TurnOutcome::Failed,
                summary: "task summary".into(),
            },
            created_at: 1,
        }],
        turns: Vec::new(),
        overlay: None,
        has_more: false,
    });
    workspace.insert_view(active_id.clone(), view);
    let local_env = EnvState {
        id: viz_app::EnvId::local(),
        endpoint: Endpoint::Unix(
            SocketPath::new(PathBuf::from("/tmp/viz-context-test.sock")).expect("socket"),
        ),
        local: true,
        status: ConnectionStatus::Connected {
            hello: Hello {
                protocol_version: PROTOCOL_VERSION,
                environment: "workstation".into(),
                version: "0.1.0".into(),
                server_instance_id: "local-instance".into(),
            },
        },
        workspace_rev: workspace.workspace_rev(),
        workspace,
        canonical_environment: None,
    };
    let studio_child_id_for_summary = studio_child_id.clone();
    let mut studio_child = summary(
        studio_child_id,
        "Remote child",
        "/srv/studio",
        ThreadStatus::Idle,
    );
    studio_child.parent = Some(parent_ref);
    let studio_workspace = Workspace::from_snapshot(WorkspaceSnapshot {
        threads: vec![studio_child],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    });
    let studio_env = EnvState {
        id: viz_app::EnvId::parse("studio").expect("studio"),
        endpoint: Endpoint::Unix(
            SocketPath::new(PathBuf::from("/tmp/viz-context-studio.sock")).expect("socket"),
        ),
        local: false,
        status: ConnectionStatus::Connected {
            hello: Hello {
                protocol_version: PROTOCOL_VERSION,
                environment: "studio".into(),
                version: "0.1.0".into(),
                server_instance_id: "studio-instance".into(),
            },
        },
        workspace_rev: studio_workspace.workspace_rev(),
        workspace: studio_workspace,
        canonical_environment: None,
    };
    let fleet = FleetState::new(vec![local_env, studio_env], viz_app::EnvId::local());
    let key = ThreadKey::new(viz_app::EnvId::local(), active_id);
    let context = ThreadContext::project(&fleet, &key, &[]).expect("context");
    assert_eq!(context.subagents.len(), 2);
    let local = context
        .subagents
        .iter()
        .find(|child| child.key.id == local_child_id)
        .expect("local child");
    assert_eq!(local.title, "Live local child");
    assert_eq!(local.status, ThreadStatus::Working);
    assert!(local.env_badge.is_none());
    let studio = context
        .subagents
        .iter()
        .find(|child| child.key.id == studio_child_id_for_summary)
        .expect("studio child");
    assert_eq!(studio.env_badge.as_deref(), Some("@studio"));
    assert_eq!(studio.title, "Remote child");
}

#[test]
fn streaming_overlay_does_not_add_fake_subagents_or_queue_sections() {
    let thread_id = parsed_thread(1);
    let summary = ThreadSummary {
        id: thread_id.clone(),
        title: "Bot home".into(),
        repo: "/r/bot".into(),
        cwd: "/r/bot".into(),
        worktree: None,
        harness: None,
        settings: ThreadSettings::default(),
        parent: None,
        bot: Some("keeper".into()),
        archived: false,
        unread: false,
        status: ThreadStatus::Idle,
        updated_at: 1,
    };
    let bot_info = BotInfo {
        handle: "keeper".into(),
        name: "Keeper".into(),
        home_thread: thread_id.clone(),
        avatar: None,
        discord_connected: false,
    };
    let snapshot = WorkspaceSnapshot {
        threads: vec![summary.clone()],
        pinned_repos: Vec::new(),
        harnesses: Vec::new(),
        bots: vec![bot_info],
        subscriptions: Vec::new(),
    };
    let mut workspace = Workspace::from_snapshot(snapshot);
    let entry = Entry {
        seq: 1,
        id: EntryId::new(),
        thread_id: thread_id.clone(),
        turn_id: None,
        data: EntryData::TaskResult {
            child: ThreadRef {
                env: "studio".into(),
                thread_id: parsed_thread(42),
            },
            title: "Peer task".into(),
            status: TurnOutcome::Failed,
            summary: "peer failed".into(),
        },
        created_at: 1,
    };
    let detail = ThreadDetail {
        summary,
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Closed,
    };
    let view = ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries: vec![entry],
        turns: Vec::new(),
        overlay: Some(StreamOverlay {
            entry_id: EntryId::new(),
            kind: DeltaKind::Text,
            text: "streaming".into(),
        }),
        has_more: false,
    });
    workspace.insert_view(thread_id.clone(), view);
    let env = EnvState {
        id: viz_app::EnvId::local(),
        endpoint: Endpoint::Unix(
            SocketPath::new(PathBuf::from("/tmp/viz-context-test.sock")).expect("socket"),
        ),
        local: true,
        status: ConnectionStatus::Connecting,
        workspace_rev: workspace.workspace_rev(),
        workspace,
        canonical_environment: None,
    };
    let fleet = FleetState::new(vec![env], viz_app::EnvId::local());
    let key = ThreadKey::new(viz_app::EnvId::local(), thread_id);
    let timers = vec![Timer {
        id: TimerId::new(),
        bot: "keeper".into(),
        due_at: 5,
        recurrence: None,
        prompt: "wake".into(),
        reply_to: None,
    }];
    let context = ThreadContext::project(&fleet, &key, &timers).expect("context");
    assert_eq!(context.subagents.len(), 1);
    let child = &context.subagents[0];
    assert_eq!(child.env_badge.as_deref(), Some("@studio"));
    assert_eq!(child.status, ThreadStatus::Error);
    assert_eq!(child.title, "Peer task");
    let bot = context.bot.expect("bot");
    assert!(!bot.discord_connected);
    assert!(bot.next_timer.is_some());
}

#[test]
fn context_preserves_live_steering_status() {
    let fixture = fixture::Fixture::new();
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
        .status = ThreadStatus::Steering;
    env.workspace = Workspace::from_snapshot(snapshot);
    let context =
        ThreadContext::project(&fleet, &fixture.active_key, &[]).expect("steering context");
    assert_eq!(context.status, ThreadStatus::Steering);
}

#[test]
fn context_usage_clamps_ratio_and_never_mixes_turns() {
    let thread_id = parsed_thread(2);
    let summary = ThreadSummary {
        id: thread_id.clone(),
        title: "Clamp".into(),
        repo: "/r/app".into(),
        cwd: "/r/app".into(),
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
    let usage = |context_used, context_size| Usage {
        context_used,
        context_size,
        input_tokens: Some(1),
        output_tokens: Some(2),
        cached_read_tokens: Some(3),
        cost_usd: Some(0.25),
    };
    let turn = |seq, usage| TurnSummary {
        id: TurnId::new(),
        thread_id: thread_id.clone(),
        seq,
        status: TurnStatus::Completed,
        prompt: Prompt {
            text: format!("turn {seq}"),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: None,
        usage,
        created_at: seq,
        ended_at: Some(seq),
    };
    let build = |turns| {
        let snapshot = WorkspaceSnapshot {
            threads: vec![summary.clone()],
            pinned_repos: Vec::new(),
            harnesses: Vec::new(),
            bots: Vec::new(),
            subscriptions: Vec::new(),
        };
        let mut workspace = Workspace::from_snapshot(snapshot);
        let detail = ThreadDetail {
            summary: summary.clone(),
            available_options: Vec::new(),
            commands: Vec::new(),
            pending_question: None,
            running_turn: None,
            presence: HarnessPresence::Ready,
        };
        let view = ThreadView::from_baseline(ThreadBaseline {
            subscription_id: SubscriptionId::new(),
            revision: 1,
            detail: Box::new(detail),
            entries: Vec::new(),
            turns,
            overlay: None,
            has_more: false,
        });
        workspace.insert_view(thread_id.clone(), view);
        let env = EnvState {
            id: viz_app::EnvId::local(),
            endpoint: Endpoint::Unix(
                SocketPath::new(PathBuf::from("/tmp/viz-context-test.sock")).expect("socket"),
            ),
            local: true,
            status: ConnectionStatus::Connecting,
            workspace_rev: workspace.workspace_rev(),
            workspace,
            canonical_environment: None,
        };
        let fleet = FleetState::new(vec![env], viz_app::EnvId::local());
        let key = ThreadKey::new(viz_app::EnvId::local(), thread_id.clone());
        ThreadContext::project(&fleet, &key, &[])
            .expect("context")
            .usage
            .expect("usage")
    };

    let clamped = build(vec![turn(1, Some(usage(Some(1_500), Some(1_000))))]);
    assert_eq!(clamped.context_ratio, Some(1.0));

    let mismatched = build(vec![
        turn(1, Some(usage(Some(10), None))),
        turn(2, Some(usage(None, Some(100)))),
    ]);
    assert_eq!(mismatched.context_used, None);
    assert_eq!(mismatched.context_size, Some(100));
    assert_eq!(mismatched.context_ratio, None);
}
