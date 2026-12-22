//! Shared turn, tool-call, diff, output-preview, and outcome presentation.

use viz_app::{
    presentation::{DiffKind, diff_preview, outcome_label, tool_output_preview},
    protocol::{
        Entry, EntryData, EntryId, Prompt, ThreadId, ToolCall, ToolDiff, ToolKind, ToolStatus,
        TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary,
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
fn diff_preview_bounds_exists_and_segments() {
    let call = tool();
    let diff = call.diff.as_ref().expect("diff");
    let preview = diff_preview(diff, call.path.as_deref(), 10);
    assert!(preview.path.is_none(), "same path as call is not repeated");
    assert_eq!(preview.omitted, 0);
    assert_eq!(preview.lines.len(), 3);
    assert_eq!(preview.hunks.len(), 1);
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Delete)
    );
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Insert)
    );
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Equal)
    );
    assert!(preview.lines.iter().all(|line| !line.text.ends_with('\n')));
    let changed_line = preview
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
    let bounded = diff_preview(diff, call.path.as_deref(), 2);
    assert_eq!(bounded.lines.len(), 2);
    assert_eq!(bounded.omitted, 1);

    let mut renamed = call.clone();
    renamed.diff.as_mut().expect("diff").path = "src/other.rs".into();
    let extra = diff_preview(
        renamed.diff.as_ref().expect("diff"),
        renamed.path.as_deref(),
        10,
    );
    assert_eq!(extra.path.as_deref(), Some("src/other.rs"));

    let output = tool_output_preview(&call);
    assert_eq!(output.lines, vec!["line one", "line two"]);
    assert_eq!(output.omitted, 0);
    assert!(!output.truncated);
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
    let preview = diff_preview(
        &ToolDiff {
            path: "large.rs".into(),
            old_text: old,
            new_text: new,
        },
        Some("large.rs"),
        24,
    );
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
    assert_eq!(
        preview.omitted, 0,
        "unchanged lines outside hunk context are not omitted diff lines"
    );
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Equal)
    );
}

#[test]
fn single_line_edit_in_large_file_reports_no_omitted_lines() {
    let mut old = String::new();
    let mut new = String::new();
    for index in 0..500 {
        if index == 250 {
            old.push_str("let value = old();\n");
            new.push_str("let value = new();\n");
        } else {
            let line = format!("line {index}\n");
            old.push_str(&line);
            new.push_str(&line);
        }
    }
    let preview = diff_preview(
        &ToolDiff {
            path: "huge.rs".into(),
            old_text: old,
            new_text: new,
        },
        Some("huge.rs"),
        60,
    );
    assert_eq!(preview.omitted, 0);
    assert_eq!(preview.hunks.len(), 1);
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Delete)
    );
    assert!(
        preview
            .lines
            .iter()
            .any(|line| line.kind == DiffKind::Insert)
    );
}

#[test]
fn truncated_diff_hunk_updates_old_and_new_lengths() {
    let mut old = String::new();
    let mut new = String::new();
    for index in 0..20 {
        let old_line = format!("old {index}\n");
        old.push_str(&old_line);
        let new_line = format!("new {index}\n");
        new.push_str(&new_line);
    }
    let preview = diff_preview(
        &ToolDiff {
            path: "many.rs".into(),
            old_text: old,
            new_text: new,
        },
        Some("many.rs"),
        5,
    );
    assert_eq!(preview.lines.len(), 5);
    assert!(preview.omitted > 0);
    for hunk in &preview.hunks {
        assert_eq!(
            hunk.old_len,
            hunk.lines
                .iter()
                .filter(|line| matches!(line.kind, DiffKind::Delete | DiffKind::Equal))
                .count()
        );
        assert_eq!(
            hunk.new_len,
            hunk.lines
                .iter()
                .filter(|line| matches!(line.kind, DiffKind::Insert | DiffKind::Equal))
                .count()
        );
    }
}

#[test]
fn outcome_labels_cover_every_terminal_outcome() {
    assert_eq!(outcome_label(TurnOutcome::Completed), "completed");
    assert_eq!(outcome_label(TurnOutcome::Failed), "failed");
    assert_eq!(outcome_label(TurnOutcome::Cancelled), "cancelled");
    assert_eq!(outcome_label(TurnOutcome::Interrupted), "interrupted");
}
