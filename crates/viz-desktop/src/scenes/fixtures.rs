//! Workspace and transcript fixtures for desktop scenes.

use viz_client::{
    SessionEvent,
    protocol::{
        Body, ChildThread, ContextUsage, EntryData, Environment, EnvironmentStatus, Exit,
        GitBranch, Hello, LegacyTaskId, LiveTurn, PROTOCOL_VERSION, PlanEntry, PlanPriority,
        PlanStatus, Project, RunEnd, RunStatus, Snapshot, StreamId, TaskOutcome, ThreadId,
        ThreadSnapshot, ThreadStatus, ToolCall, ToolCallStatus, ToolContent, ToolDiff, ToolPayload,
        WorkspaceSnapshot, Worktree,
    },
};

use super::data::{
    THREAD, WORKTREE, agent_tool, list, now_ms, preview_command, preview_edit, preview_entry,
    preview_plan, preview_read, preview_text, preview_thread, preview_tool, preview_tool_entry,
    prompt, response, sample_page, thread_state,
};
use crate::{
    app::Desktop,
    state::{AsyncSlot, Checkouts, Model, SessionId},
};

/// Feeds the initial workspace and selected transcript into the desktop
/// session.
pub(super) fn seed_workspace(s: &mut Desktop) {
    let projects: Vec<Project> = [
        ("Workbench", "/work/workbench"),
        ("Field notes", "/work/field-notes"),
    ]
    .map(|(name, path)| Project {
        id: viz_client::protocol::ProjectId::from_u128(if path == "/work/workbench" {
            1
        } else {
            2
        }),
        settings: viz_client::protocol::ProjectSettings::default(),
        name: name.into(),
        path: path.into(),
        created_at: 0,
        git: path == "/work/workbench",
        branch: (path == "/work/workbench").then(|| "main".into()),
        partial: false,
    })
    .into();
    let threads = list()
        .into_iter()
        .filter(|thread| thread.parent.is_none())
        .collect();
    connect(
        s,
        projects,
        threads,
        Some((
            THREAD,
            Box::new(ThreadSnapshot {
                resumed: false,
                page: sample_page(&[]),
                state: thread_state(),
            }),
        )),
    );
    s.widgets.draft.focused = true;
    open_fold(&mut s.model, "turn-e1-0-fold");
    open_fold(&mut s.model, "acp-1-write-1");
}

pub(super) fn seed_empty_workspace(s: &mut Desktop) {
    connect(s, Vec::new(), Vec::new(), None);
}

fn connect(
    s: &mut Desktop,
    projects: Vec<Project>,
    threads: Vec<viz_client::protocol::ThreadSummary>,
    thread: Option<(ThreadId, Box<ThreadSnapshot>)>,
) {
    s.model.disclosure.tool_clock = now_ms();
    s.handle_session_event(
        SessionEvent::Connected {
            session: SessionId(1),
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                version: "preview".into(),
                environment: "local".into(),
                host: "preview".parse().expect("valid scene host"),
            },
            same_host: true,
            environments: vec![Environment {
                id: "local".into(),
                url: None,
                status: EnvironmentStatus::Local,
            }],
            harnesses: Vec::new(),
            workspace: Snapshot {
                stream: StreamId(1),
                seq: 1,
                state: WorkspaceSnapshot {
                    draft_summaries: Vec::new(),
                    projects,
                    drafts: Vec::new(),
                    threads,
                    delegated: Vec::new(),
                },
            },
            thread,
        },
        None,
    );
}

/// Changes the visible thread while the fixture builds its follow-up data.
pub(super) fn select_preview(s: &mut Desktop, thread: ThreadId) {
    s.show_thread(thread, false, None);
    s.widgets.draft.focused = false;
}

pub(super) fn clear_folds(m: &mut Model, thread: ThreadId) {
    m.cache_mut().local.folds.remove(&thread);
    m.timeline.bump_fold_rev();
}

pub(super) fn open_fold(m: &mut Model, key: &str) {
    let selected = m.selection.selected();
    m.set_fold(selected, key.to_owned(), true);
}

pub(super) fn seed_activity(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    m.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(
        [
            prompt("Check the sample exports."),
            preview_tool_entry(preview_tool(
                "search-1",
                "Search",
                ToolPayload::Search {
                    query: Some("export newline conventions".into()),
                    matches: Vec::new(),
                },
                ToolCallStatus::Completed,
            )),
            EntryData::Transcript(preview_text(
                "1:0",
                "\n\n**Compare the output.** The only meaningful difference should be the final newline.\n\n\n\n",
                true,
            )),
            preview_tool_entry(ToolCall {
                display_output: Some("    42 old.md\n    43 new.md\n    85 total\n".into()),
                ..preview_tool(
                    "run-1",
                    "Check line counts",
                    preview_command("wc -l old.md new.md", None),
                    ToolCallStatus::Completed,
                )
            }),
            response("The updated export preserves the final newline."),
        ],
        None,
    );
    clear_folds(m, THREAD);
    open_fold(m, "turn-e1-0-fold");
    open_fold(m, "acp-1-run-1");
}

pub(super) fn seed_worklog(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    let tool = |id, title, payload| preview_tool(id, title, payload, ToolCallStatus::Completed);
    m.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(
        [
            prompt("Make the export keep CRLF line endings, then run the tests."),
            preview_plan(
                [
                    ("Find where blocks are joined", PlanStatus::Completed),
                    ("Keep the input's line endings", PlanStatus::InProgress),
                    ("Run the export tests", PlanStatus::Pending),
                ]
                .into_iter()
                .map(|(content, status)| PlanEntry {
                    content: content.into(),
                    priority: PlanPriority::Medium,
                    status,
                })
                .collect(),
            ),
            EntryData::Transcript(preview_text(
                "1:0",
                "The join uses a literal `\\n`; it should reuse whatever the source file used.",
                true,
            )),
            preview_tool_entry(tool(
                "read-1",
                "Read",
                preview_read("/work/workbench/src/export/markdown.rs", None),
            )),
            preview_tool_entry(tool("grep-1", "Search", ToolPayload::Search {
                query: Some("join(\"\\n".into()), matches: Vec::new()
            })),
            preview_tool_entry(ToolCall {
                display_output: Some("Updated 1 file.".into()),
                content: vec![ToolContent::Diff(ToolDiff::new("/work/workbench/src/export/markdown.rs".into(), Some(
                        "fn render(blocks: &[Block]) -> String {\n    let body = blocks.join(\"\\n\\n\");\n    body\n}\n"
                            .into(),
                    ), "fn render(blocks: &[Block], ending: LineEnding) -> String {\n    let separator = ending.repeat(2);\n    let body = blocks.join(&separator);\n    body + ending.as_str()\n}\n"
                        .into(),))],
                ..tool(
                    "edit-1",
                    "Edit",
                    preview_edit("/work/workbench/src/export/markdown.rs"),
                )
            }),
            preview_tool_entry(ToolCall {
                exit: Some(Exit { code: Some(101), signal: None }),
                display_output: Some(
                    "running 12 tests\ntest export::crlf ... FAILED\n\nfailures:\n    export::crlf: expected \"a\\r\\n\\r\\nb\\r\\n\", got \"a\\r\\n\\r\\nb\\n\"\n".into(),
                ),
                ..tool(
                    "test-1",
                    "Run tests",
                    preview_command("cargo test -p workbench export::", None),
                )
            }),
            preview_tool_entry(ToolCall {
                name: Some("mcp__docs__search_pages".into()),
                arguments: Some("{\n  \"query\": \"CRLF in CommonMark\"\n}".into()),
                ..tool("mcp-1", "mcp__docs__search_pages", ToolPayload::Mcp {
                    summary: Some("CRLF in CommonMark".into())
                })
            }),
            response("The test caught the last block's ending; I’ll fix that next."),
            EntryData::TaskResult {
                task: LegacyTaskId::from_u128(21),
                text: "CRLF survives the join; only the final newline was missing.".into(),
                outcome: Some(TaskOutcome {
                    title: "Review line endings".into(),
                    environment: "local".into(),
                    thread: Some(ThreadId::from_u128(21)),
                    status: RunStatus::Completed,
                }),
            },
            EntryData::Run(RunEnd {
                usage: None,
                stop_reason: Some(viz_client::protocol::StopReason::Cancelled),
                error: None,
                error_kind: viz_client::protocol::RunErrorKind::General,
                answer: None,
            }),
        ],
        None,
    );
    clear_folds(m, THREAD);
    for key in [
        "turn-e1-0-fold",
        "acp-1-edit-1",
        "acp-1-test-1",
        "e10-detail",
    ] {
        open_fold(m, key);
    }
}

pub(super) fn seed_subagents(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    let cache = m.cache_mut();
    cache.set_threads(list());
    cache.workspace.set_children(
        [
            (20_u64, "Compare exports", RunStatus::Running),
            (21, "Review line endings", RunStatus::Completed),
        ]
        .map(|(id, title, status)| ChildThread {
            id: ThreadId::from_u128(u128::from(id)),
            parent: THREAD,
            environment: "local".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            status,
            reachable: true,
            title: title.into(),
            result: (status == RunStatus::Completed)
                .then(|| "CRLF survives the join; only the final newline was missing.".into()),
            error: None,
        })
        .into(),
    );
    let open = cache.open_thread_mut(THREAD);
    open.transcript = preview_thread(
        [
            prompt("Compare the export against the old CLI, and review line endings."),
            response("I’ll delegate the export comparison and the line-ending review."),
            preview_tool_entry(agent_tool(
                "spawn-1",
                "spawn --title 'Compare exports' 'Diff the export against the old CLI'",
                20,
                ToolCallStatus::InProgress,
            )),
            preview_tool_entry(agent_tool(
                "spawn-2",
                "spawn --title 'Review line endings' 'Review CRLF handling'",
                21,
                ToolCallStatus::Completed,
            )),
            preview_tool_entry(agent_tool(
                "message-1",
                "spawn --to TASK 'Also check the header row'",
                20,
                ToolCallStatus::Completed,
            )),
        ],
        None,
    );
    if let Some(state) = &mut open.state {
        state.status = ThreadStatus::Working;
    }
}

pub(super) fn seed_thread_details_subagents(s: &mut Desktop) {
    seed_subagents(s);
    let m = &mut s.model;
    let cache = m.cache_mut();
    cache.workspace.children_mut().push(ChildThread {
        id: ThreadId::from_u128(22),
        parent: THREAD,
        environment: "build-box".into(),
        started: true,
        run: None,
        legacy_task_ids: Vec::new(),
        status: RunStatus::Completed,
        reachable: true,
        title: "Verify Linux release build".into(),
        result: Some("Release binary built cleanly.".into()),
        error: None,
    });
    cache.workspace.children_mut().push(ChildThread {
        id: ThreadId::from_u128(23),
        parent: THREAD,
        environment: "local".into(),
        started: true,
        run: None,
        legacy_task_ids: Vec::new(),
        status: RunStatus::Completed,
        reachable: true,
        title: "Check markdown table escaping".into(),
        result: Some("Pipe escapes verified.".into()),
        error: None,
    });
    if let Some(state) = &mut cache.open_thread_mut(THREAD).state {
        state.usage = Some(ContextUsage {
            used: 34_817,
            size: 200_000,
        });
    }
}

pub(super) fn seed_agents(s: &mut Desktop) {
    seed_subagents(s);
    let m = &mut s.model;
    clear_folds(m, THREAD);
    open_fold(m, "turn-e1-0-fold");
}

pub(super) fn seed_subagent(s: &mut Desktop) {
    seed_workspace(s);
    s.model.cache_mut().set_threads(list());
    select_preview(s, ThreadId::from_u128(20));
    let m = &mut s.model;
    let mut state = thread_state();
    state.status = ThreadStatus::Working;
    state.usage = Some(ContextUsage {
        used: 34_817,
        size: 1_000_000,
    });
    state.live = Some(LiveTurn {
        turn: "1".into(),
        entries: vec![
            preview_text(
                "1:1",
                "Run both exporters against the same inputs and compare their output.",
                true,
            ),
            preview_entry(
                "1:2",
                Body::Tool(Box::new(ToolCall {
                    started_at: Some(now_ms() - 11_000),
                    ..preview_tool(
                        "compare",
                        "Compare sample exports",
                        preview_command("diff -u old.md new.md", Some(30_000)),
                        ToolCallStatus::InProgress,
                    )
                })),
            ),
        ],
    });
    let mut transcript = preview_thread(
        [
            prompt("Compare the markdown export with the old CLI’s output for the sample notes."),
            response("I’ll compare the output for `samples/`."),
        ],
        None,
    );
    transcript.sync_acp(state.live.as_ref());
    let open = m.cache_mut().open_thread_mut(ThreadId::from_u128(20));
    open.loading = false;
    open.transcript = transcript;
    open.state = Some(state);
}

pub(super) fn seed_checkouts(m: &mut Model) {
    m.cache_mut().checkouts.insert(
        "/work/workbench".into(),
        AsyncSlot::Ready(Checkouts {
            branches: ["main", "release", "origin/main", "origin/release"]
                .map(|name| GitBranch {
                    name: name.into(),
                    remote: name.starts_with("origin/"),
                    upstream: None,
                    checked_out_elsewhere: false,
                })
                .into(),
            worktrees: vec![
                Worktree {
                    path: "/work/workbench".into(),
                    branch: Some("main".into()),
                    main: true,
                    managed: false,
                    threads: vec![THREAD],
                },
                Worktree {
                    path: WORKTREE.into(),
                    branch: Some("viz/trim-export-whitespace".into()),
                    main: false,
                    managed: true,
                    threads: vec![ThreadId::from_u128(10)],
                },
            ],
        }),
    );
}
