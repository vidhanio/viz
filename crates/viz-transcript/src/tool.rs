//! Projects normalized wire tool records into [`ToolRow`]s.

use viz_protocol::{ToolCall, ToolCallStatus, ToolPayload};

use super::{EntryProvenance, ToolBadge, ToolRow};
use crate::present::{TOOL_DETAIL_CHARS, ToolAction, first_line_truncated};

/// Projects a normalized call into a timeline row.
pub fn project_tool(turn: Option<&str>, record: &ToolCall, provenance: EntryProvenance) -> ToolRow {
    let action = ToolAction::from_payload(&record.payload);
    let detail = payload_detail(&record.payload);
    let target = record.payload.targets().first();
    let summary = first_line_truncated(
        detail
            .summary
            .or_else(|| target.map(|target| target.path.as_str()))
            .or_else(|| (record.title != record.id).then_some(record.title.as_str()))
            .unwrap_or_default(),
        TOOL_DETAIL_CHARS,
    );
    let (output, output_is_json) = output_and_json(record, provenance);
    let exit = record.exit_status();
    let exit_code = exit
        .and_then(|exit| exit.code)
        .and_then(|code| i32::try_from(code).ok());
    let exit_signal = exit.and_then(|exit| exit.signal.clone());
    let terminal_truncated = record.terminals.iter().any(|terminal| terminal.truncated);
    ToolRow {
        key: format!("acp-{}-{}", turn.unwrap_or_default(), record.id),
        provenance,
        name: record
            .name
            .clone()
            .or_else(|| record.kind.clone())
            .unwrap_or_else(|| "tool".into()),
        action,
        target: target.cloned(),
        summary,
        input: detail.input,
        timeout_ms: detail.timeout_ms,
        status: tool_status(record.status, exit_code),
        exit_code,
        exit_signal,
        output,
        output_is_json,
        terminal_truncated,
        record: record.clone(),
    }
}

struct PayloadDetail<'a> {
    summary: Option<&'a str>,
    input: Option<String>,
    timeout_ms: Option<u64>,
}

fn payload_detail(payload: &ToolPayload) -> PayloadDetail<'_> {
    match payload {
        ToolPayload::Execute {
            command,
            timeout_ms,
        } => PayloadDetail {
            summary: command.as_deref(),
            input: command.clone(),
            timeout_ms: *timeout_ms,
        },
        ToolPayload::Read { .. } | ToolPayload::Edit { .. } => PayloadDetail {
            summary: None,
            input: None,
            timeout_ms: None,
        },
        ToolPayload::Search { query, .. } => PayloadDetail {
            summary: query.as_deref(),
            input: None,
            timeout_ms: None,
        },
        ToolPayload::Fetch { url, .. } => PayloadDetail {
            summary: url.as_deref(),
            input: None,
            timeout_ms: None,
        },
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => PayloadDetail {
            summary: summary.as_deref(),
            input: None,
            timeout_ms: None,
        },
    }
}

fn output_and_json(record: &ToolCall, provenance: EntryProvenance) -> (String, bool) {
    let output = match provenance {
        EntryProvenance::Stored {
            full_bytes: None, ..
        } => record.full_output_text(),
        EntryProvenance::Live
        | EntryProvenance::Stored {
            full_bytes: Some(_),
            ..
        } => record.output_text(),
    }
    .unwrap_or_default();
    let trimmed = output.trim();
    let is_json = trimmed.starts_with(['{', '['])
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok();
    (output, is_json)
}

pub fn tool_status(status: ToolCallStatus, exit_code: Option<i32>) -> ToolBadge {
    match status {
        ToolCallStatus::Pending => ToolBadge::Pending,
        ToolCallStatus::InProgress => ToolBadge::Running,
        ToolCallStatus::Completed if exit_code.is_some_and(|code| code != 0) => ToolBadge::Failed,
        ToolCallStatus::Completed => ToolBadge::Done,
        ToolCallStatus::Failed => ToolBadge::Failed,
    }
}
