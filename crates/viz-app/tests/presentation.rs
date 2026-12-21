//! Shared turn, tool-call, diff, output-preview, and overlay presentation.

use viz_app::{
    presentation::{DiffKind, SubagentView, ToolView},
    protocol::{
        Entry, EntryData, EntryId, Prompt, ThreadId, ThreadRef, ToolCall, ToolDiff, ToolKind,
        ToolStatus, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary,
    },
    timeline::TurnGroup,
};

fn tool() -> ToolCall {
    ToolCall {
        title: "  Edit source  ".into(),
        kind: ToolKind::Edit,
        status: ToolStatus::Running,
        command: Some("echo one\necho two".into()),
        path: Some("src/lib.rs".into()),
        output: Some("line one\nline two".into()),
        diff: Some(ToolDiff {
            path: "src/lib.rs".into(),
            old_text: "old\nkeep\n".into(),
            new_text: "new\nkeep\n".into(),
        }),
        truncated: false,
    }
}

#[test]
fn tool_view_exposes_labels_hunks_and_bounded_diff() {
    let call = tool();
    let view = ToolView::new(&call);
    assert_eq!(view.kind_label(), "edit");
    assert_eq!(view.status_label(), "running");
    assert_eq!(view.title(), Some("Edit source"));
    assert_eq!(
        view.command_lines().collect::<Vec<_>>(),
        vec!["echo one", "echo two"]
    );
    assert_eq!(view.path(), Some("src/lib.rs"));
    let diff = view.diff(10);
    assert!(diff.path.is_none(), "same path as call is not repeated");
    assert_eq!(diff.omitted, 0);
    assert_eq!(diff.lines.len(), 3);
    assert_eq!(diff.hunks.len(), 1);
    assert!(diff.lines.iter().any(|line| line.kind == DiffKind::Delete));
    assert!(diff.lines.iter().any(|line| line.kind == DiffKind::Insert));
    assert!(diff.lines.iter().any(|line| line.kind == DiffKind::Equal));
    assert!(diff.lines.iter().all(|line| !line.text.ends_with('\n')));
    let changed_line = diff
        .lines
        .iter()
        .find(|line| line.kind == DiffKind::Delete)
        .expect("deleted line");
    assert!(
        changed_line
            .segments
            .iter()
            .any(|segment| segment.kind == DiffKind::Delete)
    );
    assert_eq!(
        changed_line
            .segments
            .iter()
            .map(|segment| &changed_line.text[segment.range.clone()])
            .collect::<String>(),
        changed_line.text
    );
    let bounded = view.diff(2);
    assert_eq!(bounded.lines.len(), 2);
    assert_eq!(bounded.omitted, 1);

    let mut renamed = call;
    renamed.diff.as_mut().expect("diff").path = "src/other.rs".into();
    let extra = ToolView::new(&renamed).diff(10);
    assert_eq!(extra.path.as_deref(), Some("src/other.rs"));
}

#[test]
fn turn_group_labels_are_shared() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let summary = TurnSummary {
        id: turn_id.clone(),
        thread_id: thread_id.clone(),
        seq: 1,
        status: TurnStatus::Completed,
        prompt: Prompt {
            text: "go".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::Agent,
        error: None,
        usage: None,
        created_at: 1,
        ended_at: Some(2),
    };
    let entry_id = EntryId::new();
    let entry = Entry {
        seq: 1,
        id: entry_id,
        thread_id,
        turn_id: Some(turn_id.clone()),
        data: EntryData::Tool(tool()),
        created_at: 1,
    };
    let entries = [entry];
    let group = TurnGroup {
        turn_id: Some(&turn_id),
        summary: Some(&summary),
        entries: entries.iter().collect(),
    };
    assert_eq!(group.origin_label(), Some("agent"));
    assert_eq!(group.status_label(), Some("completed"));
}

#[test]
fn diff_preview_includes_changed_hunks_near_file_end() {
    let mut old = String::new();
    let mut new = String::new();
    for index in 0..120 {
        if index == 95 {
            old.push_str("before change\n");
            new.push_str("after change\n");
        } else {
            let line = format!("unchanged line {index}\n");
            old.push_str(&line);
            new.push_str(&line);
        }
    }
    let call = ToolCall {
        title: "edit".into(),
        kind: ToolKind::Edit,
        status: ToolStatus::Completed,
        command: None,
        path: Some("large.rs".into()),
        output: None,
        diff: Some(ToolDiff {
            path: "large.rs".into(),
            old_text: old,
            new_text: new,
        }),
        truncated: false,
    };
    let preview = ToolView::new(&call).diff(24);
    assert!(preview.lines.len() <= 24);
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Delete && line.text == "before change")
    );
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Insert && line.text == "after change")
    );
    assert!(preview.omitted > 0);
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Equal)
    );
}

#[test]
fn subagent_view_preserves_status_identity_and_summary() {
    let child = ThreadRef {
        env: "local".into(),
        thread_id: ThreadId::new(),
    };
    let view = SubagentView::new(&child, "  long task  ", TurnOutcome::Failed, "  boom  ");
    assert_eq!(view.actor(), "subagent");
    assert_eq!(view.title(), "long task");
    assert_eq!(view.outcome(), TurnOutcome::Failed);
    assert_eq!(view.outcome_label(), "failed");
    assert!(view.identity().starts_with('@'));
    assert_eq!(view.summary(), Some("boom"));
}
