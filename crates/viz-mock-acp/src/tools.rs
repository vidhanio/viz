//! Tool-call, content, and streaming updates reported by the mock harness.

use std::{fs, path::Path, thread, time::Duration};

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandsUpdate, CompactionStatus, CompactionUpdate, Content,
    ContentBlock, ContentChunk, Diff, Error, Notice, NoticeSeverity, Plan, PlanEntry,
    PlanEntryPriority, PlanEntryStatus, SessionId, SessionUpdate, Terminal, TextContent, ToolCall,
    ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use serde_json::{Value, json};

use crate::rpc::{Connection, PollOutcome};

/// Blocks like a long command that ignores cancellation: writes
/// `<path>.started`, then waits until the test creates `path`.
///
/// Cancellation notifications are deliberately ignored while holding, while
/// stdin EOF ends the wait instead of hanging forever.
///
/// # Errors
///
/// Returns an internal error when stdin closes or polling fails.
pub fn hold(conn: &mut Connection, path: &str) -> Result<(), Error> {
    drop(fs::write(format!("{path}.started"), ""));
    while !Path::new(path).exists() {
        match conn.poll_ignoring_cancel(Duration::from_millis(10))? {
            PollOutcome::Eof => {
                return Err(Error::new(
                    -32603,
                    format!("stdin closed while waiting for gate {path}"),
                ));
            }
            PollOutcome::Message | PollOutcome::Cancelled | PollOutcome::Timeout => {}
        }
    }
    Ok(())
}

fn text_content(text: impl Into<String>) -> ToolCallContent {
    ToolCallContent::Content(Content::new(ContentBlock::Text(TextContent::new(text))))
}

fn send_tool_call(conn: &mut Connection, session: &SessionId, call: ToolCall) -> Result<(), Error> {
    conn.send_update(session, SessionUpdate::ToolCall(call))
}

fn send_tool_update(
    conn: &mut Connection,
    session: &SessionId,
    id: &str,
    fields: ToolCallUpdateFields,
) -> Result<(), Error> {
    conn.send_update(
        session,
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_owned(), fields)),
    )
}

/// Reports one tool call that succeeds and one that fails.
pub fn report_simple_tools(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    for (id, command, status, output) in [
        ("fixture-ok", "echo hi", ToolCallStatus::Completed, "hi"),
        (
            "fixture-fail",
            "false",
            ToolCallStatus::Failed,
            "exit status 1",
        ),
    ] {
        send_tool_call(
            conn,
            session,
            ToolCall::new(id, command)
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Pending)
                .raw_input(json!({"command": command})),
        )?;
        send_tool_update(
            conn,
            session,
            id,
            ToolCallUpdateFields::new()
                .status(status)
                .content(vec![text_content(output)]),
        )?;
    }
    Ok(())
}

struct KindCall {
    id: &'static str,
    title: &'static str,
    name: Option<&'static str>,
    kind: ToolKind,
    input: Option<Value>,
    content: Vec<ToolCallContent>,
    output: &'static str,
}

const fn call(
    id: &'static str,
    title: &'static str,
    kind: ToolKind,
    input: Option<Value>,
    output: &'static str,
) -> KindCall {
    KindCall {
        id,
        title,
        name: None,
        kind,
        input,
        content: Vec::new(),
        output,
    }
}

impl KindCall {
    const fn named(mut self, name: &'static str) -> Self {
        self.name = Some(name);
        self
    }

    fn terminal(mut self, terminal_id: &str) -> Self {
        self.content = vec![ToolCallContent::Terminal(Terminal::new(
            terminal_id.to_owned(),
        ))];
        self
    }
}

/// Reports the tool-call shapes the configured harnesses send.
#[expect(
    clippy::too_many_lines,
    reason = "one readable table enumerates every harness tool-call shape"
)]
pub fn report_tool_kinds(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    let calls = vec![
        call(
            "dsh-bash",
            "bash",
            ToolKind::Other,
            Some(json!({"description": "Echo", "command": "echo dsh"})),
            "dsh",
        ),
        call(
            "dsh-edit",
            "edit",
            ToolKind::Other,
            Some(json!({
                "file_path": "src/lib.rs",
                "old_string": "let old = 1;",
                "new_string": "let new = 2;",
            })),
            "updated",
        ),
        call(
            "dsh-write",
            "write",
            ToolKind::Other,
            Some(json!({"file_path": "notes.txt", "content": "hello\n"})),
            "wrote",
        ),
        call(
            "dsh-read",
            "read",
            ToolKind::Other,
            Some(json!({"file_path": "src/lib.rs", "offset": 1, "limit": 20})),
            "1: ...",
        ),
        call(
            "dsh-grep",
            "grep",
            ToolKind::Other,
            Some(json!({"pattern": "TODO", "path": "src"})),
            "src/main.rs:1: TODO",
        ),
        call(
            "dsh-search",
            "web_search",
            ToolKind::Other,
            Some(json!({"queries": ["acp tool calls"]})),
            "results",
        ),
        call(
            "dsh-fetch",
            "web_fetch",
            ToolKind::Other,
            Some(json!({"url": "https://example.com"})),
            "page",
        ),
        call(
            "dsh-todo",
            "todo_write",
            ToolKind::Other,
            Some(json!({"todos": [{"content": "plan", "status": "in_progress"}]})),
            "ok",
        ),
        call(
            "dsh-view",
            "str_replace_editor",
            ToolKind::Other,
            Some(json!({"command": "view", "path": "README.md"})),
            "readme",
        ),
        call(
            "dsh-replace",
            "str_replace_editor",
            ToolKind::Other,
            Some(json!({
                "command": "str_replace",
                "path": "README.md",
                "old_str": "before",
                "new_str": "after",
            })),
            "replaced",
        ),
        call(
            "dsh-create",
            "str_replace_editor",
            ToolKind::Other,
            Some(json!({
                "command": "create",
                "path": "NEW.md",
                "file_text": "fresh",
            })),
            "created",
        ),
        call(
            "pi-bash",
            "echo from pi",
            ToolKind::Execute,
            None,
            "from pi",
        )
        .terminal("pi-bash"),
        call(
            "claude-bash",
            "bash",
            ToolKind::Other,
            Some(json!({"command": "ls"})),
            "error",
        )
        .named("bash"),
        call(
            "claude-search",
            "Search \"rust\"",
            ToolKind::Fetch,
            Some(json!({"query": "rust", "mode": "standard"})),
            "results",
        )
        .named("WebSearch"),
        call(
            "claude-write",
            "Write out.txt",
            ToolKind::Edit,
            Some(json!({"file_path": "out.txt", "content": "written"})),
            "wrote",
        )
        .named("Write"),
        call(
            "agy-command",
            "echo from agy",
            ToolKind::Execute,
            Some(json!({
                "CommandLine": "echo from agy",
                "WaitMsBeforeAsync": 5000,
                "toolSummary": "Echo",
            })),
            "from agy",
        )
        .named("run_command"),
        call(
            "agy-read",
            "File README.md",
            ToolKind::Read,
            Some(json!({"Path": "README.md", "StartLine": 1, "EndLine": 10})),
            "readme",
        )
        .named("read_file"),
        call(
            "agy-steps",
            "Run update_steps",
            ToolKind::Other,
            Some(json!({"steps": [{"status": "in_progress", "title": "step"}]})),
            "ok",
        )
        .named("update_steps"),
        call(
            "omp-todo",
            "todo: list",
            ToolKind::Think,
            Some(json!({"op": "list"})),
            "ok",
        )
        .named("todo"),
        call(
            "omp-search",
            "web_search: rust",
            ToolKind::Fetch,
            Some(json!({"query": "rust"})),
            "results",
        )
        .named("web_search"),
        call(
            "concrete-fetch",
            "lookup",
            ToolKind::Fetch,
            Some(json!({"query": "rust"})),
            "page",
        ),
        call(
            "concrete-delete",
            "Delete file",
            ToolKind::Delete,
            Some(json!({"path": "x.txt", "content": "old"})),
            "ok",
        ),
        call(
            "concrete-move",
            "Move file",
            ToolKind::Move,
            Some(json!({"file_path": "old.txt", "content": "contents"})),
            "ok",
        )
        .named("write"),
        call(
            "descriptive-execute",
            "Run project tests",
            ToolKind::Execute,
            None,
            "done",
        ),
        call(
            "terminal-description",
            "Run project checks",
            ToolKind::Execute,
            None,
            "done",
        )
        .terminal("terminal-description"),
        call(
            "unknown-command",
            "run",
            ToolKind::Other,
            Some(json!({"cmd": "echo via cmd"})),
            "cmd",
        ),
        call(
            "unknown-edit",
            "mutate",
            ToolKind::Other,
            Some(json!({
                "file_path": "x.rs",
                "old_string": "a",
                "new_string": "b",
            })),
            "ok",
        ),
    ];
    for entry in calls {
        let mut report = ToolCall::new(entry.id, entry.title)
            .kind(entry.kind)
            .status(ToolCallStatus::InProgress);
        if let Some(name) = entry.name {
            report = report.name(name);
        }
        if let Some(input) = entry.input {
            report = report.raw_input(input);
        }
        if !entry.content.is_empty() {
            report = report.content(entry.content);
        }
        send_tool_call(conn, session, report)?;
        send_tool_update(
            conn,
            session,
            entry.id,
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![text_content(entry.output)]),
        )?;
    }
    Ok(())
}

/// Reports an edit whose ACP diff differs from its raw-input text.
pub fn report_native_diff(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("native-diff", "edit")
            .kind(ToolKind::Other)
            .status(ToolCallStatus::InProgress)
            .raw_input(json!({
                "file_path": "n.rs",
                "old_string": "stale old",
                "new_string": "stale new",
            }))
            .content(vec![ToolCallContent::Diff(
                Diff::new("n.rs", "native new").old_text("native old"),
            )]),
    )?;
    send_tool_update(
        conn,
        session,
        "native-diff",
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )
}

/// Reports a tool call whose title and raw input are updated in place.
pub fn report_search_update(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("search-update", "oldterm command")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress)
            .raw_input(json!({"command": "oldterm command"})),
    )?;
    send_tool_update(
        conn,
        session,
        "search-update",
        ToolCallUpdateFields::new()
            .title("newterm command")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"command": "newterm command"})),
    )
}

/// Reports a tool call whose title, input, and output all exceed the
/// control-plane entry budget, then waits for the test to release the turn.
pub fn report_big_tool(
    conn: &mut Connection,
    session: &SessionId,
    release: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("big-tool", "T".repeat(2 * 1024 * 1024))
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress)
            .locations(vec![ToolCallLocation::new("src/main.rs")])
            .raw_input(json!({"query": "Q".repeat(1024 * 1024)}))
            .content(vec![text_content("C".repeat(1024 * 1024))]),
    )?;
    hold(conn, release)?;
    send_tool_update(
        conn,
        session,
        "big-tool",
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )
}

/// Reports a huge diff, then a status-only update, then a small raw output.
pub fn report_big_diff(
    conn: &mut Connection,
    session: &SessionId,
    release: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("big-diff", "Edit big")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::InProgress)
            .content(vec![ToolCallContent::Diff(
                Diff::new("big.txt", "B".repeat(1024 * 1024)).old_text("A".repeat(1024 * 1024)),
            )]),
    )?;
    hold(conn, release)?;
    send_tool_update(
        conn,
        session,
        "big-diff",
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )?;
    hold(conn, &format!("{release}.raw"))?;
    send_tool_update(
        conn,
        session,
        "big-diff",
        ToolCallUpdateFields::new().raw_output(json!("small output")),
    )
}

/// Commits `count` completed tool calls carrying `size` bytes of output.
pub fn report_entries(
    conn: &mut Connection,
    session: &SessionId,
    count: usize,
    size: usize,
) -> Result<(), Error> {
    const MAX_ENTRIES: usize = 512;
    const MAX_ENTRY_BYTES: usize = 64 * 1024;
    if count > MAX_ENTRIES || size > MAX_ENTRY_BYTES {
        return Err(Error::new(
            -32602,
            format!(
                "entries payload exceeds fixture bounds ({MAX_ENTRIES} entries, {MAX_ENTRY_BYTES} bytes each)"
            ),
        ));
    }
    for step in 0..count {
        send_tool_call(
            conn,
            session,
            ToolCall::new(format!("entry-{step}"), format!("entry {step}"))
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Completed)
                .content(vec![text_content("x".repeat(size))]),
        )?;
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Streams `count` prose chunks, then reports one tool with oversized output
/// `count` times, then touches `done`.
pub fn flood(
    conn: &mut Connection,
    session: &SessionId,
    count: usize,
    done: &str,
) -> Result<(), Error> {
    const MAX_FLOOD_COUNT: usize = 256;
    if count > MAX_FLOOD_COUNT {
        return Err(Error::new(
            -32602,
            format!("flood count exceeds fixture bound ({MAX_FLOOD_COUNT})"),
        ));
    }
    for step in 0..count {
        conn.send_update(
            session,
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(format!("t{step} ")),
            ))),
        )?;
    }
    for step in 0..count {
        let status = if step == count - 1 {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::InProgress
        };
        let content = vec![text_content(format!("{step}:{}", "x".repeat(80 * 1024)))];
        if step == 0 {
            send_tool_call(
                conn,
                session,
                ToolCall::new("flood", "flood")
                    .kind(ToolKind::Execute)
                    .status(status)
                    .content(content),
            )?;
        } else {
            send_tool_update(
                conn,
                session,
                "flood",
                ToolCallUpdateFields::new()
                    .title("flood")
                    .kind(ToolKind::Execute)
                    .status(status)
                    .content(content),
            )?;
        }
    }
    fs::write(done, "").map_err(|error| Error::new(-32603, format!("write flood done: {error}")))
}

/// Reports an invalid image payload as completed tool output.
pub fn report_bad_image(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("fixture-image-bad", "Bad image output")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Completed)
            .content(vec![text_content(
                "data:image/png;base64,not-valid-base64!!!",
            )]),
    )
}

/// Emits a live fire-and-forget session notice.
pub fn emit_notice(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    conn.send_update(
        session,
        SessionUpdate::Notice(
            Notice::new(NoticeSeverity::Warning, "Rate headroom low")
                .description("Switching to slower tier soon"),
        ),
    )
}

/// Reports a completed compaction with a summary.
pub fn report_compaction(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    conn.send_update(
        session,
        SessionUpdate::CompactionUpdate(
            CompactionUpdate::new("compaction-1", CompactionStatus::Completed)
                .summary(vec![ContentBlock::Text(TextContent::new("kept the gist"))]),
        ),
    )
}

/// Opens a running tool call, waits for `gate` while asserting no cancel
/// arrived early, completes the call, then waits for the post-tool cancel.
pub fn report_steer_tool(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("steer-tool", "Steer tool")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    fs::write(format!("{gate}.tool_open"), "")
        .map_err(|error| Error::new(-32603, format!("write steer tool open gate: {error}")))?;
    while !Path::new(gate).exists() {
        match conn.poll_message(Duration::from_millis(10), session)? {
            PollOutcome::Cancelled => {
                fs::write(format!("{gate}.early_cancel"), "").map_err(|error| {
                    Error::new(-32603, format!("write early cancel marker: {error}"))
                })?;
                send_prose(conn, session, "early cancel")?;
                return Ok(());
            }
            PollOutcome::Eof => {
                return Err(Error::new(
                    -32603,
                    format!("stdin closed while waiting for steer tool gate {gate}"),
                ));
            }
            PollOutcome::Message | PollOutcome::Timeout => {}
        }
    }
    send_tool_update(
        conn,
        session,
        "steer-tool",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("done")]),
    )?;
    let _cancelled = conn.wait_cancel(session)?;
    send_prose(conn, session, "steer cancelled after tool")?;
    Ok(())
}

/// Emits two plan updates so the server reuses one plan entry within a turn.
pub fn report_plan(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    let first = Plan::new(vec![
        PlanEntry::new(
            "inspect",
            PlanEntryPriority::High,
            PlanEntryStatus::InProgress,
        ),
        PlanEntry::new("ship", PlanEntryPriority::Low, PlanEntryStatus::Pending),
    ]);
    conn.send_update(session, SessionUpdate::Plan(first))?;
    let second = Plan::new(vec![
        PlanEntry::new(
            "inspect",
            PlanEntryPriority::High,
            PlanEntryStatus::Completed,
        ),
        PlanEntry::new("ship", PlanEntryPriority::Low, PlanEntryStatus::Completed),
    ]);
    conn.send_update(session, SessionUpdate::Plan(second))
}

/// Reports the unfinished tool and plan left behind by a mixed turn.
pub fn report_mixed(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    for (kind, text) in [
        (true, "one "),
        (true, "two "),
        (false, "hmm"),
        (true, "three"),
    ] {
        let update = if kind {
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )))
        } else {
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )))
        };
        conn.send_update(session, update)?;
    }
    send_tool_call(
        conn,
        session,
        ToolCall::new("dangling", "never finishes")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    conn.send_update(
        session,
        SessionUpdate::Plan(Plan::new(vec![
            PlanEntry::new("start", PlanEntryPriority::High, PlanEntryStatus::Completed),
            PlanEntry::new(
                "finish",
                PlanEntryPriority::High,
                PlanEntryStatus::InProgress,
            ),
        ])),
    )
}

/// Reports an assistant prose chunk.
pub fn send_prose(conn: &mut Connection, session: &SessionId, text: &str) -> Result<(), Error> {
    conn.send_update(
        session,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            text,
        )))),
    )
}

/// Sends an available-commands update.
pub fn send_commands(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    conn.send_update(
        session,
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
            AvailableCommand::new("deploy", "Deploy fixture"),
            AvailableCommand::new("review", "Review fixture changes"),
        ])),
    )
}
