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
