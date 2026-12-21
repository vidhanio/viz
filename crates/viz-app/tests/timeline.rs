//! Timeline model projection tests: normal turns, entryless terminal turns,
//! streaming overlay merging, structured tool diffs, plan cards, and subagent
//! links.
#![expect(
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "timeline tests traverse exhaustive item sets with focused filters"
)]

use viz_app::{
    fixture,
    protocol::{
        Entry, EntryData, EntryId, HarnessPresence, Prompt, StreamOverlay, SubscriptionId,
        ThreadBaseline, ThreadDetail, ThreadId, ThreadSettings, ThreadStatus, ThreadSummary,
        ToolCall, ToolDiff, ToolKind, ToolStatus, TurnId, TurnOrigin, TurnOutcome, TurnStatus,
        TurnSummary,
    },
    timeline::{TimelineItem, TimelineModel},
};
use viz_client::ThreadView;

fn parsed_thread(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}")).expect("valid thread id")
}

fn parsed_entry(number: u64) -> EntryId {
    EntryId::parse(&format!("ent_01900000-0000-7000-8000-{number:012}")).expect("valid entry id")
}

fn parsed_turn(number: u64) -> TurnId {
    TurnId::parse(&format!("trn_01900000-0000-7000-8000-{number:012}")).expect("valid turn id")
}

fn summary(thread_id: ThreadId) -> ThreadSummary {
    ThreadSummary {
        id: thread_id,
        title: "Timeline thread".into(),
        repo: "/r/app".into(),
        cwd: "/r/app".into(),
        worktree: None,
        harness: Some("claude".into()),
        settings: ThreadSettings::default(),
        parent: None,
        bot: None,
        archived: false,
        unread: false,
        status: ThreadStatus::Idle,
        updated_at: 1,
    }
}

fn view(
    summary: ThreadSummary,
    entries: Vec<Entry>,
    turns: Vec<TurnSummary>,
    overlay: Option<StreamOverlay>,
) -> ThreadView {
    let detail = ThreadDetail {
        summary,
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question: None,
        running_turn: None,
        presence: HarnessPresence::Ready,
    };
    ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 1,
        detail: Box::new(detail),
        entries,
        turns,
        overlay,
        has_more: false,
    })
}

fn entry(
    seq: i64,
    id: EntryId,
    thread_id: &ThreadId,
    turn_id: Option<TurnId>,
    data: EntryData,
) -> Entry {
    Entry {
        seq,
        id,
        thread_id: thread_id.clone(),
        turn_id,
        data,
        created_at: seq,
    }
}

fn turn(
    id: TurnId,
    thread_id: &ThreadId,
    seq: i64,
    status: TurnStatus,
    prompt: &str,
    error: Option<&str>,
) -> TurnSummary {
    TurnSummary {
        id,
        thread_id: thread_id.clone(),
        seq,
        status,
        prompt: Prompt {
            text: prompt.into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: error.map(str::to_owned),
        usage: None,
        created_at: seq,
        ended_at: status.is_terminal().then_some(seq + 1),
    }
}

fn item_kinds(model: &TimelineModel) -> Vec<&'static str> {
    model
        .iter_items()
        .map(|item| match item {
            TimelineItem::Prompt(_) => "prompt",
            TimelineItem::Text(_) => "text",
            TimelineItem::Thought(_) => "thought",
            TimelineItem::Tool(_) => "tool",
            TimelineItem::Error(_) => "error",
            TimelineItem::Compaction(_) => "compaction",
            TimelineItem::Plan(_) => "plan",
            TimelineItem::Subagent(_) => "subagent",
            TimelineItem::EntrylessTurn(_) => "entryless",
        })
        .collect()
}

#[test]
fn fixture_timeline_projects_rich_transcript_in_turn_order() {
    let fixture = fixture::Fixture::new();
    let model = fixture.timeline();
    assert_eq!(model.items.len(), 3);
    let failed_turn = &model.items[1];
    assert_eq!(failed_turn.outcome, Some(TurnOutcome::Failed));
    assert_eq!(
        failed_turn.error.as_deref(),
        Some("harness exited with status 1")
    );
    assert_eq!(failed_turn.items.len(), 1);
    let TimelineItem::EntrylessTurn(terminal) = &failed_turn.items[0] else {
        panic!("expected entryless terminal turn");
    };
    assert_eq!(terminal.prompt.text, "Run the migration check");
    assert_eq!(terminal.outcome, TurnOutcome::Failed);
    assert_eq!(terminal.outcome_label(), "failed");
    assert_eq!(
        terminal.error.as_deref(),
        Some("harness exited with status 1")
    );
    assert!(terminal.prompt.entry_id.is_none());

    let first = &model.items[0];
    assert_eq!(first.status_label(), Some("completed"));
    assert_eq!(first.origin_label(), Some("user"));
    assert_eq!(
        item_kinds(&model)[..8],
        [
            "prompt",
            "thought",
            "plan",
            "tool",
            "text",
            "tool",
            "subagent",
            "entryless"
        ]
    );

    let mut plans = model.iter_items().filter_map(|item| match item {
        TimelineItem::Plan(card) => Some(card),
        _ => None,
    });
    let plan = plans.next().expect("plan card");
    assert_eq!(plan.total, 3);
    assert_eq!(plan.completed, 1);
    assert_eq!(plan.in_progress, 1);
    assert_eq!(plan.pending(), 1);
    assert_eq!(plan.progress_label(), "1/3");

    let tools: Vec<_> = model
        .iter_items()
        .filter_map(|item| match item {
            TimelineItem::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 2);
    let edit = &tools[0];
    assert_eq!(edit.kind_label(), "edit");
    assert_eq!(edit.status_label(), "done");
    assert_eq!(edit.title_text(), Some("Edit executor.rs"));
    assert_eq!(
        edit.path.as_deref(),
        Some("crates/viz-server/src/threads/executor.rs")
    );
    assert_eq!(edit.output.lines, vec!["Applied 1 hunk"]);
    assert_ne!(edit.diff.hunks.len(), 0);
    assert!(
        edit.diff
            .lines
            .iter()
            .any(|line| line.kind == viz_app::presentation::DiffKind::Delete)
    );
    assert!(
        edit.diff
            .lines
            .iter()
            .any(|line| line.kind == viz_app::presentation::DiffKind::Insert)
    );
    assert!(
        edit.diff
            .lines
            .iter()
            .filter(|line| line.kind != viz_app::presentation::DiffKind::Equal)
            .any(|line| {
                line.segments
                    .iter()
                    .any(|segment| segment.kind != viz_app::presentation::DiffKind::Equal)
            })
    );
    let bash = &tools[1];
    assert_eq!(bash.kind_label(), "bash");
    assert_eq!(
        bash.command_lines().collect::<Vec<_>>(),
        vec!["cargo test -p viz-server --lib"]
    );
    assert!(
        bash.output
            .lines
            .iter()
            .any(|line| line.contains("14 passed"))
    );

    let link = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Subagent(link) => Some(link),
            _ => None,
        })
        .expect("subagent link");
    assert_eq!(link.child.env, "local");
    assert_eq!(link.child.thread_id, parsed_thread(2));
    assert_eq!(link.display_title(), "Extract parser state machine");
    assert_eq!(link.outcome_label(), "completed");
    assert_eq!(
        link.summary_text(),
        Some("Parser state machine extracted with tests passing.")
    );
    assert!(link.identity().starts_with('@'));

    let running = model.items.last().expect("running turn");
    assert_eq!(running.status_label(), Some("running"));
    assert!(matches!(
        running.items.last(),
        Some(TimelineItem::Text(text)) if text.streaming && text.text.contains("wiring the actor")
    ));
    assert!(
        TimelineModel::from_fleet(&fixture.fleet, &fixture.active_key)
            .is_some_and(|from_fleet| from_fleet == model)
    );
}

#[test]
fn entryless_failed_interrupted_and_cancelled_turns_render_prompt_and_outcome() {
    let thread_id = parsed_thread(1);
    let completed = parsed_turn(1);
    let failed = parsed_turn(2);
    let interrupted = parsed_turn(3);
    let cancelled = parsed_turn(4);
    let empty_completed = parsed_turn(5);
    let entries = vec![entry(
        1,
        parsed_entry(1),
        &thread_id,
        Some(completed.clone()),
        EntryData::Text {
            text: "done".into(),
        },
    )];
    let turns = vec![
        turn(completed, &thread_id, 1, TurnStatus::Completed, "one", None),
        turn(
            failed,
            &thread_id,
            2,
            TurnStatus::Failed,
            "failed prompt",
            Some("boom"),
        ),
        turn(
            interrupted,
            &thread_id,
            3,
            TurnStatus::Interrupted,
            "interrupted prompt",
            None,
        ),
        turn(
            cancelled,
            &thread_id,
            4,
            TurnStatus::Cancelled,
            "cancelled prompt",
            None,
        ),
        turn(
            empty_completed,
            &thread_id,
            5,
            TurnStatus::Completed,
            "empty completed",
            None,
        ),
    ];
    let model = TimelineModel::from_view(&view(summary(thread_id), entries, turns, None));
    let entryless: Vec<_> = model
        .iter_items()
        .filter_map(|item| match item {
            TimelineItem::EntrylessTurn(terminal) => Some(terminal),
            _ => None,
        })
        .collect();
    assert_eq!(entryless.len(), 3);
    assert_eq!(entryless[0].prompt.text, "failed prompt");
    assert_eq!(entryless[0].outcome, TurnOutcome::Failed);
    assert_eq!(entryless[0].outcome_label(), "failed");
    assert_eq!(entryless[0].error.as_deref(), Some("boom"));
    assert_eq!(entryless[1].prompt.text, "interrupted prompt");
    assert_eq!(entryless[1].outcome, TurnOutcome::Interrupted);
    assert_eq!(entryless[1].outcome_label(), "interrupted");
    assert_eq!(entryless[2].prompt.text, "cancelled prompt");
    assert_eq!(entryless[2].outcome, TurnOutcome::Cancelled);
    assert_eq!(entryless[2].outcome_label(), "cancelled");
    assert!(
        model
            .items
            .iter()
            .all(|turn| turn.summary.as_ref().map(|summary| &summary.id) != Some(&parsed_turn(5))),
        "empty completed turn is omitted from rendered items"
    );
}

#[test]
fn live_stream_overlay_merges_into_committed_entries_and_tool_output() {
    let thread_id = parsed_thread(1);
    let text_entry = parsed_entry(10);
    let tool_entry = parsed_entry(11);
    let running = parsed_turn(1);
    let entries = vec![
        entry(
            1,
            text_entry.clone(),
            &thread_id,
            Some(running.clone()),
            EntryData::Text {
                text: "base ".into(),
            },
        ),
        entry(
            2,
            tool_entry.clone(),
            &thread_id,
            Some(running.clone()),
            EntryData::Tool(ToolCall {
                title: "Bash".into(),
                kind: ToolKind::Bash,
                status: ToolStatus::Running,
                command: Some("make".into()),
                path: None,
                output: Some("first\n".into()),
                diff: None,
                truncated: false,
            }),
        ),
    ];
    let turns = vec![turn(
        running,
        &thread_id,
        1,
        TurnStatus::Running,
        "go",
        None,
    )];
    let text_view = view(
        summary(thread_id.clone()),
        entries.clone(),
        turns.clone(),
        Some(StreamOverlay {
            entry_id: text_entry,
            kind: viz_app::protocol::DeltaKind::Text,
            text: "streamed".into(),
        }),
    );
    let model = TimelineModel::from_view(&text_view);
    let text = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Text(text) => Some(text),
            _ => None,
        })
        .expect("text item");
    assert_eq!(text.text, "base streamed");
    assert!(text.streaming);

    let tool_view = view(
        summary(thread_id),
        entries,
        turns,
        Some(StreamOverlay {
            entry_id: tool_entry,
            kind: viz_app::protocol::DeltaKind::ToolOutput,
            text: "second".into(),
        }),
    );
    let model = TimelineModel::from_view(&tool_view);
    let tool = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Tool(tool) => Some(tool),
            _ => None,
        })
        .expect("tool item");
    assert_eq!(tool.output.lines, vec!["first", "second"]);
}

#[test]
fn tool_diff_hunks_include_line_and_word_changes_with_truncation() {
    let thread_id = parsed_thread(1);
    let mut old_text = String::new();
    let mut new_text = String::new();
    for index in 0..120 {
        if index == 95 {
            old_text.push_str("let generation = 0;\n");
            new_text.push_str("let generation = self.generation;\n");
        } else {
            let line = format!("line {index}\n");
            old_text.push_str(&line);
            new_text.push_str(&line);
        }
    }
    let turn_id = parsed_turn(1);
    let entry = entry(
        1,
        parsed_entry(1),
        &thread_id,
        Some(turn_id.clone()),
        EntryData::Tool(ToolCall {
            title: "Edit generation".into(),
            kind: ToolKind::Edit,
            status: ToolStatus::Completed,
            command: None,
            path: Some("src/executor.rs".into()),
            output: None,
            diff: Some(ToolDiff {
                path: "src/executor.rs".into(),
                old_text,
                new_text,
            }),
            truncated: false,
        }),
    );
    let turns = vec![turn(
        turn_id,
        &thread_id,
        1,
        TurnStatus::Completed,
        "edit",
        None,
    )];
    let model = TimelineModel::from_view(&view(summary(thread_id), vec![entry], turns, None));
    let tool = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Tool(tool) => Some(tool),
            _ => None,
        })
        .expect("tool");
    assert_ne!(tool.diff.hunks.len(), 0);
    let hunk = &tool.diff.hunks[0];
    assert!(hunk.old_len > 0 && hunk.new_len > 0);
    assert!(hunk.lines.iter().any(|line| {
        line.kind == viz_app::presentation::DiffKind::Delete
            && line
                .segments
                .iter()
                .any(|segment| segment.kind == viz_app::presentation::DiffKind::Delete)
    }));
    assert!(hunk.lines.iter().any(|line| {
        line.kind == viz_app::presentation::DiffKind::Insert
            && line
                .segments
                .iter()
                .any(|segment| segment.kind == viz_app::presentation::DiffKind::Insert)
    }));
    assert!(tool.diff.omitted > 0);
}

#[test]
fn timeline_renders_error_and_compaction_entries() {
    let thread_id = parsed_thread(1);
    let turn_id = parsed_turn(1);
    let entries = vec![
        entry(
            1,
            parsed_entry(1),
            &thread_id,
            Some(turn_id.clone()),
            EntryData::Error {
                message: "boom".into(),
            },
        ),
        entry(
            2,
            parsed_entry(2),
            &thread_id,
            None,
            EntryData::Compaction {
                summary: "compacted".into(),
            },
        ),
    ];
    let turns = vec![turn(
        turn_id,
        &thread_id,
        1,
        TurnStatus::Failed,
        "fail",
        Some("boom"),
    )];
    let model = TimelineModel::from_view(&view(summary(thread_id), entries, turns, None));
    let kinds = item_kinds(&model);
    assert_eq!(kinds, vec!["error", "compaction"]);
}
