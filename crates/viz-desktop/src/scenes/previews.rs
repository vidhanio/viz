//! The nine preview states: home, sidebar, timeline, composer, pickers, and
//! harness questions.

use viz_client::protocol::{
    ContextUsage, EntryId, EntryReaction, FieldKind, FieldOption, FileSearchKind, FileSearchMatch,
    Harness, HarnessIcon, HarnessRequestId, PlanStatus, QuestionField, ReactionAuthor, RequestBody,
    RequestBodyView, RequestState, RunId, RunRequest, SearchHit, ThreadId, ThreadStatus, WorkItem,
};

use super::{
    finish_scene,
    fixtures::{
        NOW, THREAD, command_tool, diff_tool, git_status, harness, live_turn, model_option, plan,
        prompt, read_tool, response, run_end, seed_empty, seed_workspace, select_option,
        tool_entry, transcript,
    },
};
use crate::{
    app::Desktop,
    state::{
        CompletionKind, CompletionToken, ModelRef, NewThread, PaletteSearch, Picker, PickerColumn,
        shell::ActiveTarget,
    },
};

const PROJECT: &str = "/work/workbench";

fn home_harness() -> Harness {
    harness(
        "claude",
        "Claude Code",
        true,
        HarnessIcon::Claude,
        Vec::new(),
    )
}

/// First launch with no projects, threads, or selected target.
pub(super) fn home_empty(desktop: &mut Desktop) {
    seed_empty(desktop);
    desktop.model.core.replace_catalog(vec![home_harness()]);
    desktop.widgets.draft.focused = false;
    finish_scene(desktop);
}

/// Home with the Workbench project selected and a fresh draft.
pub(super) fn home_project(desktop: &mut Desktop) {
    seed_workspace(desktop);
    desktop.model.core.replace_catalog(vec![home_harness()]);
    let project = desktop.model.core.workspace().project(PROJECT).cloned();
    let draft = NewThread::new(project.as_ref());
    desktop.model.selection.target = ActiveTarget::Draft(Box::new(draft));
    desktop.widgets.draft.focused = true;
    finish_scene(desktop);
}

/// Triage sidebar with working, unread, failed, and child threads.
pub(super) fn sidebar(desktop: &mut Desktop) {
    seed_workspace(desktop);
    *desktop.model.core.transcript_mut() = transcript([
        prompt("Audit error messages for missing trailing newlines."),
        response(
            "1:0",
            "I'll trace each client error path and normalize the line ending.",
        ),
        run_end(),
    ]);
    desktop.widgets.draft.focused = false;
    finish_scene(desktop);
}

/// One settled turn with a plan, a read, a diff, and a failing test.
pub(super) fn timeline(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let entries = [
        prompt("Make the markdown export preserve a final newline."),
        response(
            "1:0",
            "The export drops the final newline when it joins blocks. I’ll fix that at the boundary.",
        ),
        plan(&[
            ("Read the export pipeline", PlanStatus::Completed),
            ("Preserve the final newline", PlanStatus::Completed),
            ("Check the export output", PlanStatus::InProgress),
        ]),
        tool_entry(read_tool("read-1", "/work/workbench/src/export.rs")),
        tool_entry(diff_tool(
            "edit-1",
            "/work/workbench/src/export.rs",
            "let body = blocks.join(\"\\n\\n\");\nOk(body)\n",
            "let body = blocks.join(\"\\n\\n\");\nOk(format!(\"{body}\\n\"))\n",
        )),
        tool_entry(command_tool(
            "test-1",
            "cargo test -p workbench export::",
            "running 12 tests\ntest export::crlf ... FAILED\n\nexpected \"a\\r\\n\\r\\nb\\r\\n\", got \"a\\r\\n\\r\\nb\\n\"\n",
            101,
        )),
        run_end(),
    ];
    let mut history = super::fixtures::history(entries);
    history[0].reactions.push(EntryReaction {
        author: ReactionAuthor::Bot,
        emoji: "👀".into(),
    });
    history
        .last_mut()
        .expect("run end")
        .reactions
        .push(EntryReaction {
            author: ReactionAuthor::Owner,
            emoji: "👍".into(),
        });
    *desktop.model.core.transcript_mut() = crate::state::Transcript::from_entries(&history, None);
    let turn = EntryId::from_u128(1);
    desktop
        .model
        .set_fold(Some(THREAD), format!("acp-{turn}-edit-1"), true);
    finish_scene(desktop);
    desktop.model.git.status = Some(git_status());
    if let Some(state) = desktop.model.cache.open_thread_mut(THREAD).state.as_mut() {
        state.usage = Some(ContextUsage {
            used: 34_817,
            size: 200_000,
        });
    }
    desktop.widgets.inspector_pane.set_open(true);
}

/// A live turn with a running command and streamed prose, and live work in
/// the inspector.
pub(super) fn timeline_working(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let live = live_turn(NOW - 14_000);
    let mut committed = transcript([
        prompt("Rebuild the timeline view and verify strict clippy passes."),
        response("1:0", "I’ll start by checking the workspace."),
    ]);
    committed.sync_acp(Some(&live));
    let open = desktop.model.cache.open_thread_mut(THREAD);
    *desktop.model.core.transcript_mut() = committed;
    if let Some(state) = &mut open.state {
        state.status = ThreadStatus::Working;
        state.live = Some(live);
        // The running build can be cancelled on its own; a watcher keeps
        // running in the background.
        state.cancellable = vec![WorkItem::ToolCall {
            id: "run-live".into(),
        }];
        state.background = vec![WorkItem::Terminal { id: "watch".into() }];
    }
    if let Some(summary) = desktop.model.core.workspace_mut().summary_mut(THREAD) {
        summary.status = ThreadStatus::Working;
    }
    finish_scene(desktop);
    desktop.widgets.inspector_pane.set_open(true);
}

/// Composer with Markdown styling and the `@` completion drawer open.
pub(super) fn composer(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let markdown = r"# Export review
**Review** the [report](https://example.com/report) and `render`.
- [x] keep the fence
- [ ] check [local](file://src/export.rs)

```rust
fn main() {}
```
";
    let token = "@exp";
    let draft = format!("{markdown}{token}");
    let completion_end = draft.len();
    let completion_start = completion_end - token.len();
    desktop.model.composer.draft.text = draft;
    desktop.widgets.draft.focused = true;
    desktop.reconcile_completion_scope();
    desktop.model.composer.completion.advance(CompletionToken {
        kind: CompletionKind::File,
        range: completion_start..completion_end,
        query: token.trim_start_matches('@').to_owned(),
    });
    desktop.model.composer.completion.files = Some(Ok(vec![
        FileSearchMatch {
            path: "src/export/markdown.rs".into(),
            kind: FileSearchKind::File,
            score: 120,
            positions: vec![4, 5, 6],
        },
        FileSearchMatch {
            path: "src/export".into(),
            kind: FileSearchKind::Directory,
            score: 110,
            positions: vec![4, 5, 6],
        },
        FileSearchMatch {
            path: "crates/workbench/src/export/line_ending.rs".into(),
            kind: FileSearchKind::File,
            score: 95,
            positions: vec![21, 22, 23],
        },
    ]));
    finish_scene(desktop);
    desktop.widgets.draft.focused = true;
}

/// Unified model picker over two harnesses with an open options column.
pub(super) fn model_picker(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let claude = vec![
        model_option(
            "opus",
            &[
                ("opus", "Opus 5.5"),
                ("sonnet", "Sonnet 5.5"),
                ("haiku", "Haiku 5.5"),
            ],
        ),
        select_option(
            "thinking",
            "Thinking",
            "thought_level",
            "high",
            &[("low", "low"), ("medium", "medium"), ("high", "high")],
        ),
    ];
    let codex = vec![model_option(
        "gpt-6-codex",
        &[("gpt-6-codex", "GPT-6 Codex"), ("gpt-6-mini", "GPT-6 mini")],
    )];
    desktop.model.core.replace_catalog(vec![
        harness(
            "claude",
            "Claude Code",
            true,
            HarnessIcon::Claude,
            claude.clone(),
        ),
        harness("codex", "Codex", false, HarnessIcon::Codex, codex),
    ]);
    if let Some(state) = desktop.model.cache.open_thread_mut(THREAD).state.as_mut() {
        state.options = claude;
    }
    desktop.model.composer.open_picker = Some(Picker::Model);
    let menu = &mut desktop.model.composer.model_menu;
    menu.column = PickerColumn::Options;
    menu.option_cursor = 2;
    menu.highlight = Some(ModelRef {
        harness: "claude".into(),
        value: "opus".into(),
    });
    desktop.widgets.draft.focused = false;
    finish_scene(desktop);
}

/// Command palette with three transcript search hits.
pub(super) fn palette(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let hits = [
        (
            11_u128,
            1_u128,
            "Make the markdown export preserve a final newline.",
        ),
        (
            11,
            2,
            "The export drops the final newline when it joins blocks.",
        ),
        (
            9,
            14,
            "Error messages end without a trailing newline on Windows",
        ),
    ]
    .map(|(thread, entry, snippet)| SearchHit {
        thread: ThreadId::from_u128(thread),
        entry: EntryId::from_u128(entry),
        snippet: snippet.into(),
        highlights: Vec::new(),
    })
    .into();
    desktop.model.palette.open = true;
    desktop.model.palette.query = "newline".into();
    desktop.model.palette.filter = "newline".into();
    desktop.model.palette.search = PaletteSearch::Complete(Ok(hits));
    desktop.widgets.draft.focused = false;
    finish_scene(desktop);
}

/// Harness question form awaiting one enum answer.
pub(super) fn question(desktop: &mut Desktop) {
    seed_workspace(desktop);
    let fields = vec![QuestionField {
        name: "format".into(),
        title: "Export format".into(),
        description: None,
        required: true,
        kind: FieldKind::Text,
        options: vec![
            FieldOption {
                value: "csv".into(),
                label: "CSV".into(),
                description: Some("Use the existing spreadsheet workflow".into()),
            },
            FieldOption {
                value: "json".into(),
                label: "JSON".into(),
                description: Some("Preserve nested data".into()),
            },
        ],
    }];
    let state = desktop
        .model
        .cache
        .open_thread_mut(THREAD)
        .state
        .as_mut()
        .expect("preview thread");
    state.requests.push(RunRequest {
        id: HarnessRequestId::from_u128(1),
        thread: THREAD,
        run: RunId::from_u128(1),
        created_at: 0,
        body: RequestBodyView::Inline(RequestBody::Question {
            message: "Which format should I use for the **sample exports**?".into(),
            fields,
        }),
        state: RequestState::Pending,
    });
    desktop.model.core.set_questions(&state.requests);
    finish_scene(desktop);
}
