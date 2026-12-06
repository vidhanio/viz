//! The nine preview states: home, sidebar, timeline, composer, pickers, and
//! harness questions.

use serde_json::json;
use viz_client::protocol::{
    ConfigOption, EntryId, FileSearchKind, FileSearchMatch, Harness, HarnessIcon, HarnessRequestId,
    OptionChoice, OptionKind, OptionValue, PlanStatus, RequestBody, RequestBodyView, RequestState,
    RunId, RunRequest, SearchHit, Shelf, ThreadId, ThreadStatus,
};

use super::{
    finish_scene,
    fixtures::{
        NOW, THREAD, command_tool, diff_tool, harness, live_turn, model_option, plan, prompt,
        read_tool, response, run_end, seed_empty, seed_workspace, tool_entry, transcript,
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
pub(super) fn home_empty(s: &mut Desktop) {
    seed_empty(s);
    s.model.cache_mut().harnesses = vec![home_harness()];
    s.widgets.draft.focused = false;
    finish_scene(s);
}

/// Home with the Workbench project selected and a fresh draft.
pub(super) fn home_project(s: &mut Desktop) {
    seed_workspace(s);
    s.model.cache_mut().harnesses = vec![home_harness()];
    let project = s.model.cache().project(PROJECT).cloned();
    let draft = NewThread::new(project.as_ref());
    s.model.selection.target = ActiveTarget::Draft(Box::new(draft));
    s.widgets.draft.focused = true;
    finish_scene(s);
}

/// Triage sidebar with working, unread, failed, and child threads.
pub(super) fn sidebar(s: &mut Desktop) {
    seed_workspace(s);
    let open = s.model.cache_mut().open_thread_mut(THREAD);
    open.transcript = transcript([
        prompt("Audit error messages for missing trailing newlines."),
        response(
            "1:0",
            "I'll trace each client error path and normalize the line ending.",
        ),
        run_end(),
    ]);
    s.widgets.draft.focused = false;
    finish_scene(s);
}

/// One settled turn with a plan, a read, a diff, and a failing test.
pub(super) fn timeline(s: &mut Desktop) {
    seed_workspace(s);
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
    s.model.cache_mut().open_thread_mut(THREAD).transcript = transcript(entries);
    let turn = EntryId::from_u128(1);
    s.model
        .set_fold(Some(THREAD), format!("acp-{turn}-edit-1"), true);
    finish_scene(s);
}

/// A live turn with a running command and streamed prose.
pub(super) fn timeline_working(s: &mut Desktop) {
    seed_workspace(s);
    let live = live_turn(NOW - 14_000);
    let mut committed = transcript([
        prompt("Rebuild the timeline view and verify strict clippy passes."),
        response("1:0", "I’ll start by checking the workspace."),
    ]);
    committed.sync_acp(Some(&live));
    let open = s.model.cache_mut().open_thread_mut(THREAD);
    open.transcript = committed;
    if let Some(state) = &mut open.state {
        state.status = ThreadStatus::Working;
        state.live = Some(live);
    }
    if let Some(summary) = s.model.cache_mut().workspace.summary_mut(THREAD) {
        summary.status = ThreadStatus::Working;
        summary.shelf = Shelf::Working;
    }
    finish_scene(s);
}

/// Composer with the `@` completion drawer open.
pub(super) fn composer(s: &mut Desktop) {
    seed_workspace(s);
    s.model.composer.draft.text = "@exp".into();
    s.widgets.draft.focused = true;
    s.reconcile_completion_scope();
    s.model.composer.completion.advance(CompletionToken {
        kind: CompletionKind::File,
        range: 0..4,
        query: "exp".into(),
    });
    s.model.composer.completion.files = Some(Ok(vec![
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
    finish_scene(s);
    s.widgets.draft.focused = true;
}

fn select(
    id: &str,
    name: &str,
    category: &str,
    current: &str,
    choices: &[(&str, &str)],
) -> ConfigOption {
    ConfigOption {
        id: id.into(),
        name: name.into(),
        description: None,
        category: Some(category.into()),
        kind: OptionKind::Select,
        value: OptionValue::Select(current.into()),
        choices: choices
            .iter()
            .map(|(value, name)| OptionChoice {
                value: (*value).into(),
                name: (*name).into(),
                description: None,
                group: None,
                thinking: None,
            })
            .collect(),
    }
}

/// Unified model picker over two harnesses with an open options column.
pub(super) fn model_picker(s: &mut Desktop) {
    seed_workspace(s);
    let claude = vec![
        model_option(
            "opus",
            &[
                ("opus", "Opus 5.5"),
                ("sonnet", "Sonnet 5.5"),
                ("haiku", "Haiku 5.5"),
            ],
        ),
        select(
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
    s.model.cache_mut().harnesses = vec![
        harness(
            "claude",
            "Claude Code",
            true,
            HarnessIcon::Claude,
            claude.clone(),
        ),
        harness("codex", "Codex", false, HarnessIcon::Codex, codex),
    ];
    if let Some(state) = s.model.cache_mut().open_thread_mut(THREAD).state.as_mut() {
        state.options = claude;
    }
    s.model.composer.open_picker = Some(Picker::Model);
    let menu = &mut s.model.composer.model_menu;
    menu.column = PickerColumn::Options;
    menu.option_cursor = 2;
    menu.highlight = Some(ModelRef {
        harness: "claude".into(),
        value: "opus".into(),
    });
    s.widgets.draft.focused = false;
    finish_scene(s);
}

/// Command palette with three transcript search hits.
pub(super) fn palette(s: &mut Desktop) {
    seed_workspace(s);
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
    s.model.palette.open = true;
    s.model.palette.query = "newline".into();
    s.model.palette.filter = "newline".into();
    s.model.palette.search = PaletteSearch::Complete(Ok(hits));
    s.widgets.draft.focused = false;
    finish_scene(s);
}

/// Harness question form awaiting one enum answer.
pub(super) fn question(s: &mut Desktop) {
    seed_workspace(s);
    let schema = json!({
        "type": "object",
        "required": ["format"],
        "properties": {
            "format": {
                "type": "string",
                "title": "Export format",
                "oneOf": [
                    {"const": "csv", "title": "CSV", "description": "Use the existing spreadsheet workflow"},
                    {"const": "json", "title": "JSON", "description": "Preserve nested data"}
                ]
            }
        }
    });
    s.model.requests.environment = s.model.active_env_key().to_owned();
    let state = s
        .model
        .cache_mut()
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
            schema,
        }),
        state: RequestState::Pending,
    });
    finish_scene(s);
    crate::requests::sync(s);
}
