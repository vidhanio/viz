//! Presentation helpers for agent tools and task standing.

use viz_protocol::{ToolCall, ToolCallStatus, ToolPayload};
use viz_transcript::present::{AgentStanding, SubagentCall, SubagentUse};

fn sample_call(payload: ToolPayload, status: ToolCallStatus) -> ToolCall {
    let mut call = ToolCall::new("call-1".into());
    call.payload = payload;
    call.status = status;
    call
}

/// A lost link does not hide a task's durable outcome or its cancel.
#[test]
fn task_standing_ignores_the_link() {
    use viz_protocol::{ChildThread, RunStatus, ThreadId};
    let task = |status| ChildThread {
        id: ThreadId::from_u128(1),
        parent: ThreadId::from_u128(2),
        environment: "peer".into(),
        started: false,
        run: None,
        status,
        reachable: false,
        title: "remote".into(),
        result: None,
        error: None,
    };
    assert_eq!(
        AgentStanding::for_child(&task(RunStatus::Completed), None),
        AgentStanding::Done
    );
    let running = AgentStanding::for_child(&task(RunStatus::Running), None);
    assert!(running.active(), "{running:?}");
}

#[test]
fn recognizes_agent_tools_and_their_child_thread() {
    let task = viz_protocol::ThreadId::from_u128(7);
    let tool = |label: &str, input: serde_json::Value, output: Option<String>| {
        let mut call = sample_call(
            ToolPayload::Mcp { summary: None },
            ToolCallStatus::Completed,
        );
        call.title = label.to_owned();
        call.raw_input = Some(input.into());
        call.display_output = output;
        SubagentUse::of(&call)
    };
    let spawned = tool(
        "mcp__viz__agent_spawn",
        serde_json::json!({ "text": "fix the parser" }),
        Some(serde_json::json!({ "id": task, "title": "fix the parser" }).to_string()),
    );
    assert_eq!(
        spawned,
        Some(SubagentUse {
            call: SubagentCall::Spawn,
            thread: Some(task)
        })
    );
    let follow_up = tool(
        "Tool: viz/agent_send",
        serde_json::json!({ "arguments": { "text": "also tests", "thread": task } }),
        None,
    );
    assert_eq!(
        follow_up,
        Some(SubagentUse {
            call: SubagentCall::Message,
            thread: Some(task)
        })
    );
    let waited = tool(
        "viz.agent_wait",
        serde_json::json!({ "thread": task }),
        None,
    );
    assert_eq!(waited.and_then(|use_| use_.thread), Some(task));
    assert_eq!(
        tool("mcp__other__agent_spawn", serde_json::json!({}), None),
        None
    );
    assert_eq!(
        tool("mcp__viz__thread_list", serde_json::json!({}), None),
        None
    );
}
