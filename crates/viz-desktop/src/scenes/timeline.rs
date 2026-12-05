//! Headless preview scenes verifying rich timeline turns, expanded work logs,
//! and live working state across dark and light base16 themes.

use std::fmt::Write as _;

use viz_client::protocol::{
    Attention, Body, ChildThread, EntryData, EntryId, Exit, LiveTurn, ProjectId, Prompt, PromptRef,
    QueuedInputSummary, RunEnd, RunId, RunStatus, SearchMatch, Segment, SetupFailure,
    SetupFailureReason, Shelf, Standing, ThreadId, ThreadStatus, ToolCallStatus, ToolContent,
    ToolDiff, ToolPayload, TranscriptEntry, TurnTokens, TurnUsage, UsageCost,
};

use super::{
    data::{
        THREAD, now_ms, preview_command, preview_edit, preview_read, preview_target, preview_text,
        preview_thread, preview_tool, preview_tool_entry, prompt,
    },
    fixtures::seed_workspace,
};
use crate::app::Desktop;

/// Deterministic base Unix timestamp (ms) so clocks and durations stay stable.
pub(super) const BASE_TS: i64 = 1_763_908_320_000;

/// Populated multi-turn timeline: stacked user prompts, context chips,
/// attachment cards, auto-collapsed long prompt, collapsed Completed Turn Fold,
/// Markdown table + framed code block, `ChangedFilesTree`, and turn footer.
pub(super) fn populated(s: &mut Desktop) {
    seed_populated(s);
    s.finish_scene();
}

/// Long transcript showing the latest turns of an indexed history.
pub(super) fn long(s: &mut Desktop) {
    seed_workspace(s);
    let entries = (1..=400).flat_map(|turn| {
        [
            prompt(&format!("Review export batch {turn}.")),
            timed_text(
                &format!("{turn}:0"),
                &format!("Batch {turn} is complete. The Markdown export preserves line endings and fenced code blocks."),
                false,
                BASE_TS,
                BASE_TS + 1_000,
            ),
            run_end(Some(viz_client::protocol::StopReason::EndTurn), None, None),
        ]
    });
    s.model.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
    s.finish_scene();
}

/// Continuation boundaries: an unprompted turn opens directly at its activity
/// header with no divider, while a user-requested continue opens as a short
/// `Continue` prompt.
pub(super) fn continued(s: &mut Desktop) {
    seed_workspace(s);
    s.model.disclosure.tool_clock = BASE_TS + 30_000;
    let entries = vec![
        prompt("Check the export pipeline for failures."),
        timed_text(
            "1:0",
            "The export pipeline is clean.",
            false,
            BASE_TS,
            BASE_TS + 1_000,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), None, None),
        EntryData::Continued,
        timed_tool(
            "bg-export",
            "Wait for background export",
            preview_command("viz export --background", None),
            Some("Export finished in 4.2s"),
            Vec::new(),
            BASE_TS + 2_000,
            BASE_TS + 6_200,
        ),
        timed_text(
            "2:0",
            "The background export finished; all 14 files were written.",
            false,
            BASE_TS + 6_400,
            BASE_TS + 7_000,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), None, None),
        EntryData::Resumed,
        timed_text(
            "3:0",
            "Picking up the export review where it stopped.",
            false,
            BASE_TS + 9_000,
            BASE_TS + 10_000,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), None, None),
    ];
    s.model.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
    s.finish_scene();
}

/// Expanded `WorkLog` showing summary header, reasoning inspector, inline diff
/// card, ANSI-coloured command output with exit footer,
/// structured search matches, clickable no-output file read, and MCP JSON I/O.
pub(super) fn expanded(s: &mut Desktop) {
    seed_expanded(s);
    s.finish_scene();
}

/// Full tool output in the scrollable entry viewer.
pub(super) fn entry_output(s: &mut Desktop) {
    seed_expanded(s);
    let mut output = String::new();
    for i in 1..=20_000 {
        let _ = writeln!(
            output,
            "Export item {i:05} preserved line endings and Markdown formatting."
        );
    }
    s.widgets.file_preview = Some(crate::timeline::file_preview::FilePreview {
        request: crate::state::Ticket::default(),
        path: "Command output".into(),
        lines: None,
        source: None,
        body: crate::timeline::file_preview::FilePreviewBody::entry_text(output),
    });
    s.finish_scene();
}

/// Virtualized large Rust file preview with a highlighted line range.
pub(super) fn file_preview(s: &mut Desktop) {
    seed_populated(s);
    let sample = r"//! Prompt assembly helpers for ACP harnesses.

use viz_protocol::Prompt;

pub fn build_prompt(prompt: &Prompt) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    blocks.push(ContentBlock::text(prompt.display_text()));
    for anchor in prompt.anchors() {
        push_resource_block(&mut blocks, anchor.target);
    }
    blocks
}
";
    let window = sample.repeat(10);
    s.widgets.file_preview = Some(crate::timeline::file_preview::FilePreview {
        request: crate::state::Ticket::default(),
        path: "/work/workbench/crates/viz-acp/src/prompt.rs".into(),
        lines: Some((6, 13)),
        source: Some(crate::timeline::file_preview::PreviewFile {
            root: Some(viz_client::protocol::FileRoot::Project {
                project: "/work/workbench".into(),
            }),
            session: s.model.connection.live.id,
            local: false,
        }),
        body: crate::timeline::file_preview::FilePreviewBody::Text {
            lines: crate::timeline::file_preview::PreviewLines::new(
                "prompt.rs",
                &window,
                0,
                120_000,
            ),
            size: (sample.len() * 6_000) as u64,
        },
    });
    s.finish_scene();
}

/// Showcases rich Markdown rendering inside sent user bubbles (headings, bold,
/// code, inline file and attachment pills, an
/// embedded screenshot), compact fit-content `"continue"`
/// bubble width, and clickable `file://` pills inside assistant prose.
pub(super) fn user_markdown(s: &mut Desktop) {
    seed_workspace(s);
    super::fixtures::clear_folds(&mut s.model, THREAD);
    s.model.disclosure.tool_clock = BASE_TS + 30_000;

    let sample_svg =
        b"<svg xmlns='http://www.w3.org/2000/svg' width='320' height='120' viewBox='0 0 320 120'>\
        <rect width='320' height='120' rx='12' fill='#1c2128'/>\
        <rect x='14' y='16' width='292' height='26' rx='6' fill='#262c36'/>\
        <circle cx='30' cy='29' r='5' fill='#f85149'/>\
        <circle cx='46' cy='29' r='5' fill='#d29922'/>\
        <circle cx='62' cy='29' r='5' fill='#3fb950'/>\
        <rect x='14' y='54' width='180' height='14' rx='4' fill='#58a6ff' fill-opacity='0.75'/>\
        <rect x='14' y='78' width='250' height='10' rx='3' fill='#8b949e' fill-opacity='0.5'/>\
        <rect x='14' y='96' width='140' height='10' rx='3' fill='#8b949e' fill-opacity='0.35'/>\
        </svg>";

    let entries = vec![
        EntryData::Prompt {
            prompt: viz_client::protocol::Prompt::new("continue"),
        },
        timed_text(
            "1:1",
            "Looked at [prompt.rs#L6-L13](file:///work/workbench/crates/viz-acp/src/prompt.rs#L6-L13) and [user_row.rs](file:///work/workbench/crates/viz-desktop/src/timeline/user_row.rs) — everything aligns cleanly.",
            false,
            BASE_TS,
            BASE_TS + 1_200,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), Some(usage(1_800, 220, 0.02)), None),
        EntryData::Prompt {
            prompt: Prompt {
                text: "### Check this layout bug\n\nPlease compare [@markdown.rs](ref:0) against [export-spec.pdf](ref:1).\n\n- **Bold**, *italic*, ~~old width~~, and `inline_code`\n\n[Clipboard.png](ref:2)".into(),
                refs: vec![
                    PromptRef::File { path: "crates/export/src/markdown.rs".into(), directory: false },
                    PromptRef::Attachment { id: "demo-file-1".into(), name: "export-spec.pdf".into(), mime: "application/pdf".into() },
                    PromptRef::Attachment { id: "demo-img-1".into(), name: "Clipboard.png".into(), mime: "image/svg+xml".into() },
                ],
            },
        },
        timed_text(
            "2:1",
            "Got it — I checked [markdown.rs](file:///work/workbench/crates/export/src/markdown.rs#L12-L24) and matched the screenshot.",
            false,
            BASE_TS + 2_000,
            BASE_TS + 3_500,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), Some(usage(2_400, 310, 0.03)), None),
    ];

    s.model.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
    let env = s.model.active_env_key().to_owned();
    s.decode_thread_attachment_image(
        &env,
        THREAD,
        "demo-img-1".into(),
        "image/svg+xml",
        sample_svg.to_vec(),
    );
    s.finish_scene();
}

/// Active live turn with ticking Working header, collapsed earlier steps,
/// streaming thinking preview, running ANSI command with timeout ring, and
/// streaming assistant prose.
pub(super) fn working(s: &mut Desktop) {
    seed_working(s);
    s.finish_scene();
}

/// Live turn stuck in a long command with two steering messages queued
/// above the composer.
pub(super) fn queued(s: &mut Desktop) {
    seed_working(s);
    let open = s.model.cache_mut().open_thread_mut(THREAD);
    if let Some(state) = &mut open.state {
        state.queue = [
            "Actually, skip the release build and only run clippy on viz-desktop.",
            "Also check that the queued stack wraps long messages without pushing the composer off screen when someone pastes a paragraph of instructions that keeps going for several lines.",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, text)| viz_client::protocol::QueuedInputSummary {
            run: viz_client::protocol::RunId::from_u128(900 + index as u128),
            text: text.into(),
            attachments: 0,
        })
        .collect();
    }
    s.finish_scene();
}

/// Thread whose harness could not start, with the durable reason, detail,
/// and "Retry setup" action.
pub(super) fn setup_failure(s: &mut Desktop) {
    seed_populated(s);
    if let Some(state) = &mut s.model.cache_mut().open_thread_mut(THREAD).state {
        state.status = ThreadStatus::Failed;
        state.setup_failure = Some(SetupFailure {
            reason: SetupFailureReason::Spawn,
            detail: "starting ACP harness broken-harness: No such file or directory".into(),
        });
    }
    s.finish_scene();
}

/// Interrupted thread whose queue is held until release or the next input.
pub(super) fn queue_held(s: &mut Desktop) {
    seed_populated(s);
    if let Some(state) = &mut s.model.cache_mut().open_thread_mut(THREAD).state {
        state.status = ThreadStatus::Idle;
        state.queue = [
            "Run the export tests with CRLF input too.",
            "Then check the Markdown table alignment.",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, text)| QueuedInputSummary {
            run: RunId::from_u128(910 + index as u128),
            text: text.into(),
            attachments: 0,
        })
        .collect();
        state.held = true;
    }
    s.finish_scene();
}

/// Settled thread with a child subagent awaiting a question so both
/// bottom-of-chat status line families (`ThreadNow` + `ThreadStatusLine`)
/// render together.
pub(super) fn status_line(s: &mut Desktop) {
    seed_populated(s);
    let now = BASE_TS + 2 * 3_600_000;
    s.model.disclosure.tool_clock = now;
    if let Some(thread) = s.model.cache_mut().workspace.summary_mut(THREAD) {
        thread.shelf = Shelf::Settled;
        thread.lifecycle.standing = Standing::Settled { at: BASE_TS };
    }
    if let Some(mut child) = s.model.cache().summary(THREAD).cloned() {
        child.id = ThreadId::from_u128(99);
        child.title = "Verify release build".into();
        child.parent = Some(THREAD);
        child.shelf = Shelf::Working;
        child.lifecycle.standing = Standing::Open;
        child.attention = Some(Attention::Question);
        let mut threads: Vec<_> = s.model.cache().threads().cloned().collect();
        threads.push(child);
        s.model.cache_mut().set_threads(threads);
    }
    s.finish_scene();
}

/// Showcases clickable inline entity pills in user prompts (`^` model + `&`
/// thread/task) and assistant prose (`viz://thread/...`,
/// `viz://thread/...#ent_...`, `viz://task/...`, `viz://project/...`, bare
/// `thr_...`/`tsk_...` IDs, exact single-ID code spans, and untouched fenced
/// code blocks).
pub(super) fn entities(s: &mut Desktop) {
    seed_workspace(s);
    super::fixtures::clear_folds(&mut s.model, THREAD);
    s.model.disclosure.tool_clock = BASE_TS + 30_000;

    let other_thread = ThreadId::from_u128(10);
    let task_id = ThreadId::from_u128(0x0195_a8c0_6b1e_7c42_9a3d_5f0e_8b7c_1d2a);
    let entry_id = EntryId::from_u128(0x0195_a8c0_7777_7c42_9a3d_5f0e_8b7c_1d2c);
    let project_id = ProjectId::from_u128(1);

    s.model
        .cache_mut()
        .workspace
        .set_children(vec![ChildThread {
            id: other_thread,
            parent: THREAD,
            environment: "local".into(),
            started: true,
            run: None,
            legacy_task_ids: Vec::new(),
            title: "Audit markdown CRLF line endings".into(),
            status: RunStatus::Completed,
            reachable: true,
            result: Some("All fixtures passed.".into()),
            error: None,
        }]);

    let assistant_prose = format!(
        "I reviewed the prior context in viz://thread/{other_thread} and the specific entry at viz://thread/{other_thread}#{entry_id}.\n\n\
         The delegated check {task_id} finished cleanly for project `{project_id}` while matching the spec in [markdown.rs](file:///work/workbench/crates/export/src/markdown.rs#L12-L24).\n\n\
         You can also jump directly to `{other_thread}` or compare with viz://model/claude/claude-opus-4-7?thinking=high.\n\n\
         ```rust\n\
         let raw = \"{other_thread}\";\n\
         let uri = \"viz://task/{task_id}\";\n\
         ```"
    );

    let entries = vec![
        EntryData::Prompt {
            prompt: Prompt {
                text: "Compare [&Audit markdown CRLF line endings](ref:0) with [^Claude Opus 4.7 · High](ref:1) inside [@markdown.rs](ref:2).".into(),
                refs: vec![
                    PromptRef::Thread { thread: task_id },
                    PromptRef::Model {
                        harness: Some("claude".into()),
                        model: "claude-opus-4-7".into(),
                        thinking: Some("high".into()),
                    },
                    PromptRef::File {
                        path: "crates/export/src/markdown.rs".into(),
                        directory: false,
                    },
                ],
            },
        },
        timed_text("1:1", &assistant_prose, false, BASE_TS, BASE_TS + 2_400),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), Some(usage(3_120, 480, 0.04)), None),
    ];

    s.model.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
    s.finish_scene();
}

fn seed_populated(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    super::fixtures::clear_folds(m, THREAD);
    m.disclosure.tool_clock = BASE_TS + 60_000;
    if let Some(thread) = m.cache_mut().workspace.summary_mut(THREAD) {
        thread.model = Some("Claude Opus 4.7".into());
    }
    let mut entries = populated_turn_one();
    entries.extend(populated_turn_two());
    m.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
}

fn populated_turn_one() -> Vec<EntryData> {
    let long_prompt = "Please also verify every edge case in the export pipeline:\n\
        1. Trailing CRLF preservation across Windows-authored documents.\n\
        2. Nested fenced code blocks containing triple backticks inside four-backtick fences.\n\
        3. Borderless GFM tables with alignment markers (`:---`, `:---:`, `---:`).\n\
        4. Empty frontmatter blocks and UTF-8 BOM handling at byte offset zero.\n\
        5. Multi-byte grapheme clusters in heading anchors and footnote references.\n\
        6. Inline code spans containing escaped pipes inside Markdown table cells.\n\
        7. Long unbreakable URLs inside blockquote callouts.\n\
        8. Deterministic output across macOS, Linux, and headless snapshot runs.\n\
        9. Preserve existing file permissions when writing atomic temp files.";

    vec![
        EntryData::Prompt {
            prompt: viz_client::protocol::Prompt::new(long_prompt),
        },
        timed_tool(
            "cmd-check",
            "Run verification",
            preview_command("cargo clippy --workspace -- -D warnings", None),
            Some("Finished dev profile in 3.2s"),
            Vec::new(),
            BASE_TS,
            BASE_TS + 5_200,
        ),
        timed_text(
            "1:1",
            "All nine edge cases are covered and the workspace builds cleanly with zero warnings.",
            false,
            BASE_TS + 5_200,
            BASE_TS + 6_000,
        ),
        run_end(
            Some(viz_client::protocol::StopReason::EndTurn),
            Some(usage(4_210, 620, 0.04)),
            None,
        ),
    ]
}

fn populated_turn_two() -> Vec<EntryData> {
    let table_and_code = "Updated the export pipeline and verified all line-ending modes.\n\n\
        | Format | Trailing newline | Line endings | Status |\n\
        | :--- | :--- | :--- | :--- |\n\
        | CommonMark | Preserved | LF / CRLF | Passing |\n\
        | GFM Table | Preserved | LF | Passing |\n\
        | Frontmatter | Normalized | Source | Passing |\n\n\
        ```rust\n\
        pub fn join_blocks(blocks: &[Block], ending: LineEnding) -> String {\n\
            let sep = ending.repeat(2);\n\
            format!(\"{}{}\", blocks.join(&sep), ending.as_str())\n\
        }\n\
        ```\n\n\
        The helper stays allocation-minimal and preserves `ending` verbatim.";

    vec![
        EntryData::Prompt {
            prompt: Prompt {
                text: "Audit [@markdown.rs](ref:0) and add nested folder support for [#42](ref:1). See [export-spec.pdf](ref:2).".into(),
                refs: vec![
                    PromptRef::File { path: "crates/export/src/markdown.rs".into(), directory: false },
                    PromptRef::Link { uri: "https://example.invalid/issues/42".into(), name: "#42".into(), title: Some("Preserve final newline".into()) },
                    PromptRef::Attachment { id: "att-1".into(), name: "export-spec.pdf".into(), mime: "application/pdf".into() },
                ],
            },
        },
        prompt("Keep the public `join_blocks` signature unchanged if possible."),
        timed_tool(
            "read-1",
            "Read",
            preview_read("/work/workbench/crates/export/src/markdown.rs", None),
            None,
            Vec::new(),
            BASE_TS + 10_000,
            BASE_TS + 11_200,
        ),
        timed_tool(
            "edit-1",
            "Edit",
            preview_edit("/work/workbench/crates/export/src/markdown.rs"),
            Some("Updated 1 file."),
            vec![ToolContent::Diff(ToolDiff::new("/work/workbench/crates/export/src/markdown.rs".into(), Some("let body = blocks.join(\"\\n\\n\");\nbody\n".into()), "let sep = ending.repeat(2);\nlet body = blocks.join(&sep);\nformat!(\"{body}{}\", ending.as_str())\n".into(),))],
            BASE_TS + 11_500,
            BASE_TS + 14_100,
        ),
        timed_tool(
            "edit-2",
            "Edit",
            preview_edit("/work/workbench/crates/export/src/line_ending.rs"),
            Some("Created helper."),
            vec![ToolContent::Diff(ToolDiff::new("/work/workbench/crates/export/src/line_ending.rs".into(), None, "pub enum LineEnding { Lf, Crlf }\nimpl LineEnding {\n    pub fn as_str(&self) -> &'static str { match self { Self::Lf => \"\\n\", Self::Crlf => \"\\r\\n\" } }\n}\n".into(),))],
            BASE_TS + 14_200,
            BASE_TS + 16_300,
        ),
        timed_tool(
            "edit-3",
            "Edit",
            preview_edit("/work/workbench/Cargo.toml"),
            Some("Updated metadata."),
            vec![ToolContent::Diff(ToolDiff::new("/work/workbench/Cargo.toml".into(), Some("version = \"0.1.0\"\n".into()), "version = \"0.2.0\"\n".into(),))],
            BASE_TS + 16_400,
            BASE_TS + 18_100,
        ),
        timed_text(
            "2:1",
            table_and_code,
            false,
            BASE_TS + 18_100,
            BASE_TS + 19_400,
        ),
        run_end(Some(viz_client::protocol::StopReason::EndTurn), Some(usage(12_400, 1_850, 0.14)), None),
    ]
}

#[expect(
    clippy::too_many_lines,
    reason = "seeds every tool inspector variant in one deterministic timeline fixture"
)]
fn seed_expanded(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    super::fixtures::clear_folds(m, THREAD);
    m.disclosure.tool_clock = BASE_TS + 30_000;

    let ansi_out = "\x1b[1mrunning 4 checks\x1b[0m\n\
        \x1b[32m  ok\x1b[0m export::commonmark_roundtrip\n\
        \x1b[32m  ok\x1b[0m export::table_alignment\n\
        \x1b[33mwarn\x1b[0m export::bom_strip (deprecated flag)\n\
        \x1b[31mFAIL\x1b[0m export::crlf_trailing_newline\n\
        expected \"a\\r\\n\\r\\nb\\r\\n\", got \"a\\r\\n\\r\\nb\\n\"";

    let mut cmd_tool = preview_tool(
        "cmd-1",
        "Run export checks",
        preview_command("cargo check -p workbench --all-targets", None),
        ToolCallStatus::Completed,
    );
    cmd_tool.display_output = Some(ansi_out.into());
    cmd_tool.exit = Some(Exit {
        code: Some(101),
        signal: None,
    });
    cmd_tool.started_at = Some(BASE_TS + 3_000);
    cmd_tool.ended_at = Some(BASE_TS + 8_400);

    let mut search_tool = preview_tool(
        "search-1",
        "Search",
        ToolPayload::Search {
            query: Some("blocks.join".into()),
            matches: vec![
                SearchMatch::File {
                    target: preview_target(
                        "/work/workbench/src/export/markdown.rs",
                        Some((42, 42)),
                    ),
                    snippet: r#"let body = blocks.join("\n\n");"#.into(),
                },
                SearchMatch::File {
                    target: preview_target("/work/workbench/src/export/html.rs", Some((19, 19))),
                    snippet: r#"let out = blocks.join("\n");"#.into(),
                },
            ],
        },
        ToolCallStatus::Completed,
    );
    search_tool.started_at = Some(BASE_TS + 1_000);
    search_tool.ended_at = Some(BASE_TS + 1_400);

    let mut edit_tool = preview_tool(
        "edit-1",
        "Edit",
        preview_edit("/work/workbench/src/export/markdown.rs"),
        ToolCallStatus::Completed,
    );
    edit_tool.content = vec![ToolContent::Diff(ToolDiff::new("/work/workbench/src/export/markdown.rs".into(), Some("fn render(blocks: &[Block]) -> String {\n    blocks.join(\"\\n\\n\")\n}\n".into()), "fn render(blocks: &[Block], eol: &str) -> String {\n    let sep = format!(\"{eol}{eol}\");\n    format!(\"{}{eol}\", blocks.join(&sep))\n}\n".into(),))];
    edit_tool.started_at = Some(BASE_TS + 1_800);
    edit_tool.ended_at = Some(BASE_TS + 2_900);

    let mut mcp_tool = preview_tool(
        "mcp-1",
        "mcp__docs__lookup",
        ToolPayload::Mcp { summary: None },
        ToolCallStatus::Completed,
    );
    mcp_tool.name = Some("mcp__docs__lookup".into());
    mcp_tool.arguments =
        Some("{\n  \"section\": \"line-endings\",\n  \"spec\": \"CommonMark 0.31\"\n}".into());
    mcp_tool.display_output =
        Some("{\n  \"matched\": true,\n  \"rule\": \"Preserve source EOL sequences\"\n}".into());
    mcp_tool.started_at = Some(BASE_TS + 8_500);
    mcp_tool.ended_at = Some(BASE_TS + 9_200);

    let mut read_tool = preview_tool(
        "read-1",
        "Read File",
        preview_read(
            "/work/workbench/crates/viz-acp/src/prompt.rs",
            Some((6, 13)),
        ),
        ToolCallStatus::Completed,
    );
    read_tool.started_at = Some(BASE_TS + 950);
    read_tool.ended_at = Some(BASE_TS + 1_000);

    let entries = [
        prompt("Fix CRLF preservation and inspect the failing check."),
        timed_text(
            "1:0",
            "Check where blocks are joined in `markdown.rs`. The literal `\\n\\n` hardcodes LF regardless of the source document's line ending.",
            true,
            BASE_TS,
            BASE_TS + 11_000,
        ),
        preview_tool_entry(read_tool),
        preview_tool_entry(search_tool),
        timed_text(
            "1:2",
            "I found where `blocks.join(\"\\n\\n\")` hardcodes LF in `src/export/markdown.rs`. I'll parameterize the line ending and run `cargo check`.",
            false,
            BASE_TS + 11_800,
            BASE_TS + 12_400,
        ),
        preview_tool_entry(edit_tool),
        preview_tool_entry(cmd_tool),
        preview_tool_entry(mcp_tool),
        timed_text(
            "1:5",
            "Found the trailing-newline mismatch in `export::crlf_trailing_newline`; applying the final separator fix next.",
            false,
            BASE_TS + 19_400,
            BASE_TS + 20_100,
        ),
        run_end(
            Some(viz_client::protocol::StopReason::EndTurn),
            Some(usage(8_300, 1_120, 0.09)),
            None,
        ),
    ];

    m.cache_mut().open_thread_mut(THREAD).transcript = preview_thread(entries, None);
    for key in [
        "turn-e1-0-fold",
        "turn-e1-0-wg-0",
        "turn-e1-0-wg-1",
        "1:0",
        "acp-1-search-1",
        "acp-1-edit-1",
        "acp-1-cmd-1",
        "acp-1-mcp-1",
    ] {
        m.set_fold(Some(THREAD), key.into(), true);
    }
}

fn seed_working(s: &mut Desktop) {
    seed_workspace(s);
    let m = &mut s.model;
    super::fixtures::clear_folds(m, THREAD);
    let now = now_ms();
    let start = now - 14_000;
    m.disclosure.tool_clock = now;

    let live = working_live_turn(start, now);
    let mut transcript = preview_thread(working_committed_entries(start), None);
    transcript.sync_acp(Some(&live));

    let open = m.cache_mut().open_thread_mut(THREAD);
    open.transcript = transcript;
    if let Some(state) = &mut open.state {
        state.status = ThreadStatus::Working;
        state.live = Some(live);
    }
    m.set_fold(Some(THREAD), "acp-1-run-live".into(), true);
}

fn working_live_turn(start: i64, now: i64) -> LiveTurn {
    let mut running_cmd = preview_tool(
        "run-live",
        "Run build",
        preview_command("cargo clippy --workspace --all-targets", Some(60_000)),
        ToolCallStatus::InProgress,
    );
    running_cmd.display_output = Some(
        "\x1b[32m   Compiling\x1b[0m viz-protocol v0.1.0\n\
         \x1b[32m   Compiling\x1b[0m viz-client v0.1.0\n\
         \x1b[36m    Checking\x1b[0m viz-desktop v0.1.0"
            .into(),
    );
    running_cmd.started_at = Some(start + 2_000);

    LiveTurn {
        turn: "1".into(),
        entries: vec![
            TranscriptEntry {
                key: "1:5".into(),
                order: 5,
                body: Body::Thought(Segment {
                    text: "Verifying that the timeline projection keeps live active work rows visible while earlier read steps fold cleanly under the working header.".into(),
                    message: "1:5".into(),
                    started_at: Some(start + 1_500),
                    ended_at: Some(now),
                }),
            },
            TranscriptEntry {
                key: "1:6".into(),
                order: 6,
                body: Body::Tool(Box::new(running_cmd)),
            },
            TranscriptEntry {
                key: "1:7".into(),
                order: 7,
                body: Body::Text(Segment {
                    text: "Compiling the workspace to verify every timeline module passes strict clippy lints".into(),
                    message: "1:7".into(),
                    started_at: Some(start + 12_000),
                    ended_at: Some(now),
                }),
            },
        ],
    }
}

fn working_committed_entries(start: i64) -> Vec<EntryData> {
    vec![
        prompt("Rebuild the timeline view and verify strict clippy passes."),
        timed_tool(
            "r1",
            "Read",
            preview_read("/work/workbench/src/main.rs", None),
            None,
            Vec::new(),
            start,
            start + 300,
        ),
        timed_tool(
            "r2",
            "Read",
            preview_read("/work/workbench/src/shell.rs", None),
            None,
            Vec::new(),
            start + 300,
            start + 600,
        ),
        timed_tool(
            "r3",
            "Read",
            preview_read("/work/workbench/src/model/mod.rs", None),
            None,
            Vec::new(),
            start + 600,
            start + 900,
        ),
        timed_tool(
            "r4",
            "Read",
            preview_read("/work/workbench/src/ui/mod.rs", None),
            None,
            Vec::new(),
            start + 900,
            start + 1_200,
        ),
    ]
}

fn timed_tool(
    id: &str,
    title: &str,
    payload: ToolPayload,
    output: Option<&str>,
    content: Vec<ToolContent>,
    started_at: i64,
    ended_at: i64,
) -> EntryData {
    let mut tool = preview_tool(id, title, payload, ToolCallStatus::Completed);
    tool.display_output = output.map(str::to_owned);
    tool.content = content;
    tool.started_at = Some(started_at);
    tool.ended_at = Some(ended_at);
    preview_tool_entry(tool)
}

pub(super) fn timed_text(
    key: &str,
    body: &str,
    thought: bool,
    started_at: i64,
    ended_at: i64,
) -> EntryData {
    let mut entry = preview_text(key, body, thought);
    match &mut entry.body {
        Body::Text(seg) | Body::Thought(seg) => {
            seg.started_at = Some(started_at);
            seg.ended_at = Some(ended_at);
        }
        _ => {}
    }
    EntryData::Transcript(entry)
}

pub(super) fn usage(input_tokens: u64, output_tokens: u64, usd: f64) -> TurnUsage {
    TurnUsage {
        context: None,
        cost: serde_json::Number::from_f64(usd).map(|amount| UsageCost {
            currency: "USD".into(),
            amount,
        }),
        tokens: Some(TurnTokens {
            total_tokens: input_tokens + output_tokens,
            input_tokens,
            output_tokens,
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
        }),
    }
}

pub(super) fn run_end(
    stop_reason: Option<viz_client::protocol::StopReason>,
    usage: Option<TurnUsage>,
    error: Option<&str>,
) -> EntryData {
    EntryData::Run(RunEnd {
        usage,
        stop_reason,
        error: error.map(str::to_owned),
        failure: None,
        answer: None,
    })
}
