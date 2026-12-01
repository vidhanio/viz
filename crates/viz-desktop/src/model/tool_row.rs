//! Projects normalized tool records into timeline rows.

use viz_client::{
    present::{TOOL_DETAIL_CHARS, ToolAction, first_line_truncated},
    protocol::{ToolCall, ToolCallStatus, ToolPayload},
};

use super::transcript::{ToolBadge, ToolRow};

/// Projects a normalized call into a timeline row.
pub(super) fn project_tool(turn: Option<&str>, record: &ToolCall, hydrated: bool) -> ToolRow {
    let action = ToolAction::from_payload(&record.payload);
    let (detail, input, timeout_ms) = match &record.payload {
        ToolPayload::Execute {
            command,
            timeout_ms,
        } => (command.as_deref(), command.clone(), *timeout_ms),
        ToolPayload::Read { .. } | ToolPayload::Edit { .. } => (None, None, None),
        ToolPayload::Search { query, .. } => (query.as_deref(), None, None),
        ToolPayload::Fetch { url, .. } => (url.as_deref(), None, None),
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => {
            (summary.as_deref(), None, None)
        }
    };
    let target = record.payload.targets().first();
    let summary = first_line_truncated(
        detail
            .or_else(|| target.map(|target| target.path.as_str()))
            .or_else(|| (record.title != record.id).then_some(record.title.as_str()))
            .unwrap_or_default(),
        TOOL_DETAIL_CHARS,
    );
    let output = if hydrated {
        record.full_output_text()
    } else {
        record.output_text()
    }
    .unwrap_or_default();
    let trimmed_output = output.trim();
    let output_is_json = trimmed_output.starts_with(['{', '['])
        && serde_json::from_str::<serde_json::Value>(trimmed_output).is_ok();
    let exit = record.exit.as_ref().or_else(|| {
        record
            .terminals
            .iter()
            .rev()
            .find_map(|terminal| terminal.exit.as_ref())
    });
    let exit_code = exit
        .and_then(|exit| exit.code)
        .and_then(|code| i32::try_from(code).ok());
    let exit_signal = exit.and_then(|exit| exit.signal.clone());
    let terminal_truncated = record.terminals.iter().any(|terminal| terminal.truncated);
    let status = match record.status {
        ToolCallStatus::Pending => ToolBadge::Pending,
        ToolCallStatus::InProgress => ToolBadge::Running,
        ToolCallStatus::Completed if exit_code.is_some_and(|code| code != 0) => ToolBadge::Failed,
        ToolCallStatus::Completed => ToolBadge::Done,
        ToolCallStatus::Failed => ToolBadge::Failed,
    };
    ToolRow {
        key: format!("acp-{}-{}", turn.unwrap_or_default(), record.id),
        entry: None,
        name: record
            .name
            .clone()
            .or_else(|| record.kind.clone())
            .unwrap_or_else(|| "tool".into()),
        action,
        target: record.payload.targets().first().cloned(),
        summary,
        input,
        timeout_ms,
        status,
        exit_code,
        exit_signal,
        output,
        output_is_json,
        terminal_truncated,
        full: None,
        record: record.clone(),
    }
}
