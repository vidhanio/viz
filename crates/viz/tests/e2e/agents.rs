//! Black-box delegation, bot wakeup, and ACP-hosted MCP tests.

use std::{
    fs, thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

use super::support::Sandbox;

const QUESTION_EXIT: i32 = 6;
const CANCELLED_EXIT: i32 = 4;
const UNREACHABLE_EXIT: i32 = 9;
const POLL: Duration = Duration::from_secs(20);

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end subagent workflow reads in order"
)]
fn local_subagents_spawn_list_wait_send_answer_and_cancel() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let parent = launch_thread(&sandbox, &work, "Parent")?;

    let child = spawn_child(&sandbox, &parent, "Child", "first-key", "first")?;
    let child_id = child_thread(&child)?;
    ensure_eq(&child["child"]["env"], &json!("test"), "child env")?;
    ensure_eq(
        &child["parent"]["thread_id"],
        &json!(parent),
        "spawn parent",
    )?;
    ensure_eq(&child["title"], &json!("Child"), "child title")?;

    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(&outcome["outcome"], &json!("completed"), "wait outcome")?;
    ensure_eq(&outcome["status"], &json!("completed"), "turn status")?;
    ensure!(
        outcome["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("echo: first")),
        "wait answer: {outcome}"
    );

    let detail = sandbox.json(&["thread", "show", &child_id])?;
    ensure_eq(
        &detail["summary"]["parent"]["thread_id"],
        &json!(parent),
        "stored parent ref",
    )?;
    let page = sandbox.json(&["thread", "read", &child_id])?;
    let entries = page["entries"].as_array().context("child entries")?;
    let prompt = entries
        .iter()
        .find(|entry| entry["data"]["kind"] == "prompt")
        .context("child prompt entry")?;
    ensure_eq(&prompt["data"]["origin"], &json!("agent"), "prompt origin")?;
    ensure_eq(&prompt["data"]["text"], &json!("first"), "prompt text")?;
    ensure!(
        entries.iter().any(|entry| {
            entry["data"]["kind"] == "text"
                && entry["data"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("echo: first"))
        }),
        "child text entry: {page}"
    );

    let shown = sandbox.json(&["agent", "show", &child_id])?;
    ensure_eq(&shown["title"], &json!("Child"), "shown title")?;
    ensure_eq(&shown["status"], &json!("idle"), "shown status")?;
    ensure_eq(
        &shown["last_answer"],
        &json!("echo: first"),
        "shown last answer",
    )?;
    ensure_eq(
        &shown["parent"]["thread_id"],
        &json!(parent),
        "shown parent",
    )?;
    let listed = sandbox.json(&["agent", "list", "--parent", &parent])?;
    ensure_eq(&listed.as_array().map(Vec::len), &Some(1), "list len")?;
    ensure_eq(
        &listed[0]["child"]["thread_id"],
        &json!(child_id),
        "listed child",
    )?;

    let duplicate = spawn_child(&sandbox, &parent, "Duplicate", "first-key", "second")?;
    ensure_eq(
        &child_thread(&duplicate)?,
        &child_id,
        "dedup key returns same child",
    )?;
    ensure_eq(&duplicate["title"], &json!("Child"), "dedup title")?;
    let listed = sandbox.json(&["agent", "list", "--parent", &parent])?;
    ensure_eq(&listed.as_array().map(Vec::len), &Some(1), "dedup list len")?;

    let sent = sandbox.json(&["agent", "send", &child_id, "second"])?;
    ensure_eq(&sent["thread_id"], &json!(child_id), "send thread")?;
    ensure_eq(&sent["origin"], &json!("agent"), "send origin")?;
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: second"),
        "follow-up answer",
    )?;
    let shown = sandbox.json(&["agent", "show", &child_id])?;
    ensure_eq(
        &shown["last_answer"],
        &json!("echo: second"),
        "updated last answer",
    )?;

    let permission = spawn_child(
        &sandbox,
        &parent,
        "Permission",
        "permission-key",
        "approve-choices",
    )?;
    let permission_id = child_thread(&permission)?;
    let (code, question) =
        sandbox.json_status(&["agent", "wait", &permission_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "permission wait exit")?;
    ensure_eq(
        &question["outcome"],
        &json!("waiting_question"),
        "permission outcome",
    )?;
    ensure_eq(
        &question["question"]["kind"],
        &json!("permission"),
        "permission kind",
    )?;
    let request = question["question"]["id"]
        .as_str()
        .context("permission request id")?
        .to_owned();
    let option = question["question"]["options"]
        .as_array()
        .context("permission options")?
        .iter()
        .find(|option| option["kind"] == "allow_once")
        .context("allow_once choice")?["id"]
        .as_str()
        .context("allow_once id")?
        .to_owned();
    sandbox.json(&[
        "agent",
        "answer",
        &permission_id,
        &request,
        "--option",
        &option,
    ])?;
    let outcome = sandbox.json(&["agent", "wait", &permission_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: outcome=allow"),
        "permission answer",
    )?;

    let form = spawn_child(&sandbox, &parent, "Form", "form-key", "ask")?;
    let form_id = child_thread(&form)?;
    let (code, question) = sandbox.json_status(&["agent", "wait", &form_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "form wait exit")?;
    ensure_eq(&question["question"]["kind"], &json!("form"), "form kind")?;
    ensure_eq(
        &question["question"]["message"],
        &json!("Which color?"),
        "form message",
    )?;
    let request = question["question"]["id"]
        .as_str()
        .context("form request id")?
        .to_owned();
    sandbox.json(&[
        "agent",
        "answer",
        &form_id,
        &request,
        "--field",
        "color=red",
    ])?;
    let outcome = sandbox.json(&["agent", "wait", &form_id, "--timeout", "20"])?;
    ensure_eq(&outcome["answer"], &json!("echo: color red"), "form answer")?;

    let cancel = spawn_child(&sandbox, &parent, "Cancel", "cancel-key", "wait-cancel")?;
    let cancel_id = child_thread(&cancel)?;
    poll(&sandbox, &["thread", "show", &cancel_id], |detail| {
        Ok(detail["summary"]["status"] == json!("working"))
    })?;
    sandbox.json(&["agent", "cancel", &cancel_id])?;
    let (code, outcome) = sandbox.json_status(&["agent", "wait", &cancel_id, "--timeout", "20"])?;
    ensure_eq(&code, &CANCELLED_EXIT, "cancelled wait exit")?;
    ensure_eq(&outcome["status"], &json!("cancelled"), "cancelled status")?;
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one ACP-hosted MCP tool round trip reads in order"
)]
fn acp_hosted_mcp_tools_act_as_the_session_thread() -> Result<()> {
    let sandbox = Sandbox::start_configured("test", |root| {
        let env_file = root.join("mcp-env");
        fs::write(&env_file, "acp\n")?;
        Ok(format!(
            "[server.harnesses.echo.env]\nECHO_ACP_MCP = {{ file = {} }}\n",
            serde_json::to_string(env_file.to_str().context("env path UTF-8")?)?
        ))
    })?;
    let work = sandbox.work_str();
    let parent = launch_thread(&sandbox, &work, "MCP parent")?;

    sandbox.json(&["thread", "send", &parent, "mcp tools"])?;
    let outcome = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    let answer = outcome["answer"].as_str().context("mcp tools answer")?;
    for tool in [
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
        ensure!(answer.contains(tool), "missing tool {tool}: {answer}");
    }

    let spawn = r#"{"prompt":"from acp mcp","title":"MCP child","key":"mcp-key"}"#;
    sandbox.json(&[
        "thread",
        "send",
        &parent,
        &format!("mcp agent_spawn {spawn}"),
    ])?;
    let outcome = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    ensure!(
        outcome["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("MCP child")),
        "mcp spawn answer: {outcome}"
    );
    let listed = sandbox.json(&["agent", "list", "--parent", &parent])?;
    let children = listed.as_array().context("mcp child list")?;
    ensure_eq(&children.len(), &1, "mcp child count")?;
    ensure_eq(
        &children[0]["title"],
        &json!("MCP child"),
        "mcp child title",
    )?;
    let child_id = children[0]["child"]["thread_id"]
        .as_str()
        .context("mcp child id")?
        .to_owned();
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: from acp mcp"),
        "mcp child answer",
    )?;
    Ok(())
}

#[test]
fn bot_home_records_task_result_and_runs_wakeup_turn() -> Result<()> {
    let sandbox = Sandbox::start_with_extra("[bots.keeper]\nname = \"Keeper\"\n")?;
    let threads = sandbox.json(&["thread", "list"])?;
    let home = threads
        .as_array()
        .context("thread list")?
        .iter()
        .find(|thread| thread["bot"] == "keeper")
        .context("keeper home thread")?["id"]
        .as_str()
        .context("home id")?
        .to_owned();

    let child = spawn_child(&sandbox, &home, "Wake task", "wake-key", "wake child")?;
    let child_id = child_thread(&child)?;
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: wake child"),
        "wake child answer",
    )?;

    let page = poll(&sandbox, &["thread", "read", &home], |page| {
        Ok(home_wakeup_done(
            page,
            &child_id,
            "Wake task",
            "echo: wake child",
        ))
    })?;
    ensure!(
        home_wakeup_done(&page, &child_id, "Wake task", "echo: wake child"),
        "local wakeup missing: {page}"
    );
    let turns = page["turns"].as_array().context("home turns")?;
    ensure!(
        turns.iter().any(|turn| {
            turn["origin"] == "agent"
                && turn["prompt"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Wake task"))
        }),
        "wakeup turn missing: {page}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one two-daemon peer delegation scenario reads in order"
)]
fn peer_delegation_runs_on_second_daemon_and_fails_when_offline() -> Result<()> {
    let peer = Sandbox::start_configured("peer", |_root| Ok(String::new()))?;
    let peer_endpoint = peer.endpoint()?;
    let parent = Sandbox::start_configured("test", move |root| {
        let missing_endpoint = format!(
            "unix:{}",
            root.join("missing.sock")
                .to_str()
                .context("missing socket UTF-8")?
        );
        Ok(format!(
            "[environments.peer]\nendpoint = {}\n\n[environments.offline]\nendpoint = {}\n",
            serde_json::to_string(&peer_endpoint)?,
            serde_json::to_string(&missing_endpoint)?,
        ))
    })?;
    let work = parent.work_str();
    let parent_thread = launch_thread(&parent, &work, "Peer parent")?;

    let child = parent.json(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "peer",
        "--title",
        "Peer child",
        "--key",
        "peer-key",
        "remote task",
    ])?;
    let child_id = child_thread(&child)?;
    ensure_eq(&child["child"]["env"], &json!("peer"), "peer child env")?;
    ensure_eq(
        &parent.json(&["thread", "show", &child_id]).ok().is_some(),
        &false,
        "child is not in the parent daemon's thread store",
    )?;
    ensure_eq(
        &peer.json(&["thread", "show", &child_id])?["summary"]["id"],
        &json!(child_id),
        "child thread exists on peer",
    )?;

    let outcome = parent.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["outcome"],
        &json!("completed"),
        "peer wait outcome",
    )?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: remote task"),
        "peer child answer",
    )?;

    let shown = parent.json(&["agent", "show", &child_id])?;
    ensure_eq(&shown["title"], &json!("Peer child"), "peer shown title")?;
    ensure_eq(&shown["status"], &json!("idle"), "peer shown status")?;
    ensure_eq(
        &shown["last_answer"],
        &json!("echo: remote task"),
        "peer shown answer",
    )?;
    ensure_eq(
        &shown["parent"]["thread_id"],
        &json!(parent_thread),
        "peer shown parent",
    )?;
    let listed = parent.json(&["agent", "list", "--parent", &parent_thread])?;
    ensure_eq(&listed.as_array().map(Vec::len), &Some(1), "peer list len")?;
    ensure_eq(&listed[0]["child"]["env"], &json!("peer"), "peer list env")?;

    let sent = parent.json(&["agent", "send", &child_id, "follow up"])?;
    ensure_eq(&sent["thread_id"], &json!(child_id), "peer send thread")?;
    let outcome = parent.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: follow up"),
        "peer follow-up answer",
    )?;

    let permission = parent.json(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "peer",
        "--title",
        "Peer permission",
        "--key",
        "peer-permission",
        "approve-choices",
    ])?;
    let permission_id = child_thread(&permission)?;
    let (code, question) =
        parent.json_status(&["agent", "wait", &permission_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "peer permission wait exit")?;
    let request = question["question"]["id"]
        .as_str()
        .context("peer permission id")?
        .to_owned();
    let option = question["question"]["options"]
        .as_array()
        .context("peer permission options")?
        .iter()
        .find(|option| option["kind"] == "allow_once")
        .context("peer allow_once")?["id"]
        .as_str()
        .context("peer allow_once id")?
        .to_owned();
    parent.json(&[
        "agent",
        "answer",
        &permission_id,
        &request,
        "--option",
        &option,
    ])?;
    let outcome = parent.json(&["agent", "wait", &permission_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: outcome=allow"),
        "peer permission answer",
    )?;

    let started = Instant::now();
    let output = parent.command_output(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "offline",
        "offline task",
    ])?;
    let code = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure_eq(&code, &UNREACHABLE_EXIT, "offline peer exit")?;
    ensure!(
        stderr.to_ascii_lowercase().contains("unreachable")
            || stderr.to_ascii_lowercase().contains("unavailable"),
        "offline peer error: {stderr}"
    );
    ensure!(
        started.elapsed() < Duration::from_secs(2),
        "offline peer spawn took {:?}",
        started.elapsed()
    );
    let listed = parent.json(&["agent", "list", "--parent", &parent_thread])?;
    ensure_eq(
        &listed.as_array().map(Vec::len),
        &Some(2),
        "failed offline spawn records no child",
    )?;
    ensure!(
        listed
            .as_array()
            .is_some_and(|children| children.iter().all(|child| child["child"]["env"] == "peer")),
        "offline child leaked into list: {listed}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one isolated worktree spawn workflow reads in order"
)]
fn isolated_subagent_spawn_uses_a_managed_worktree() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    git(&work, &["init", "-q", "-b", "main"])?;
    fs::write(sandbox.work().join("note.txt"), "one\n")?;
    git(&work, &["add", "note.txt"])?;
    git(
        &work,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    )?;
    let parent = launch_thread(&sandbox, &work, "Isolation parent")?;
    let child = sandbox.json(&[
        "agent",
        "spawn",
        "--parent",
        &parent,
        "--title",
        "Isolated child",
        "--key",
        "isolated-key",
        "--worktree",
        "do isolated work",
    ])?;
    let child_id = child_thread(&child)?;
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: do isolated work"),
        "isolated child answer",
    )?;
    let detail = sandbox.json(&["thread", "show", &child_id])?;
    let worktree = detail["summary"]["worktree"]
        .as_str()
        .context("child worktree path")?;
    ensure!(
        worktree.contains("/worktrees/"),
        "managed worktree path: {worktree}"
    );
    ensure_eq(
        &detail["summary"]["cwd"],
        &json!(worktree),
        "child cwd is its worktree",
    )?;
    ensure!(
        std::path::Path::new(worktree).join("note.txt").is_file(),
        "worktree checkout has repository files"
    );
    ensure!(
        std::path::Path::new(worktree).join("stray.txt").is_file(),
        "child ran inside its worktree"
    );
    ensure!(
        !sandbox.work().join("stray.txt").exists(),
        "child did not write into the parent checkout"
    );
    let parent_detail = sandbox.json(&["thread", "show", &parent])?;
    ensure!(
        parent_detail["summary"]["worktree"].is_null(),
        "parent remains in its inherited checkout"
    );
    Ok(())
}

#[test]
fn peer_bot_home_wakes_when_remote_child_finishes() -> Result<()> {
    let peer = Sandbox::start_configured("peer", |_root| Ok(String::new()))?;
    let peer_endpoint = peer.endpoint()?;
    let parent = Sandbox::start_configured("test", move |_root| {
        Ok(format!(
            "[environments.peer]\nendpoint = {}\n\n[bots.keeper]\nname = \"Keeper\"\n",
            serde_json::to_string(&peer_endpoint)?,
        ))
    })?;
    let threads = parent.json(&["thread", "list"])?;
    let home = threads
        .as_array()
        .context("thread list")?
        .iter()
        .find(|thread| thread["bot"] == "keeper")
        .context("keeper home thread")?["id"]
        .as_str()
        .context("home id")?
        .to_owned();
    let child = parent.json(&[
        "agent",
        "spawn",
        "--parent",
        &home,
        "--env",
        "peer",
        "--title",
        "Peer wake",
        "--key",
        "peer-wake",
        "peer wake task",
    ])?;
    let child_id = child_thread(&child)?;
    let page = poll(&parent, &["thread", "read", &home], |page| {
        Ok(home_wakeup_done(
            page,
            &child_id,
            "Peer wake",
            "echo: peer wake task",
        ))
    })?;
    ensure!(
        home_wakeup_done(&page, &child_id, "Peer wake", "echo: peer wake task"),
        "peer wakeup missing: {page}"
    );
    Ok(())
}

#[test]
fn server_sessions_get_tools_over_stdio_fallback_when_acp_unavailable() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let parent = launch_thread(&sandbox, &work, "Stdio MCP parent")?;
    sandbox.json(&["thread", "send", &parent, "mcp tools"])?;
    let outcome = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    let answer = outcome["answer"]
        .as_str()
        .context("stdio mcp tools answer")?;
    for tool in [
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
        ensure!(answer.contains(tool), "missing tool {tool}: {answer}");
    }
    sandbox.json(&["thread", "send", &parent, "mcp agent_list {}"])?;
    let outcome = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    ensure!(
        outcome["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("children")),
        "stdio mcp agent_list answer: {outcome}"
    );
    Ok(())
}

fn home_wakeup_done(page: &Value, child_id: &str, title: &str, expected: &str) -> bool {
    let Some(entries) = page["entries"].as_array() else {
        return false;
    };
    let result = entries.iter().any(|entry| {
        entry["data"]["kind"] == "task_result"
            && entry["data"]["child"]["thread_id"] == json!(child_id)
            && entry["data"]["title"] == json!(title)
            && entry["data"]["status"] == json!("completed")
            && entry["data"]["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains(expected))
    });
    let wakeup = entries.iter().any(|entry| {
        entry["data"]["kind"] == "prompt"
            && entry["data"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(title))
    });
    let answered = entries.iter().any(|entry| {
        entry["data"]["kind"] == "text"
            && entry["data"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(title))
    });
    result && wakeup && answered
}

fn git(dir: &str, args: &[&str]) -> Result<()> {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .context("run git")?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn launch_thread(sandbox: &Sandbox, work: &str, title: &str) -> Result<String> {
    let detail = sandbox.json(&["thread", "launch", "--cwd", work, "--title", title])?;
    Ok(detail["summary"]["id"]
        .as_str()
        .context("launched thread id")?
        .to_owned())
}

fn spawn_child(
    sandbox: &Sandbox,
    parent: &str,
    title: &str,
    key: &str,
    prompt: &str,
) -> Result<Value> {
    sandbox.json(&[
        "agent", "spawn", "--parent", parent, "--title", title, "--key", key, prompt,
    ])
}

fn child_thread(value: &Value) -> Result<String> {
    Ok(value["child"]["thread_id"]
        .as_str()
        .context("child thread id")?
        .to_owned())
}

fn poll(
    sandbox: &Sandbox,
    args: &[&str],
    mut done: impl FnMut(&Value) -> Result<bool>,
) -> Result<Value> {
    let deadline = Instant::now() + POLL;
    loop {
        let value = sandbox.json(args)?;
        if done(&value)? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            bail!("timed out polling viz {args:?}; last value: {value}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn ensure_eq<T: PartialEq + std::fmt::Debug>(left: &T, right: &T, what: &str) -> Result<()> {
    ensure!(left == right, "{what}: expected {right:?}, got {left:?}");
    Ok(())
}
