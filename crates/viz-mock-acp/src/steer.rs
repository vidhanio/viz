//! Tool-safe steering and plan-boundary mock scenarios.

use std::{fs, path::Path, time::Duration};

use agent_client_protocol_schema::v1::{
    Error, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionId, SessionUpdate, ToolCall,
    ToolCallStatus, ToolCallUpdateFields, ToolKind,
};
use serde_json::json;

use crate::{
    rpc::{Connection, PollOutcome},
    tools::{send_prose, send_tool_call, send_tool_update, text_content},
};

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
    let cancels = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
    write_cancel_count(gate, cancels)?;
    send_prose(conn, session, "steer cancelled after tool")?;
    Ok(())
}

fn write_marker(path: &str) -> Result<(), Error> {
    fs::write(path, "").map_err(|error| Error::new(-32603, format!("write marker {path}: {error}")))
}

fn write_cancel_count(gate: &str, count: u64) -> Result<(), Error> {
    fs::write(format!("{gate}.cancels"), format!("{count}\n"))
        .map_err(|error| Error::new(-32603, format!("write cancel count: {error}")))
}

fn wait_file_or_cancel(
    conn: &mut Connection,
    session: &SessionId,
    path: &str,
    early_cancel: &str,
) -> Result<bool, Error> {
    while !Path::new(path).exists() {
        match conn.poll_message(Duration::from_millis(10), session)? {
            PollOutcome::Cancelled => {
                write_marker(early_cancel)?;
                return Ok(false);
            }
            PollOutcome::Eof => {
                return Err(Error::new(
                    -32603,
                    format!("stdin closed while waiting for {path}"),
                ));
            }
            PollOutcome::Message | PollOutcome::Timeout => {}
        }
    }
    Ok(true)
}

/// Opens two overlapping running tools and only completes them when the test
/// releases their gates.
pub fn report_steer_tools(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    for (id, title) in [("steer-a", "Tool A"), ("steer-b", "Tool B")] {
        send_tool_call(
            conn,
            session,
            ToolCall::new(id, title)
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress),
        )?;
    }
    write_marker(&format!("{gate}.tools_open"))?;
    let early = format!("{gate}.early_cancel");
    if !wait_file_or_cancel(conn, session, &format!("{gate}.a_done"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "steer-a",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("a done")]),
    )?;
    if !wait_file_or_cancel(conn, session, &format!("{gate}.b_done"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "steer-b",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("b done")]),
    )?;
    let cancels = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
    write_cancel_count(gate, cancels)?;
    send_prose(conn, session, "steer cancelled after tools")?;
    Ok(())
}

/// Completes Tool A and immediately starts Tool B in one wire-order burst.
pub fn report_steer_consecutive(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("consecutive-a", "Consecutive A")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    write_marker(&format!("{gate}.a_open"))?;
    let early = format!("{gate}.early_cancel");
    if !wait_file_or_cancel(conn, session, &format!("{gate}.start_b"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "consecutive-a",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("a done")]),
    )?;
    send_tool_call(
        conn,
        session,
        ToolCall::new("consecutive-b", "Consecutive B")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    if !wait_file_or_cancel(conn, session, &format!("{gate}.b_done"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "consecutive-b",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("b done")]),
    )?;
    let cancels = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
    write_cancel_count(gate, cancels)?;
    send_prose(conn, session, "steer cancelled after consecutive tools")?;
    Ok(())
}

/// Opens a running tool, asks a form, and completes the tool only after the
/// gate.
pub fn report_steer_form_tool(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("steer-form", "Form tool")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    write_marker(&format!("{gate}.tool_open"))?;
    let outcome =
        crate::forms::question_outcome(conn, session, "steer-form", crate::forms::Withdraw::None)?;
    if outcome.cancelled {
        write_marker(&format!("{gate}.early_cancel"))?;
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    let early = format!("{gate}.early_cancel");
    if !wait_file_or_cancel(conn, session, gate, &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "steer-form",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("form tool done")]),
    )?;
    let cancels = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
    write_cancel_count(gate, cancels)?;
    send_prose(conn, session, "steer cancelled after form tool")?;
    Ok(())
}

/// Opens Tool A, then authorizes Tool B via `session/request_permission`
/// after the client arms a tool-safe cancel, and only completes Tool B after
/// its own gate.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered fixture scenario drives refusal, permission authorization, and completion gates"
)]
pub fn report_steer_permission_tool(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("steer-a", "Tool A")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    write_marker(&format!("{gate}.a_open"))?;
    let early = format!("{gate}.early_cancel");
    if !wait_file_or_cancel(conn, session, &format!("{gate}.start_b"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    let tool_call = agent_client_protocol_schema::v1::ToolCallUpdate::new(
        "steer-b",
        ToolCallUpdateFields::new()
            .title("Tool B")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress)
            .raw_input(json!({"command": "echo b"})),
    );
    let outcome = crate::forms::permission_outcome(
        conn,
        session,
        "steer-permission-b",
        crate::forms::allow_once_options(),
        tool_call,
    )?;
    if outcome.cancelled {
        write_marker(&early)?;
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    write_marker(&format!("{gate}.b_authorized"))?;
    if !wait_file_or_cancel(conn, session, &format!("{gate}.a_done"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "steer-a",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("a done")]),
    )?;
    write_marker(&format!("{gate}.a_completed"))?;
    if !wait_file_or_cancel(conn, session, &format!("{gate}.b_done"), &early)? {
        send_prose(conn, session, "early cancel")?;
        return Ok(());
    }
    send_tool_update(
        conn,
        session,
        "steer-b",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![text_content("b done")]),
    )?;
    let cancels = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
    write_cancel_count(gate, cancels)?;
    send_prose(conn, session, "steer cancelled after permission tool")?;
    Ok(())
}

/// Opens a running tool, then crashes as soon as the test touches the gate.
pub fn report_steer_crash(
    conn: &mut Connection,
    session: &SessionId,
    gate: &str,
) -> Result<(), Error> {
    send_tool_call(
        conn,
        session,
        ToolCall::new("steer-crash", "Crash tool")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress),
    )?;
    write_marker(&format!("{gate}.tool_open"))?;
    let early = format!("{gate}.early_cancel");
    while !Path::new(gate).exists() {
        match conn.poll_message(Duration::from_millis(10), session)? {
            PollOutcome::Cancelled => {
                write_marker(&early)?;
                send_prose(conn, session, "early cancel")?;
                return Ok(());
            }
            PollOutcome::Eof => {
                return Err(Error::new(
                    -32603,
                    format!("stdin closed while waiting for crash gate {gate}"),
                ));
            }
            PollOutcome::Message | PollOutcome::Timeout => {}
        }
    }
    std::process::exit(3);
}

/// Emits prose before and after a plan update to verify block boundaries.
pub fn report_plan_interleave(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    send_prose(conn, session, "before")?;
    conn.send_update(
        session,
        SessionUpdate::Plan(Plan::new(vec![PlanEntry::new(
            "step",
            PlanEntryPriority::Medium,
            PlanEntryStatus::InProgress,
        )])),
    )?;
    send_prose(conn, session, "after")
}

/// Emits an empty plan update.
pub fn report_empty_plan(conn: &mut Connection, session: &SessionId) -> Result<(), Error> {
    conn.send_update(session, SessionUpdate::Plan(Plan::new(Vec::new())))
}
