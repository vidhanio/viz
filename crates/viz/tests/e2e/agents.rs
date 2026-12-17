//! Black-box delegation, bot wakeup, and ACP-hosted MCP tests.

use std::{
    fs,
    io::{self, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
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
        Path::new(worktree).join("note.txt").is_file(),
        "worktree checkout has repository files"
    );
    ensure!(
        Path::new(worktree).join("stray.txt").is_file(),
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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one two-turn bot wakeup workflow reads in order"
)]
fn overlapping_peer_turns_produce_two_associated_results_and_wakeups() -> Result<()> {
    let peer = Sandbox::start_configured("peer", |_root| Ok(String::new()))?;
    let peer_endpoint = peer.endpoint()?;
    let parent = Sandbox::start_configured("test", move |_root| {
        Ok(format!(
            "[environments.peer]\nendpoint = {}\n\n[bots.keeper]\nname = \"Keeper\"\n",
            serde_json::to_string(&peer_endpoint)?,
        ))
    })?;
    let home = parent
        .json(&["thread", "list"])?
        .as_array()
        .context("thread list")?
        .iter()
        .find(|thread| thread["bot"] == "keeper")
        .context("keeper home thread")?["id"]
        .as_str()
        .context("home id")?
        .to_owned();
    let gate_a = parent
        .work()
        .join("overlap-a")
        .to_str()
        .context("gate A UTF-8")?
        .to_owned();
    let gate_b = parent
        .work()
        .join("overlap-b")
        .to_str()
        .context("gate B UTF-8")?
        .to_owned();
    let child = parent.json(&[
        "agent",
        "spawn",
        "--parent",
        &home,
        "--env",
        "peer",
        "--title",
        "Overlap",
        "--key",
        "overlap-key",
        &format!("hold {gate_a}"),
    ])?;
    let child_id = child_thread(&child)?;
    wait_until(|| Path::new(&format!("{gate_a}.started")).is_file())?;
    let sent = parent.json(&["agent", "send", &child_id, &format!("hold {gate_b}")])?;
    ensure_eq(&sent["thread_id"], &json!(child_id), "second turn thread")?;
    fs::write(&gate_a, "go")?;
    wait_until(|| Path::new(&format!("{gate_b}.started")).is_file())?;
    let page = poll(&parent, &["thread", "read", &home], |page| {
        Ok(task_results(page)
            .iter()
            .any(|(_, summary)| summary.contains(&gate_a)))
    })?;
    ensure!(
        task_results(&page)
            .iter()
            .all(|(_, summary)| !summary.contains(&gate_b)),
        "turn B must not be recorded while still running: {page}"
    );
    fs::write(&gate_b, "go")?;
    let page = poll(&parent, &["thread", "read", &home], |page| {
        let results = task_results(page);
        let has_a = results.iter().any(|(_, summary)| summary.contains(&gate_a));
        let has_b = results.iter().any(|(_, summary)| summary.contains(&gate_b));
        let prompts = wakeup_prompts(page);
        let prompt_a = prompts.iter().any(|text| text.contains(&gate_a));
        let prompt_b = prompts.iter().any(|text| text.contains(&gate_b));
        let turns = page["turns"].as_array().cloned().unwrap_or_default();
        let turn_a = turns.iter().any(|turn| {
            turn["status"] == "completed"
                && turn["prompt"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(&gate_a))
        });
        let turn_b = turns.iter().any(|turn| {
            turn["status"] == "completed"
                && turn["prompt"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(&gate_b))
        });
        Ok(has_a && has_b && prompt_a && prompt_b && turn_a && turn_b)
    })?;
    let results = task_results(&page);
    ensure_eq(&results.len(), &2, "task result count")?;
    ensure!(
        results.iter().all(|(child, _)| child == &child_id),
        "task results belong to the child: {results:?}"
    );
    ensure_eq(
        &results
            .iter()
            .filter(|(_, summary)| summary.contains(&gate_a))
            .count(),
        &1,
        "turn A result count",
    )?;
    ensure_eq(
        &results
            .iter()
            .filter(|(_, summary)| summary.contains(&gate_b))
            .count(),
        &1,
        "turn B result count",
    )?;
    let prompts = wakeup_prompts(&page);
    ensure_eq(&prompts.len(), &2, "wakeup prompt count")?;
    ensure_eq(
        &prompts.iter().filter(|text| text.contains(&gate_a)).count(),
        &1,
        "turn A wakeup count",
    )?;
    ensure_eq(
        &prompts.iter().filter(|text| text.contains(&gate_b)).count(),
        &1,
        "turn B wakeup count",
    )?;
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one lost-reply proxy workflow reads in order"
)]
fn lost_keyed_spawn_reply_retry_creates_only_one_remote_child() -> Result<()> {
    let peer = Sandbox::start_configured("peer", |_root| Ok(String::new()))?;
    let peer_socket = PathBuf::from(
        peer.endpoint()?
            .strip_prefix("unix:")
            .context("peer endpoint")?,
    );
    let proxy_dir = tempfile::tempdir()?;
    let proxy_socket = proxy_dir.path().join("proxy.sock");
    let _proxy = FrameProxy::start(&proxy_socket, &peer_socket)?;
    let proxy_endpoint = format!("unix:{}", proxy_socket.to_str().context("proxy UTF-8")?);
    let parent = Sandbox::start_configured("test", move |_root| {
        Ok(format!(
            "[environments.peer]\nendpoint = {}\n",
            serde_json::to_string(&proxy_endpoint)?
        ))
    })?;
    let work = parent.work_str();
    let parent_thread = launch_thread(&parent, &work, "Retry parent")?;
    let first = parent.command_output(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "peer",
        "--title",
        "Retry once",
        "--key",
        "retry-key",
        "retry task",
    ])?;
    ensure!(
        !first.status.success(),
        "first spawn should lose its reply: {}",
        String::from_utf8_lossy(&first.stdout)
    );
    let before = parent.json(&["agent", "list", "--parent", &parent_thread])?;
    ensure_eq(
        &before.as_array().map(Vec::len),
        &Some(0),
        "parent list before retry",
    )?;
    let child = parent.json(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "peer",
        "--title",
        "Retry once",
        "--key",
        "retry-key",
        "retry task",
    ])?;
    let child_id = child_thread(&child)?;
    let outcome = parent.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure!(
        outcome["answer"] == json!("echo: retry task"),
        "retried child answer: {outcome}"
    );
    let listed = parent.json(&["agent", "list", "--parent", &parent_thread])?;
    ensure_eq(
        &listed.as_array().map(Vec::len),
        &Some(1),
        "parent child count",
    )?;
    let peer_threads = peer.json(&["thread", "list"])?;
    let remotes = peer_threads
        .as_array()
        .context("peer threads")?
        .iter()
        .filter(|thread| !thread["parent"].is_null())
        .count();
    ensure_eq(&remotes, &1, "remote child count")?;
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one atomic retry window workflow reads in order"
)]
fn retry_does_not_succeed_when_committed_thread_lacks_its_turn() -> Result<()> {
    let peer = Sandbox::start_configured("peer", |_root| Ok(String::new()))?;
    let peer_socket = PathBuf::from(
        peer.endpoint()?
            .strip_prefix("unix:")
            .context("peer endpoint")?,
    );
    let proxy_dir = tempfile::tempdir()?;
    let proxy_socket = proxy_dir.path().join("proxy.sock");
    let _proxy = FrameProxy::start_stripping_prompt(&proxy_socket, &peer_socket)?;
    let proxy_endpoint = format!("unix:{}", proxy_socket.to_str().context("proxy UTF-8")?);
    let parent = Sandbox::start_configured("test", move |_root| {
        Ok(format!(
            "[environments.peer]\nendpoint = {}\n",
            serde_json::to_string(&proxy_endpoint)?
        ))
    })?;
    let work = parent.work_str();
    let parent_thread = launch_thread(&parent, &work, "Window parent")?;
    let spawn = |sandbox: &Sandbox| {
        sandbox.command_output(&[
            "agent",
            "spawn",
            "--parent",
            &parent_thread,
            "--env",
            "peer",
            "--title",
            "Window child",
            "--key",
            "window-key",
            "window task",
        ])
    };
    let first = spawn(&parent)?;
    ensure!(
        !first.status.success(),
        "first spawn should lose its reply: {}",
        String::from_utf8_lossy(&first.stdout)
    );
    let retry = spawn(&parent)?;
    ensure!(
        !retry.status.success(),
        "retry must reject a committed thread without its initial turn: {}",
        String::from_utf8_lossy(&retry.stdout)
    );
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&retry.stdout),
        String::from_utf8_lossy(&retry.stderr)
    );
    ensure!(
        output.contains("initial turn") || output.contains("conflict"),
        "retry error should explain the missing initial turn: {output}"
    );
    let listed = parent.json(&["agent", "list", "--parent", &parent_thread])?;
    ensure_eq(
        &listed.as_array().map(Vec::len),
        &Some(0),
        "failed retry must not claim a child",
    )?;
    let peer_threads = peer.json(&["thread", "list"])?;
    let remote = peer_threads
        .as_array()
        .context("peer threads")?
        .iter()
        .find(|thread| !thread["parent"].is_null())
        .context("committed remote thread")?;
    let remote_id = remote["id"].as_str().context("remote thread id")?;
    let page = peer.json(&["thread", "read", remote_id])?;
    ensure_eq(
        &page["entries"].as_array().map(Vec::len),
        &Some(0),
        "committed thread should still have no entries",
    )?;
    Ok(())
}

#[test]
fn hung_peer_does_not_block_unrelated_local_spawn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let blackhole = Blackhole::start(dir.path())?;
    let endpoint = format!(
        "unix:{}",
        blackhole.path.to_str().context("blackhole path UTF-8")?
    );
    let parent = Sandbox::start_configured("test", move |_root| {
        Ok(format!(
            "[environments.blackhole]\nendpoint = {}\n",
            serde_json::to_string(&endpoint)?
        ))
    })?;
    let work = parent.work_str();
    let parent_thread = launch_thread(&parent, &work, "Hung parent")?;
    let remote_started = Instant::now();
    let remote = parent.spawn_command(&[
        "agent",
        "spawn",
        "--parent",
        &parent_thread,
        "--env",
        "blackhole",
        "hung task",
    ])?;
    wait_until(|| blackhole.accepted.load(Ordering::Acquire) > 0)?;
    let local_started = Instant::now();
    let local = spawn_child(&parent, &parent_thread, "Local", "local-key", "local task")?;
    let local_id = child_thread(&local)?;
    let outcome = parent.json(&["agent", "wait", &local_id, "--timeout", "20"])?;
    let local_elapsed = local_started.elapsed();
    ensure_eq(
        &outcome["answer"],
        &json!("echo: local task"),
        "local child answer",
    )?;
    ensure!(
        local_elapsed < Duration::from_secs(2),
        "local spawn took {local_elapsed:?} while hung peer was in flight"
    );
    let output = remote.wait_with_output()?;
    let total = remote_started.elapsed();
    ensure!(!output.status.success(), "hung peer spawn must time out");
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        stderr.to_ascii_lowercase().contains("did not answer")
            || stderr.to_ascii_lowercase().contains("timed out")
            || stderr.to_ascii_lowercase().contains("timeout"),
        "hung peer stderr: {stderr}"
    );
    ensure!(
        total < Duration::from_secs(10),
        "hung peer spawn was not bounded: {total:?}"
    );
    Ok(())
}

#[test]
fn hosted_mcp_empty_form_answer_matches_cli() -> Result<()> {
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

    let child = spawn_child(&sandbox, &parent, "MCP empty", "mcp-empty", "ask-empty")?;
    let child_id = child_thread(&child)?;
    let (code, question) = sandbox.json_status(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "hosted mcp question exit")?;
    let request = question["question"]["id"]
        .as_str()
        .context("hosted mcp request id")?
        .to_owned();
    let args = json!({
        "child": child_id,
        "request_id": request,
        "fields": {},
    });
    sandbox.json(&[
        "thread",
        "send",
        &parent,
        &format!("mcp agent_answer {args}"),
    ])?;
    let parent_outcome = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    ensure_eq(
        &parent_outcome["status"],
        &json!("completed"),
        "hosted mcp parent turn",
    )?;
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: empty accept"),
        "hosted mcp empty form answer",
    )?;

    let cli_child = spawn_child(&sandbox, &parent, "CLI empty", "cli-empty", "ask-empty")?;
    let cli_id = child_thread(&cli_child)?;
    let (code, question) = sandbox.json_status(&["agent", "wait", &cli_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "cli question exit")?;
    let request = question["question"]["id"]
        .as_str()
        .context("cli request id")?
        .to_owned();
    sandbox.json(&["agent", "answer", &cli_id, &request])?;
    let outcome = sandbox.json(&["agent", "wait", &cli_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: empty accept"),
        "cli empty form answer",
    )?;
    Ok(())
}

fn task_results(page: &Value) -> Vec<(String, String)> {
    page["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["data"]["kind"] == "task_result")
        .filter_map(|entry| {
            Some((
                entry["data"]["child"]["thread_id"].as_str()?.to_owned(),
                entry["data"]["summary"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn wakeup_prompts(page: &Value) -> Vec<String> {
    page["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["data"]["kind"] == "prompt")
        .filter_map(|entry| entry["data"]["text"].as_str().map(str::to_owned))
        .filter(|text| text.starts_with("Subagent "))
        .collect()
}

fn wait_until(mut ready: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if ready() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for condition");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct FrameProxy {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FrameProxy {
    fn start(path: &Path, target: &Path) -> Result<Self> {
        Self::started(path, target, false)
    }

    fn start_stripping_prompt(path: &Path, target: &Path) -> Result<Self> {
        Self::started(path, target, true)
    }

    fn started(path: &Path, target: &Path, strip_prompt: bool) -> Result<Self> {
        let listener = UnixListener::bind(path).context("bind proxy")?;
        listener
            .set_nonblocking(true)
            .context("nonblocking proxy")?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let target = target.to_path_buf();
        let drop_first = Arc::new(AtomicBool::new(true));
        let strip_first = Arc::new(AtomicBool::new(strip_prompt));
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        proxy_thread(
                            client,
                            target.clone(),
                            Arc::clone(&drop_first),
                            Arc::clone(&strip_first),
                        );
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for FrameProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

fn proxy_thread(
    client: UnixStream,
    target: PathBuf,
    drop_first: Arc<AtomicBool>,
    strip_first: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        if let Err(error) = proxy_connection(client, &target, &drop_first, &strip_first) {
            eprintln!("proxy connection failed: {error}");
        }
    });
}

fn proxy_connection(
    mut client: UnixStream,
    target: &Path,
    drop_first: &AtomicBool,
    strip_first: &AtomicBool,
) -> io::Result<()> {
    let mut peer = UnixStream::connect(target)?;
    let mut request = read_frame(&mut client)?;
    let value: Value = serde_json::from_slice(&request)?;
    let method = value["request"]["method"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if method == "thread.launch" && strip_first.swap(false, Ordering::AcqRel) {
        let mut value = value;
        value["request"]["prompt"] = Value::Null;
        value["request"]["turn_id"] = Value::Null;
        request = serde_json::to_vec(&value)?;
    }
    write_frame(&mut peer, &request)?;
    let response = loop {
        let frame = read_frame(&mut peer)?;
        let value: Value = serde_json::from_slice(&frame)?;
        if value["type"] == "response" {
            break frame;
        }
        write_frame(&mut client, &frame)?;
    };
    if method == "thread.launch" && drop_first.swap(false, Ordering::AcqRel) {
        return Ok(());
    }
    write_frame(&mut client, &response)
}

fn read_frame(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length)?;
    let length = usize::try_from(u32::from_be_bytes(length))
        .map_err(|_err| io::Error::new(io::ErrorKind::InvalidData, "frame length"))?;
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body)?;
    Ok(body)
}

fn write_frame(stream: &mut UnixStream, body: &[u8]) -> io::Result<()> {
    let length = u32::try_from(body.len())
        .map_err(|_err| io::Error::new(io::ErrorKind::InvalidInput, "frame length"))?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

struct Blackhole {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accepted: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Blackhole {
    fn start(dir: &Path) -> Result<Self> {
        let path = dir.join("blackhole.sock");
        let listener = UnixListener::bind(&path).context("bind blackhole")?;
        listener
            .set_nonblocking(true)
            .context("nonblocking blackhole")?;
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let thread_stop = Arc::clone(&stop);
        let thread_accepted = Arc::clone(&accepted);
        let thread = thread::spawn(move || {
            let mut held = Vec::new();
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_accepted.fetch_add(1, Ordering::AcqRel);
                        held.push(stream);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });
        Ok(Self {
            path,
            stop,
            accepted,
            thread: Some(thread),
        })
    }
}

impl Drop for Blackhole {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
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

/// Runs `command` in `thread`'s harness as its shell tool would and returns
/// what the harness saw: `exit=<code>` and the command's output.
fn harness_shell(sandbox: &Sandbox, on: &[&str], thread: &str, command: &str) -> Result<String> {
    let prompt = format!("sh {command}");
    let send = [on, &["thread", "send", thread, &prompt]].concat();
    sandbox.json(&send)?;
    let wait = [on, &["thread", "wait", thread, "--timeout", "30"]].concat();
    let outcome = sandbox.json(&wait)?;
    ensure_eq(
        &outcome["status"],
        &json!("completed"),
        "harness shell turn",
    )?;
    Ok(outcome["answer"]
        .as_str()
        .context("harness shell answer")?
        .to_owned())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one harness-run CLI workflow reads in order"
)]
fn harness_cli_acts_as_the_calling_thread_on_its_daemon() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let parent = launch_thread(&sandbox, &work, "CLI parent")?;
    // A client default environment applies to the user's own commands but
    // not to those a harness runs: those act on the daemon that ran it.
    sandbox.append_config("\n[client]\nenvironment = \"missing\"\n")?;
    let normal = sandbox.command_output(&["thread", "list"])?;
    ensure!(
        !normal.status.success(),
        "client environment must apply to the user's CLI"
    );
    let local: &[&str] = &["--on", "local"];

    let env = harness_shell(
        &sandbox,
        local,
        &parent,
        "printf '%s\\n%s\\n' \"$VIZ_THREAD\" \"$VIZ_CONFIG\"",
    )?;
    let config = sandbox.config_path().to_str().context("config UTF-8")?;
    ensure_eq(
        &env,
        &format!("echo: exit=0\n{parent}\n{config}\n"),
        "harness environment",
    )?;

    let spawned = harness_shell(
        &sandbox,
        local,
        &parent,
        "viz --json agent spawn --title 'CLI child' --key cli-key from harness cli",
    )?;
    ensure!(
        spawned.starts_with("echo: exit=0\n") && spawned.contains("CLI child"),
        "harness spawn: {spawned}"
    );
    let listed = sandbox.json(&["--on", "local", "agent", "list", "--parent", &parent])?;
    let children = listed.as_array().context("child list")?;
    ensure_eq(&children.len(), &1, "child count")?;
    ensure_eq(&children[0]["title"], &json!("CLI child"), "child title")?;
    let child_id = children[0]["child"]["thread_id"]
        .as_str()
        .context("child id")?
        .to_owned();
    let outcome = sandbox.json(&[
        "--on",
        "local",
        "agent",
        "wait",
        &child_id,
        "--timeout",
        "20",
    ])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: from harness cli"),
        "child answer",
    )?;

    let again = harness_shell(
        &sandbox,
        local,
        &parent,
        "viz --json agent spawn --title 'CLI child' --key cli-key from harness cli",
    )?;
    ensure!(again.contains(&child_id), "dedup key retry: {again}");
    let own = harness_shell(&sandbox, local, &parent, "viz agent list")?;
    ensure!(
        own.starts_with("echo: exit=0\n") && own.contains(&child_id),
        "harness agent list: {own}"
    );

    let outside = sandbox.command_output(&["--on", "local", "agent", "list"])?;
    ensure!(!outside.status.success(), "parent must be required outside");
    let stderr = String::from_utf8_lossy(&outside.stderr);
    ensure!(
        stderr.contains("--parent") && stderr.contains("VIZ_THREAD"),
        "missing parent error: {stderr}"
    );
    Ok(())
}

#[test]
fn harness_cli_answers_a_subagent_empty_form() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let parent = launch_thread(&sandbox, &work, "Answering parent")?;
    let child = spawn_child(&sandbox, &parent, "Empty form", "empty-key", "ask-empty")?;
    let child_id = child_thread(&child)?;
    let (code, question) = sandbox.json_status(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(&code, &QUESTION_EXIT, "question exit")?;
    let request = question["question"]["id"]
        .as_str()
        .context("request id")?
        .to_owned();
    let answered = harness_shell(
        &sandbox,
        &[],
        &parent,
        &format!("viz agent answer {child_id} {request}"),
    )?;
    ensure!(
        answered.starts_with("echo: exit=0\n"),
        "harness answer: {answered}"
    );
    let outcome = sandbox.json(&["agent", "wait", &child_id, "--timeout", "20"])?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: empty accept"),
        "empty form answer",
    )?;
    Ok(())
}

#[test]
fn harness_cli_reminders_default_to_the_calling_bot() -> Result<()> {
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
    let added = harness_shell(
        &sandbox,
        &[],
        &home,
        "viz --json remind add --in 3600 check the oven",
    )?;
    ensure!(
        added.contains("exit=0\n") && added.contains("check the oven"),
        "bot reminder: {added}"
    );
    let timers = sandbox.json(&["remind", "list", "--bot", "keeper"])?;
    ensure_eq(
        &timers.as_array().map(Vec::len),
        &Some(1),
        "keeper reminders",
    )?;

    let work = sandbox.work_str();
    let plain = launch_thread(&sandbox, &work, "Not a bot")?;
    let refused = harness_shell(&sandbox, &[], &plain, "viz remind add --in 60 nope")?;
    ensure!(
        !refused.contains("exit=0\n") && refused.contains("--bot"),
        "non-bot reminder: {refused}"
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
