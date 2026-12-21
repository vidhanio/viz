//! Deterministic active-thread transcript fixture data.

use std::collections::BTreeMap;

use viz_client::ThreadView;
use viz_protocol::{
    DeltaKind, Entry, EntryData, HarnessPresence, PlanEntry, PlanPriority, PlanStatus, Prompt,
    Question, QuestionField, QuestionFieldKind, QuestionOption, StreamOverlay, ThreadBaseline,
    ThreadDetail, ThreadId, ThreadRef, ThreadSummary, ToolCall, ToolDiff, ToolKind, ToolStatus,
    TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage,
};

use super::{
    BASE_TIME, entry_id, harnesses, request_id, subscription_id, thread_id, thread_summaries,
    turn_id,
};

#[expect(
    clippy::too_many_lines,
    reason = "the rich active fixture transcript is one readable literal"
)]
pub(super) fn active_view_data() -> ThreadView {
    let summaries: BTreeMap<ThreadId, ThreadSummary> = thread_summaries()
        .into_iter()
        .map(|summary| (summary.id.clone(), summary))
        .collect();
    let summary = summaries
        .get(&thread_id(1))
        .cloned()
        .expect("fixture active summary");
    let claude = harnesses()
        .into_iter()
        .next()
        .expect("fixture claude harness");
    let first_turn = turn_id(1);
    let failed_turn = turn_id(2);
    let running_turn = turn_id(3);
    let failed_summary = TurnSummary {
        id: failed_turn,
        thread_id: summary.id.clone(),
        seq: 2,
        status: TurnStatus::Failed,
        prompt: Prompt {
            text: "Run the migration check".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: Some("harness exited with status 1".into()),
        usage: None,
        created_at: BASE_TIME + 210,
        ended_at: Some(BASE_TIME + 220),
    };
    let running_summary = TurnSummary {
        id: running_turn.clone(),
        thread_id: summary.id.clone(),
        seq: 3,
        status: TurnStatus::Running,
        prompt: Prompt {
            text: "Continue with resolver wiring".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: None,
        usage: None,
        created_at: BASE_TIME + 230,
        ended_at: None,
    };
    let completed_summary = TurnSummary {
        id: first_turn.clone(),
        thread_id: summary.id.clone(),
        seq: 1,
        status: TurnStatus::Completed,
        prompt: Prompt {
            text: "Refactor the session resolver and add tests".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: None,
        usage: Some(Usage {
            context_used: Some(96_000),
            context_size: Some(200_000),
            input_tokens: Some(12_000),
            output_tokens: Some(2_400),
            cached_read_tokens: Some(48_000),
            cost_usd: Some(0.42),
        }),
        created_at: BASE_TIME + 1,
        ended_at: Some(BASE_TIME + 200),
    };
    let rich_markdown = concat!(
        "## Resolver notes\n\n",
        "The **resolver** delegates to a pure `StateMachine` and keeps ",
        "[docs](https://example.com/resolver) close.\n\n",
        "| Module | State | Tests |\n",
        "|:-------|:-----:|------:|\n",
        "| parser | ready | 12 |\n",
        "| executor | **active** | 4 |\n\n",
        "```rust\n",
        "fn step(state: State) -> Action {\n",
        "    let note = \"idle\";\n",
        "    // choose next transition\n",
        "    match state {\n",
        "        State::Idle => Action::Wait,\n",
        "        _ => Action::Step,\n",
        "    }\n",
        "}\n",
        "```\n\n",
        "> Keep the transition table pure.\n\n",
        "- [x] extract parser\n",
        "- [ ] wire executor\n",
    );
    let mut entries = vec![
        entry(
            1,
            &summary.id,
            Some(&first_turn),
            EntryData::Prompt {
                text: "Refactor the session resolver and add tests".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
            BASE_TIME + 1,
        ),
        entry(
            2,
            &summary.id,
            Some(&first_turn),
            EntryData::Thought {
                text: "Let me inspect the resolver first.".into(),
            },
            BASE_TIME + 2,
        ),
        entry(
            3,
            &summary.id,
            Some(&first_turn),
            EntryData::Plan {
                entries: vec![
                    PlanEntry {
                        content: "Inspect the resolver".into(),
                        priority: PlanPriority::High,
                        status: PlanStatus::Completed,
                    },
                    PlanEntry {
                        content: "Extract the pure state machine".into(),
                        priority: PlanPriority::High,
                        status: PlanStatus::InProgress,
                    },
                    PlanEntry {
                        content: "Add regression tests".into(),
                        priority: PlanPriority::Medium,
                        status: PlanStatus::Pending,
                    },
                ],
            },
            BASE_TIME + 3,
        ),
        entry(
            4,
            &summary.id,
            Some(&first_turn),
            EntryData::Tool(ToolCall {
                title: "Edit executor.rs".into(),
                kind: ToolKind::Edit,
                status: ToolStatus::Completed,
                command: None,
                path: Some("crates/viz-server/src/threads/executor.rs".into()),
                output: Some("Applied 1 hunk".into()),
                diff: Some(ToolDiff {
                    path: "crates/viz-server/src/threads/executor.rs".into(),
                    old_text: "let execution = Execution::Cold;\nlet generation = 0;\n".into(),
                    new_text: "let mut execution = Execution::Opening;\nlet generation = self.generation;\n".into(),
                }),
                truncated: false,
            }),
            BASE_TIME + 4,
        ),
        entry(
            9,
            &summary.id,
            Some(&first_turn),
            EntryData::Text {
                text: rich_markdown.into(),
            },
            BASE_TIME + 4,
        ),
        entry(
            5,
            &summary.id,
            Some(&first_turn),
            EntryData::Tool(ToolCall {
                title: "Run tests".into(),
                kind: ToolKind::Bash,
                status: ToolStatus::Completed,
                command: Some("cargo test -p viz-server --lib".into()),
                path: None,
                output: Some(
                    "running 14 tests\ntest result: ok. 14 passed; 0 failed".into(),
                ),
                diff: None,
                truncated: false,
            }),
            BASE_TIME + 5,
        ),
        entry(
            6,
            &summary.id,
            Some(&first_turn),
            EntryData::TaskResult {
                child: ThreadRef {
                    env: "local".into(),
                    thread_id: thread_id(2),
                },
                title: "Extract parser state machine".into(),
                status: TurnOutcome::Completed,
                summary: "Parser state machine extracted with tests passing.".into(),
            },
            BASE_TIME + 6,
        ),
        entry(
            7,
            &summary.id,
            Some(&running_turn),
            EntryData::Prompt {
                text: "Continue with resolver wiring".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
            BASE_TIME + 230,
        ),
        entry(
            8,
            &summary.id,
            Some(&running_turn),
            EntryData::Thought {
                text: "Next I will wire the actor to the extracted state machine.".into(),
            },
            BASE_TIME + 231,
        ),
    ];
    for (index, item) in entries.iter_mut().enumerate() {
        item.seq = i64::try_from(index + 1).expect("fixture entry seq fits i64");
    }
    let question = Question::Form {
        id: request_id(1),
        message: "How should the resolver handle a cancelled turn during steering?".into(),
        fields: vec![
            QuestionField {
                id: "strategy".into(),
                label: "Strategy".into(),
                description: Some("Choose how to reconcile the steer".into()),
                kind: QuestionFieldKind::Select {
                    options: vec![
                        QuestionOption {
                            id: "cancel".into(),
                            label: "Cancel and re-prompt".into(),
                        },
                        QuestionOption {
                            id: "wait".into(),
                            label: "Wait for safe boundary".into(),
                        },
                    ],
                    default: Some("wait".into()),
                },
                required: true,
            },
            QuestionField {
                id: "note".into(),
                label: "Note".into(),
                description: None,
                kind: QuestionFieldKind::Text {
                    default: Some("Preserve the steer slot".into()),
                },
                required: false,
            },
            QuestionField {
                id: "notify".into(),
                label: "Notify on completion".into(),
                description: None,
                kind: QuestionFieldKind::Boolean {
                    default: Some(true),
                },
                required: false,
            },
        ],
    };
    let streaming_entry = entry_id(99);
    let detail = ThreadDetail {
        summary,
        available_options: claude.options,
        commands: claude.commands,
        pending_question: Some(question),
        running_turn: Some(running_summary.clone()),
        presence: HarnessPresence::Ready,
    };
    let baseline = ThreadBaseline {
        subscription_id: subscription_id(1),
        revision: 7,
        detail: Box::new(detail),
        entries,
        turns: vec![completed_summary, failed_summary, running_summary],
        overlay: Some(StreamOverlay {
            entry_id: streaming_entry,
            kind: DeltaKind::Text,
            text: "I'm wiring the actor into the resolver and checking the event loop.".into(),
        }),
        has_more: false,
    };
    ThreadView::from_baseline(baseline)
}

#[expect(
    clippy::too_many_arguments,
    reason = "fixture baseline constructor mirrors the wire baseline fields explicitly"
)]
pub(super) fn simple_view(
    subscription: u64,
    summary: &ThreadSummary,
    presence: HarnessPresence,
    entries: Vec<Entry>,
    turns: Vec<TurnSummary>,
    overlay: Option<StreamOverlay>,
    pending_question: Option<Question>,
) -> ThreadView {
    let detail = ThreadDetail {
        summary: summary.clone(),
        available_options: Vec::new(),
        commands: Vec::new(),
        pending_question,
        running_turn: None,
        presence,
    };
    ThreadView::from_baseline(ThreadBaseline {
        subscription_id: subscription_id(subscription),
        revision: 1,
        detail: Box::new(detail),
        entries,
        turns,
        overlay,
        has_more: false,
    })
}

fn entry(
    number: u64,
    thread_id: &ThreadId,
    turn_id: Option<&TurnId>,
    data: EntryData,
    created_at: i64,
) -> Entry {
    Entry {
        seq: i64::try_from(number).expect("fixture entry seq fits i64"),
        id: entry_id(number),
        thread_id: thread_id.clone(),
        turn_id: turn_id.cloned(),
        data,
        created_at,
    }
}
