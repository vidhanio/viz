//! Deterministic fixture builder tests for multi-env scenes, trees, contexts,
//! and timelines.
#![expect(
    clippy::too_many_lines,
    reason = "fixture coverage tests keep related assertions together"
)]

use viz_app::{
    ConnectionStatus, Fixture, ThreadContext, TimelineItem, WorkspaceTree, fixture,
    protocol::{
        DeltaKind, EntryData, HarnessPresence, HarnessProbeState, Question, ThreadStatus, ToolKind,
        UsageStatus, UsageWindowKind,
    },
};

#[test]
fn fixture_is_deterministic_and_projects_valid_tree_context_and_timeline() {
    let first = Fixture::new();
    let second = Fixture::new();
    assert_eq!(first.fleet.envs.len(), 2);
    assert_eq!(first.tree(), second.tree());
    assert_eq!(first.context(), second.context());
    assert_eq!(first.timeline(), second.timeline());
    assert_eq!(first.timers, second.timers);
    assert_eq!(
        format!("{:?}", fixture::fleet()),
        format!("{:?}", fixture::fleet())
    );
    assert_eq!(
        format!("{:?}", fixture::offline_fleet()),
        format!("{:?}", fixture::offline_fleet())
    );
    assert_eq!(
        fixture::local_workspace().workspace_rev(),
        fixture::local_workspace().workspace_rev()
    );
    assert_eq!(fixture::timers(), first.timers);

    let tree = first.tree();
    assert_eq!(tree.envs.len(), 2);
    assert!(tree.envs[0].local);
    assert!(!tree.envs[1].local);
    assert_eq!(tree.envs[0].bots.len(), 1);
    assert!(tree.envs[0].repos[0].pinned);
    assert!(
        tree.find_thread(&first.active_key)
            .is_some_and(|active| active.children.len() == 2)
    );

    let context = first.context().expect("active context");
    assert_eq!(context.plan_total(), 3);
    assert_eq!(context.subagents.len(), 2);
    assert!(context.usage.is_some());
    assert_eq!(context.session.presence, HarnessPresence::Ready);
    assert!(context.session.model_thinking.contains_key("claude-opus-4"));
    assert!(matches!(
        context.session.probe_state,
        Some(HarnessProbeState::Ready)
    ));

    let timeline = first.timeline();
    assert!(timeline.items.len() >= 3);
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::Plan(card) if card.total == 3 && card.completed == 1
    )));
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::Tool(tool) if tool.kind == ToolKind::Edit && !tool.diff.hunks.is_empty()
    )));
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::Tool(tool) if tool.kind == ToolKind::Bash
    )));
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::Subagent(link) if link.outcome_label() == "completed"
    )));
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::EntrylessTurn(turn) if turn.outcome_label() == "failed"
    )));
    assert!(timeline.iter_items().any(|item| matches!(
        item,
        TimelineItem::Text(text) if text.streaming
    )));
}

#[test]
fn fixture_active_view_and_workspaces_include_required_wire_details() {
    let fixture = Fixture::new();
    let view = fixture.active_view();
    let detail = view.detail();
    assert!(matches!(
        detail.pending_question,
        Some(Question::Form { ref fields, .. }) if fields.len() == 3
    ));
    assert_eq!(detail.presence, HarnessPresence::Ready);
    assert!(detail.running_turn.is_some());
    assert_ne!(detail.available_options.len(), 0);
    assert_ne!(detail.commands.len(), 0);
    assert!(
        view.overlay()
            .iter()
            .any(|(_, entry)| { entry.text(DeltaKind::Text).contains("wiring the actor") })
    );
    assert!(view.entries().iter().any(|entry| matches!(
        &entry.data,
        EntryData::Plan { entries } if entries.len() == 3
    )));
    assert!(view.entries().iter().any(|entry| matches!(
        &entry.data,
        EntryData::Tool(call) if call.diff.is_some()
    )));
    assert!(
        view.entries()
            .iter()
            .any(|entry| matches!(&entry.data, EntryData::TaskResult { .. }))
    );

    let local = fixture.fleet.env(&fixture.local_env).expect("local env");
    assert!(local.is_connected());
    let snapshot = local.workspace.snapshot().expect("local snapshot");
    assert!(snapshot.pinned_repos.len() >= 2);
    assert_eq!(snapshot.bots.len(), 1);
    assert!(snapshot.bots[0].discord_connected);
    let claude = snapshot
        .harnesses
        .iter()
        .find(|harness| harness.id == "claude")
        .expect("claude harness");
    assert!(matches!(claude.probe_state, HarnessProbeState::Ready));
    assert!(!claude.model_thinking.is_empty());
    assert!(
        snapshot
            .harnesses
            .iter()
            .any(|harness| harness.probe_state == HarnessProbeState::Probing)
    );
    let subscriptions = local.workspace.subscriptions();
    assert_ne!(subscriptions.len(), 0);
    let claude_usage = subscriptions
        .iter()
        .find(|usage| usage.provider == viz_app::protocol::SubscriptionProvider::Claude)
        .expect("claude usage");
    assert_eq!(claude_usage.status, UsageStatus::Available);
    assert_eq!(claude_usage.windows.len(), 2);
    assert_eq!(claude_usage.windows[0].kind, UsageWindowKind::Session);
    assert!(
        subscriptions
            .iter()
            .any(|usage| matches!(usage.status, UsageStatus::Stale { .. }))
    );

    let presences: Vec<HarnessPresence> = [1_u64, 2, 5, 6]
        .into_iter()
        .map(|number| {
            let key = viz_app::ThreadKey::new(
                fixture.local_env.clone(),
                viz_app::protocol::ThreadId::parse(&format!(
                    "thr_01900000-0000-7000-8000-{number:012}"
                ))
                .expect("thread id"),
            );
            ThreadContext::project(&fixture.fleet, &key, &[])
                .expect("context")
                .session
                .presence
        })
        .collect();
    assert!(presences.contains(&HarnessPresence::Ready));
    assert!(presences.contains(&HarnessPresence::Opening));
    assert!(presences.contains(&HarnessPresence::Closed));

    let studio = fixture.fleet.env(&fixture.studio_env).expect("studio env");
    assert!(studio.is_connected());
    let studio_snapshot = studio.workspace.snapshot().expect("studio snapshot");
    assert_eq!(studio_snapshot.threads.len(), 2);
    assert_eq!(fixture::studio_child_key(), fixture.studio_child_key);
    assert_eq!(fixture::studio_env(), fixture.studio_env);
    assert_eq!(fixture::active_key(), fixture.active_key);
    let _attachment = fixture::sample_attachment();
}

#[test]
fn offline_fixture_marks_studio_peer_reconnecting_while_local_stays_connected() {
    let fixture = Fixture::offline();
    let local = fixture.fleet.env(&fixture.local_env).expect("local env");
    assert!(matches!(local.status, ConnectionStatus::Connected { .. }));
    let studio = fixture.fleet.env(&fixture.studio_env).expect("studio env");
    assert!(matches!(
        studio.status,
        ConnectionStatus::Reconnecting { .. }
    ));
    assert!(!studio.is_connected());
    let tree = WorkspaceTree::from_fleet(&fixture.fleet);
    let studio_node = tree.env(&fixture.studio_env).expect("studio tree node");
    assert!(matches!(
        studio_node.status,
        ConnectionStatus::Reconnecting { .. }
    ));
    assert_eq!(fixture.context().expect("context").key, fixture.active_key);
    assert!(studio.workspace.snapshot().is_some());
    assert!(matches!(
        studio
            .workspace
            .thread_summary(
                &viz_app::protocol::ThreadId::parse("thr_01900000-0000-7000-8000-000000000004")
                    .expect("thread id")
            )
            .map(|summary| summary.status),
        Some(ThreadStatus::Working)
    ));
}

#[test]
fn fixture_snapshots_are_stable() {
    let fixture = Fixture::new();
    insta::assert_debug_snapshot!("fixture_tree", fixture.tree());
    insta::assert_debug_snapshot!("fixture_context", fixture.context().expect("context"));
    insta::assert_debug_snapshot!("fixture_timeline", fixture.timeline());
}
