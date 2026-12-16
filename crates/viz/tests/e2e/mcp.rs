//! Black-box stdio MCP bridge test.

use anyhow::{Context as _, Result, ensure};
use serde_json::json;

use super::support::Sandbox;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one MCP stdio workflow reads in order"
)]
fn mcp_lists_tools_and_calls_the_daemon() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    sandbox.append_config("\n[client]\nenvironment = \"missing\"\n")?;
    let normal = sandbox.command_output(&["thread", "list"])?;
    ensure!(
        !normal.status.success(),
        "client environment must apply to CLI"
    );
    let mut mcp = sandbox.mcp(&thread)?;

    let initialized = mcp.request(
        "initialize",
        &json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "viz-e2e", "version": "0.1"}
        }),
    )?;
    let result = initialized.get("result").context("initialize result")?;
    ensure!(
        result["capabilities"].get("tools").is_some(),
        "tools capability missing: {initialized}"
    );
    mcp.notify("notifications/initialized")?;

    let listed = mcp.request("tools/list", &json!({}))?;
    let tools = listed["result"]["tools"]
        .as_array()
        .context("tools array")?;
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in [
        "agent_spawn",
        "agent_list",
        "agent_show",
        "agent_send",
        "agent_wait",
        "agent_answer",
        "agent_cancel",
        "remind",
        "reminders",
        "cancel_reminder",
        "search",
    ] {
        ensure!(
            names.contains(&expected),
            "missing tool {expected}: {names:?}"
        );
    }

    let called = mcp.request("tools/call", &json!({"name": "reminders", "arguments": {}}))?;
    ensure!(called.get("error").is_none(), "tools/call failed: {called}");
    let text = called["result"]["content"][0]["text"]
        .as_str()
        .context("tool text content")?;
    let payload: serde_json::Value = serde_json::from_str(text).context("parse tool payload")?;
    ensure_eq(
        &payload,
        &json!({"kind": "timers", "timers": []}),
        "reminders payload",
    )?;
    let rejected = mcp.request(
        "tools/call",
        &json!({
            "name": "agent_answer",
            "arguments": {
                "child": "thr_01900000-0000-7000-8000-000000000000",
                "request_id": "req_01900000-0000-7000-8000-000000000000",
                "option_id": "allow",
                "decline": true
            }
        }),
    )?;
    let text = rejected["result"]["content"][0]["text"]
        .as_str()
        .context("rejection text")?;
    ensure!(
        text.contains("contradictory"),
        "contradictory MCP answer: {rejected}"
    );
    mcp.close()
}

fn ensure_eq<T: PartialEq + std::fmt::Debug>(left: &T, right: &T, what: &str) -> Result<()> {
    ensure!(left == right, "{what}: expected {right:?}, got {left:?}");
    Ok(())
}
