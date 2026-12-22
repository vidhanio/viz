//! Synchronous adapter lifecycle tests.

use std::{collections::HashMap, ops::ControlFlow};

use super::*;
use crate::turn::Gate;

type TestAdapter = (
    Adapter,
    mpsc::Sender<Inbound>,
    mpsc::Receiver<Inbound>,
    mpsc::Receiver<HarnessEvent>,
);

fn test_adapter() -> TestAdapter {
    let (inbound, inbound_rx) = mpsc::channel(INBOX_BUDGET);
    let (events, events_rx) = mpsc::channel(EVENT_BUDGET + TERMINAL_EVENTS);
    let adapter = Adapter {
        events,
        inbox: inbound.downgrade(),
        cancel_target: None,
        overload: CancellationToken::new(),
        stop: CancellationToken::new(),
        gate: Gate::new(),
        stage: Stage::Opening,
        block: None,
        tools: HashMap::new(),
        open_tools: HashSet::new(),
        cancel: CancelState::Idle,
        compactions: HashMap::new(),
        usage: Usage::default(),
        baseline: None,
        turn: TurnState::Idle,
        open_questions: Vec::new(),
        prompt_dispatched: false,
        pending_cancel: None,
        exiting: false,
        done: false,
    };
    (adapter, inbound, inbound_rx, events_rx)
}

fn start_turn(adapter: &mut Adapter) -> CancellationToken {
    assert!(matches!(
        adapter.handle(Inbound::TurnStarted),
        ControlFlow::Continue(())
    ));
    match &adapter.turn {
        TurnState::Active {
            questions: Some(token),
        } => token.clone(),
        TurnState::Idle | TurnState::Active { questions: None } => {
            panic!("turn should have open question eligibility")
        }
    }
}

#[test]
fn fail_cancels_open_questions_immediately() {
    let (mut adapter, _inbound, _inbound_rx, _events_rx) = test_adapter();
    let questions = start_turn(&mut adapter);
    adapter.open_questions.push(RequestId::new());
    adapter.fail("overload".to_owned());
    assert!(
        questions.is_cancelled(),
        "failing a session must cancel pending question waiters immediately"
    );
    assert!(matches!(adapter.turn, TurnState::Idle));
    assert_eq!(adapter.open_questions.len(), 0);
    assert!(adapter.done);
}

#[test]
fn withdrawing_questions_keeps_the_turn_active_for_tool_tracking() {
    let (mut adapter, _inbound, _inbound_rx, _events_rx) = test_adapter();
    let questions = start_turn(&mut adapter);
    adapter.open_questions.push(RequestId::new());
    adapter.withdraw_questions();
    assert!(questions.is_cancelled());
    assert!(adapter.turn_active());
    assert!(matches!(
        adapter.turn,
        TurnState::Active { questions: None }
    ));
    adapter.end_turn_state();
    assert!(matches!(adapter.turn, TurnState::Idle));
    assert!(!adapter.turn_active());
}

#[test]
fn cancel_before_prompt_dispatch_waits_for_dispatch_before_sending() {
    let (mut adapter, _inbound, _inbound_rx, _events_rx) = test_adapter();
    let _questions = start_turn(&mut adapter);
    assert!(matches!(
        adapter.handle(Inbound::Cancel(CancelMode::Immediate)),
        ControlFlow::Continue(())
    ));
    assert_eq!(adapter.cancel, CancelState::Idle);
    assert_eq!(adapter.pending_cancel, Some(CancelMode::Immediate));
    assert!(matches!(
        adapter.handle(Inbound::PromptDispatched("session".to_owned())),
        ControlFlow::Continue(())
    ));
    assert!(adapter.prompt_dispatched);
    assert_eq!(
        adapter.cancel,
        CancelState::Sent,
        "cancel is sent only after the prompt was dispatched"
    );
    assert_eq!(adapter.pending_cancel, None);
}

#[test]
fn exited_keeps_the_real_crash_message_when_the_event_buffer_is_full() {
    let (mut adapter, _inbound, _inbound_rx, mut events_rx) = test_adapter();
    adapter.gate.start().expect("start turn gate");
    let _questions = start_turn(&mut adapter);
    while adapter.events.capacity() > TERMINAL_EVENTS {
        adapter
            .events
            .try_send(HarnessEvent::Notice {
                level: NoticeLevel::Info,
                message: "queued".to_owned(),
            })
            .expect("buffer has room");
    }
    assert!(
        adapter
            .handle(Inbound::Exited("real stderr crash".to_owned()))
            .is_break()
    );
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            HarnessEvent::TurnDone {
                end: TurnEnd::Failed { message },
                ..
            } if message.contains("real stderr crash")
        )),
        "turn failure keeps the real crash message: {events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(HarnessEvent::Exited { message }) if message.contains("real stderr crash")
        ),
        "session exit keeps the real crash message: {events:?}"
    );
    assert!(
        events.iter().all(|event| !matches!(
            event,
            HarnessEvent::Exited { message } if message.contains("fell behind")
        )),
        "overload must not replace the real crash: {events:?}"
    );
}

#[test]
fn completion_updates_preserve_tool_diff_location_and_raw_input() {
    use agent_client_protocol::v1::schema::{
        Content, ContentBlock, Diff, TextContent, ToolCall, ToolCallContent, ToolCallLocation,
        ToolCallStatus, ToolCallUpdateFields, ToolKind,
    };

    let call = ToolCall::new("edit-1", "Edit file")
        .kind(ToolKind::Edit)
        .status(ToolCallStatus::InProgress)
        .raw_input(serde_json::json!({
            "file_path": "src/main.rs",
            "old_string": "old",
            "new_string": "new",
        }))
        .locations(vec![ToolCallLocation::new("src/main.rs")])
        .content(vec![ToolCallContent::Diff(
            Diff::new("src/main.rs", "new").old_text("old"),
        )]);
    let mut edit = ToolProjection::new(call);
    let before = edit.snapshot();
    edit.update(
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![ToolCallContent::Content(Content::new(
                ContentBlock::Text(TextContent::new("done")),
            ))])
            .locations(Vec::new())
            .raw_input(serde_json::Value::Null),
    );
    let after = edit.snapshot();
    assert_eq!(after.status, ToolStatus::Completed);
    assert!(
        after
            .output
            .as_deref()
            .is_some_and(|text| text.contains("done"))
    );
    assert_eq!(after.diff, before.diff, "diff survives text completion");
    assert_eq!(after.path, before.path, "location survives empty locations");

    let bash = ToolCall::new("bash-1", "Run command")
        .kind(ToolKind::Execute)
        .status(ToolCallStatus::InProgress)
        .raw_input(serde_json::json!({"command": "echo hi"}));
    let mut shell = ToolProjection::new(bash);
    shell.update(
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![ToolCallContent::Content(Content::new(
                ContentBlock::Text(TextContent::new("hi")),
            ))])
            .raw_input(serde_json::Value::Null),
    );
    assert_eq!(
        shell.snapshot().command.as_deref(),
        Some("echo hi"),
        "raw input survives an empty completion update"
    );
}
