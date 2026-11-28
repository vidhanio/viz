//! Projects normalized tool records into timeline rows.

use viz_client::protocol::{FileOperation, ToolCall, ToolCallStatus, ToolPayload};

use super::{
    ToolAction,
    transcript::{ToolBadge, ToolRow},
};

const SUMMARY_CHARS: usize = 96;

/// Projects a normalized call into a timeline row.
pub(super) fn project_tool(turn: Option<&str>, record: &ToolCall, hydrated: bool) -> ToolRow {
    let (action, detail, input, timeout_ms) = match &record.payload {
        ToolPayload::Execute {
            command,
            timeout_ms,
        } => (
            ToolAction::Command,
            command.as_deref(),
            command.clone(),
            *timeout_ms,
        ),
        ToolPayload::Read { .. } => (ToolAction::Read, None, None, None),
        ToolPayload::Edit { operation, .. } => {
            let action = match operation {
                FileOperation::Write => ToolAction::Write,
                FileOperation::Edit => ToolAction::Edit,
                FileOperation::Delete => ToolAction::Delete,
                FileOperation::Move => ToolAction::Move,
            };
            (action, None, None, None)
        }
        ToolPayload::Search { query, .. } => (ToolAction::Search, query.as_deref(), None, None),
        ToolPayload::Fetch { url, .. } => (ToolAction::Fetch, url.as_deref(), None, None),
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => {
            (ToolAction::Other, summary.as_deref(), None, None)
        }
    };
    let target = record.payload.targets().first();
    let summary = first_line(
        detail
            .or_else(|| target.map(|target| target.path.as_str()))
            .or_else(|| (record.title != record.id).then_some(record.title.as_str()))
            .unwrap_or_default(),
        SUMMARY_CHARS,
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
        pending_input: (status == ToolBadge::Running)
            .then(|| record.raw_input.as_ref().map(serde_json::Value::to_string))
            .flatten(),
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

/// The first non-empty line of `text`, cut to `max` characters, with an
/// ellipsis when anything was left out.
fn first_line(text: &str, max: usize) -> String {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let cut = cap_head(lines.next().unwrap_or_default(), max);
    if lines.next().is_some() && !cut.ends_with('…') {
        format!("{cut} …")
    } else {
        cut
    }
}

/// `text`'s first `max` characters, with an ellipsis if it was longer.
fn cap_head(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}
