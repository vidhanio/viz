//! Pure [`Model`] fixture builders for timeline, workspace, and subagent
//! scenes.

use viz_client::protocol::{
    Body, ContextUsage, EntryData, Environment, EnvironmentStatus, Exit, GitBranch, LiveTurn,
    PlanEntry, PlanPriority, PlanStatus, Project, RunEnd, Task, TaskId, TaskOutcome, TaskStatus,
    ThreadId, ThreadStatus, ToolCall, ToolCallStatus, ToolContent, ToolDiff, ToolPayload, VizLink,
    Worktree,
};

use super::data::{
    THREAD, WORKTREE, list, now_ms, preview_command, preview_edit, preview_entry, preview_plan,
    preview_read, preview_text, preview_thread, preview_tool, preview_tool_entry, prompt, response,
    thread_state, transcript,
};
use crate::state::{AsyncSlot, Checkouts, Model, PaneSwitch, Status, Transcript};

/// Populates the baseline connected workspace model.
pub(super) fn seed_workspace(m: &mut Model) {
    m.disclosure.tool_clock = now_ms();
    m.connection.status = Status::Connected {
        version: "preview".into(),
    };
    m.connection.environment = Some("local".into());
    m.connection.environments = vec![Environment {
        id: "local".into(),
        url: None,
        status: EnvironmentStatus::Local,
    }];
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
    })
    .into();
    let cache = m.cache_mut();
    cache.set_projects(projects);
    cache.set_threads(list());
    cache.retain_threads(|thread| thread.parent.is_none());
    select_preview(m, THREAD);
    m.composer.draft_focused = true;
    let open = m.cache_mut().open_thread_mut(THREAD);
    open.state = Some(thread_state());
    open.transcript = transcript(&[]);
    open.loading = false;
    open_fold(m, "turn-e1-0-fold");
    open_fold(m, "acp-1-write-1");
}

/// Switches selection in a preview model, mirroring `Desktop::show` semantics.
pub(super) fn select_preview(m: &mut Model, thread: ThreadId) {
    if m.selection.selected() != Some(thread) || m.selection.new_thread().is_some() {
        m.selection.switch = if m.selection.new_thread().is_some() {
            PaneSwitch::Fade
        } else {
            m.selection
                .selected()
                .map_or(PaneSwitch::Cut, |from| m.switch_direction(from, thread))
        };
        m.selection.target = crate::state::shell::ActiveTarget::Home;
        m.selection.target = crate::state::shell::ActiveTarget::Thread(thread);
        m.composer.draft_focused = false;
        m.clear_folds(Some(thread));
        m.composer.completion.reset();
        m.composer.open_picker = None;
        let open = m.cache_mut().open_thread_mut(thread);
        open.transcript = Transcript::default();
        open.state = None;
        open.loading = true;
    }
}

pub(super) fn open_fold(m: &mut Model, key: &str) {
    let selected = m.selection.selected();
    m.set_fold(selected, key.to_owned(), true);
}

pub(super) fn seed_activity(m: &mut Model) {
    seed_workspace(m);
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
    m.clear_folds(Some(THREAD));
    open_fold(m, "turn-e1-0-fold");
    open_fold(m, "acp-1-run-1");
}

pub(super) fn seed_worklog(m: &mut Model) {
    seed_workspace(m);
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
                task: TaskId::from_u128(21),
                text: "CRLF survives the join; only the final newline was missing.".into(),
                outcome: Some(TaskOutcome {
                    title: "Review line endings".into(),
                    environment: "local".into(),
                    thread: Some(ThreadId::from_u128(21)),
                    status: TaskStatus::Completed,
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
    m.clear_folds(Some(THREAD));
    for key in [
        "turn-e1-0-fold",
        "acp-1-edit-1",
        "acp-1-test-1",
        "e10-detail",
    ] {
        open_fold(m, key);
    }
}

pub(super) fn seed_subagents(m: &mut Model) {
    seed_workspace(m);
    let cache = m.cache_mut();
    cache.set_threads(list());
    cache.workspace.set_tasks(
        [
            (20_u64, "Compare exports", TaskStatus::Running),
            (21, "Review line endings", TaskStatus::Completed),
        ]
        .map(|(id, title, status)| Task {
            id: TaskId::from_u128(u128::from(id)),
            parent: THREAD,
            environment: "local".into(),
            thread: Some(ThreadId::from_u128(u128::from(id))),
            status,
            reachable: true,
            title: title.into(),
            result: (status == TaskStatus::Completed)
                .then(|| "CRLF survives the join; only the final newline was missing.".into()),
            error: None,
        })
        .into(),
    );
    let open = cache.open_thread_mut(THREAD);
    open.transcript = preview_thread([
        prompt("Compare the export against the old CLI, and review line endings."),
        response("I’ll delegate the export comparison and the line-ending review."),
        preview_tool_entry(ToolCall {
            viz: Some(VizLink {
                tool: "delegate_task".into(),
                child: Some(ThreadId::from_u128(20)),
                environment: None,
            }),
            ..preview_tool("spawn-1", "Compare exports", ToolPayload::Other { summary: None }, ToolCallStatus::InProgress)
        }),
        preview_tool_entry(ToolCall {
            viz: Some(VizLink {
                tool: "delegate_task".into(),
                child: Some(ThreadId::from_u128(21)),
                environment: None,
            }),
            display_output: Some("CRLF survives the join; only the final newline was missing.\nNo other changes needed.".into()),
            ..preview_tool("spawn-2", "Review line endings", ToolPayload::Other { summary: None }, ToolCallStatus::Completed)
        }),
        preview_tool_entry(ToolCall {
            viz: Some(VizLink {
                tool: "thread_send".into(),
                child: Some(ThreadId::from_u128(20)),
                environment: None,
            }),
            ..preview_tool("message-1", "Compare exports", ToolPayload::Other { summary: None }, ToolCallStatus::Completed)
        }),
    ], None);
    if let Some(state) = &mut open.state {
        state.status = ThreadStatus::Working;
    }
}

pub(super) fn seed_thread_details_subagents(m: &mut Model) {
    seed_subagents(m);
    let cache = m.cache_mut();
    cache.workspace.tasks_mut().push(Task {
        id: TaskId::from_u128(22),
        parent: THREAD,
        environment: "build-box".into(),
        thread: Some(ThreadId::from_u128(22)),
        status: TaskStatus::Completed,
        reachable: true,
        title: "Verify Linux release build".into(),
        result: Some("Release binary built cleanly.".into()),
        error: None,
    });
    cache.workspace.tasks_mut().push(Task {
        id: TaskId::from_u128(23),
        parent: THREAD,
        environment: "local".into(),
        thread: Some(ThreadId::from_u128(23)),
        status: TaskStatus::Completed,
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
    m.panels.inspector.open = true;
}

pub(super) fn seed_agents(m: &mut Model) {
    seed_subagents(m);
    m.clear_folds(Some(THREAD));
    open_fold(m, "turn-e1-0-fold");
}

pub(super) fn seed_subagent(m: &mut Model) {
    seed_workspace(m);
    m.cache_mut().set_threads(list());
    select_preview(m, ThreadId::from_u128(20));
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
