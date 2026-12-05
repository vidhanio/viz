//! Headless preview scenes for rich timeline cards, dividers,
//! subagent groups, proposed plan cards, and error banners.

use viz_client::protocol::{
    Body, ChildThread, Compaction, CompactionStatus, EntryData, Plan, PlanContent, PlanEntry,
    PlanPriority, PlanStatus, RunStatus, ThreadId, ToolCallStatus,
};

use super::{
    data::{
        THREAD, agent_tool, list, preview_entry, preview_plan, preview_thread, preview_tool_entry,
        prompt,
    },
    fixtures::seed_workspace,
    timeline::{BASE_TS, run_end, timed_text},
};
use crate::app::Desktop;

/// Rich timeline cards & dividers: overlapping-avatar
/// `SubagentGroup` (local + remote + failed), auto-collapsed Markdown
/// `ProposedPlanCard` + priority checklist, expanded `Compaction` summary,
/// and `UsageLimit` / `General` inline error banners.
pub(super) fn cards(s: &mut Desktop) {
    seed_cards(s);
    s.finish_scene();
}

fn seed_cards(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    super::fixtures::clear_folds(m, THREAD);
    m.disclosure.tool_clock = BASE_TS + 50_000;

    let threads = list();
    let cache = m.cache_mut();
    cache.set_threads(threads);
    cache.workspace.set_children(cards_children());
    cache.open_thread_mut(THREAD).transcript = preview_thread(cards_entries(), None);

    m.set_fold(Some(THREAD), "turn-e1-0-subagents".into(), true);
    m.set_fold(Some(THREAD), "e2-summary".into(), true);
}

fn cards_children() -> Vec<ChildThread> {
    vec![
        ChildThread {
            id: ThreadId::from_u128(20),
            parent: THREAD,
            environment: "local".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            status: RunStatus::Running,
            reachable: true,
            title: "Compare exports".into(),
            result: None,
            error: None,
        },
        ChildThread {
            id: ThreadId::from_u128(21),
            parent: THREAD,
            environment: "local".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            status: RunStatus::Completed,
            reachable: true,
            title: "Review line endings".into(),
            result: Some("CRLF survives the join cleanly.".into()),
            error: None,
        },
        ChildThread {
            id: ThreadId::from_u128(22),
            parent: THREAD,
            environment: "build-box".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            status: RunStatus::Completed,
            reachable: true,
            title: "Verify Linux release build".into(),
            result: Some("Release binary built in 28s.".into()),
            error: None,
        },
        ChildThread {
            id: ThreadId::from_u128(23),
            parent: THREAD,
            environment: "gpu-node".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            status: RunStatus::Failed,
            reachable: true,
            title: "Run screenshot diff".into(),
            result: None,
            error: Some("Renderer exited with code 1".into()),
        },
    ]
}

fn cards_entries() -> Vec<EntryData> {
    let spawn = |id: &str, title: &str, task: u64, env: Option<&str>, status: ToolCallStatus| {
        let env = env.map_or_else(String::new, |env| format!(" --env {env}"));
        preview_tool_entry(agent_tool(
            id,
            &format!("spawn --title '{title}'{env} '{title}'"),
            task,
            status,
        ))
    };

    let long_plan_md = "# Timeline Rebuild Rollout\n\n\
        ## Phase 1 — Projection & Turn Grouping\n\
        - Project committed and live `TranscriptEntry` records into `TurnView`.\n\
        - Preserve per-thread fold state across switches.\n\n\
        ## Phase 2 — Rich Rows & Inspectors\n\
        - Right-aligned user bubbles with `176pt` auto-collapse and hover actions.\n\
        - Borderless horizontal-rule Markdown tables and framed code blocks.\n\
        - Command output with ANSI SGR spans and lazy `thread.entry_chunk` loading.\n\n\
        ## Phase 3 — Cards and Dividers\n\
        - `ChangedFilesTree` with compacted folders and `+N -M` stats.\n\
        - Overlapping-avatar `SubagentGroup` with live status dots.\n\
        ## Phase 4 — Theme & Accessibility Verification\n\
        - Snap every timeline scene in `github-dark`, `github`, and `rose-pine-dawn`.\n\
        - Verify zero layout warnings in `--tree` JSON output.\n\
        - Run `treefmt --fail-on-change` and workspace clippy with `-D warnings`.";

    vec![
        prompt("Coordinate subagents, propose the rollout plan, and compact context."),
        EntryData::Transcript(preview_entry(
            "c1",
            Body::Compaction(Compaction {
                id: "cmp-1".into(),
                status: CompactionStatus::Completed,
                summary: "Retained export architecture, diff stats, and subagent contracts while trimming earlier verbose logs.".into(),
                error: None,
                tokens_before: Some(142_400),
                tokens_after: Some(28_600),
                started_at: BASE_TS,
                ended_at: BASE_TS + 2_100,
            }),
        )),
        spawn("s1", "Compare exports", 20, None, ToolCallStatus::InProgress),
        spawn("s2", "Review line endings", 21, None, ToolCallStatus::Completed),
        spawn("s3", "Verify Linux release build", 22, Some("build-box"), ToolCallStatus::Completed),
        spawn("s4", "Run screenshot diff", 23, Some("gpu-node"), ToolCallStatus::Completed),
        preview_plan(vec![
            PlanEntry {
                content: "Wire per-thread fold memory".into(),
                priority: PlanPriority::High,
                status: PlanStatus::Completed,
            },
            PlanEntry {
                content: "Verify contrast across all three base16 themes".into(),
                priority: PlanPriority::High,
                status: PlanStatus::InProgress,
            },
            PlanEntry {
                content: "Expose clean Track X pending-requests slot".into(),
                priority: PlanPriority::Medium,
                status: PlanStatus::Pending,
            },
        ]),
        EntryData::Transcript(preview_entry(
            "plan-md",
            Body::Plan(Plan {
                id: Some("rollout".into()),
                at: Some(BASE_TS + 5_000),
                content: PlanContent::Markdown {
                    text: long_plan_md.into(),
                    path: Some("/work/workbench/plan.md".into()),
                },
            }),
        )),
        EntryData::Run(viz_client::protocol::RunEnd {
            stop_reason: Some(viz_client::protocol::StopReason::Error),
            usage: None,
            answer: None,
            error: Some("Usage limit reached for this 5-hour window. Resets at 19:00 UTC.".into()),
            failure: Some(viz_client::protocol::RunFailure {
                reason: viz_client::protocol::RunFailureReason::RateLimited,
                certainty: viz_client::protocol::RunFailureCertainty::RejectedBeforeExecution,
                retry_at: Some(1_767_294_000_000),
            }),
        }),
        EntryData::Resumed,
        timed_text(
            "resumed-text",
            "Picking up the rollout plan where it stopped.",
            false,
            BASE_TS + 9_000,
            BASE_TS + 12_000,
        ),
        run_end(Some(viz_client::protocol::StopReason::Cancelled), None, None),
        prompt("Retry with the fallback model."),
        run_end(
            None,
            None,
            Some("Harness connection dropped unexpectedly while reading tool output."),
        ),
    ]
}
