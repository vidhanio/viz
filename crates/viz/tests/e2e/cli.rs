//! Black-box CLI tests over the real binary and isolated daemons.

use std::{
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

use super::support::Sandbox;

const EXIT_QUESTION: i32 = 6;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end CLI workflow reads in order"
)]
fn thread_lifecycle_and_json_shapes() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();

    let detail = sandbox.json(&["thread", "launch", "--cwd", &work, "--title", "Smoke"])?;
    ensure!(detail.is_object(), "thread detail is an object: {detail}");
    let summary = &detail["summary"];
    ensure_eq(
        &summary["settings"],
        &json!({"model": null, "thinking": null, "options": {}}),
        "unset settings",
    )?;
    ensure_eq(&summary["title"], &json!("Smoke"), "title")?;
    ensure_eq(&summary["repo"], &json!(work), "derived repo")?;
    let thread = summary["id"].as_str().context("thread id")?.to_owned();
    ensure!(thread.starts_with("thr_"), "thread id: {thread}");

    let list = sandbox.json(&["thread", "list"])?;
    let threads = list.as_array().context("thread list is an array")?;
    ensure!(
        threads
            .iter()
            .any(|row| row["id"] == thread && row["title"] == "Smoke"),
        "launched thread missing from list: {list}"
    );

    let shown = sandbox.json(&["thread", "show", &thread])?;
    for key in [
        "summary",
        "available_options",
        "commands",
        "pending_question",
        "running_turn",
    ] {
        ensure!(
            shown.get(key).is_some(),
            "thread show missing {key}: {shown}"
        );
    }

    let turn = sandbox.json(&["thread", "send", &thread, "hello"])?;
    let turn_id = turn["id"].as_str().context("turn id")?;
    ensure!(turn_id.starts_with("trn_"), "turn id: {turn_id}");
    ensure_eq(&turn["thread_id"], &json!(thread), "turn thread")?;
    ensure_eq(&turn["prompt"]["text"], &json!("hello"), "turn prompt")?;

    let outcome = sandbox.json(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(&outcome["outcome"], &json!("completed"), "wait outcome")?;
    ensure_eq(&outcome["status"], &json!("completed"), "turn status")?;
    ensure!(
        outcome["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("echo: hello")),
        "wait answer: {outcome}"
    );

    let page = sandbox.json(&["thread", "read", &thread])?;
    ensure!(page["has_more"].is_boolean(), "read has_more: {page}");
    let entries = page["entries"].as_array().context("entries array")?;
    let prompt = entries
        .iter()
        .find(|entry| entry["data"]["kind"] == "prompt")
        .context("prompt entry")?;
    ensure_eq(&prompt["data"]["text"], &json!("hello"), "prompt entry")?;
    let text = entries
        .iter()
        .find(|entry| entry["data"]["kind"] == "text")
        .context("text entry")?;
    ensure!(
        text["data"]["text"]
            .as_str()
            .is_some_and(|answer| answer.contains("echo: hello")),
        "text entry: {text}"
    );

    let hits = sandbox.json(&["search", "hello"])?;
    ensure!(
        hits.as_array().is_some_and(|hits| {
            hits.iter()
                .any(|hit| hit["thread_id"] == thread && hit["snippet"].is_string())
        }),
        "search hits: {hits}"
    );

    let harnesses = sandbox.json(&["harness", "list"])?;
    let harnesses = harnesses.as_array().context("harness list array")?;
    let echo = harnesses
        .iter()
        .find(|harness| harness["id"] == "echo")
        .context("echo harness")?;
    ensure_eq(&echo["default"], &json!(true), "echo default")?;
    ensure_eq(
        &echo["probe_state"],
        &json!({ "state": "ready" }),
        "echo probe state",
    )?;

    ensure_eq(&sandbox.json(&["remind", "list"])?, &json!([]), "reminders")?;

    let overflow = sandbox.command_output(&[
        "remind",
        "add",
        "--bot",
        "keeper",
        "--in",
        "999999999999999999",
        "hi",
    ])?;
    ensure!(!overflow.status.success(), "overflow reminder must fail");
    ensure!(
        String::from_utf8_lossy(&overflow.stderr).contains("overflows"),
        "overflow stderr: {}",
        String::from_utf8_lossy(&overflow.stderr)
    );

    let environments = sandbox.json(&["env", "list"])?;
    ensure!(
        environments.as_array().is_some_and(|environments| {
            environments
                .iter()
                .any(|environment| environment["name"] == "local" && environment["local"] == true)
        }),
        "env list: {environments}"
    );

    let repos = sandbox.json(&["repo", "list"])?;
    ensure!(
        repos.as_array().is_some_and(|repos| {
            repos
                .iter()
                .any(|repo| repo["repo"] == work && repo["thread_count"] == 1)
        }),
        "repo list: {repos}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one peer-routing workflow reads in order"
)]
fn environment_selection_routes_local_and_a_real_peer() -> Result<()> {
    let local = Sandbox::start()?;
    let other = Sandbox::start()?;
    local.add_environment("other", &other)?;
    local.add_local_alias("workstation")?;
    let local_work = local.work_str();
    let other_work = other.work_str();
    git(&local_work, &["init", "-q", "-b", "main"])?;
    git(&other_work, &["init", "-q", "-b", "main"])?;

    let local_id = local.launch(&local_work)?;
    let remote_detail = local.json(&[
        "--on",
        "other",
        "thread",
        "launch",
        "--cwd",
        &other_work,
        "--title",
        "Remote",
    ])?;
    let remote_id = remote_detail["summary"]["id"]
        .as_str()
        .context("remote thread id")?
        .to_owned();

    let other_list = other.json(&["thread", "list"])?;
    ensure!(
        other_list
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == remote_id)),
        "remote launch did not reach second daemon: {other_list}"
    );
    let local_list = local.json(&["thread", "list"])?;
    ensure!(
        local_list
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == local_id)
                && rows.iter().all(|row| row["id"] != remote_id)),
        "local list contamination: {local_list}"
    );

    let explicit_local = local.json(&["--on", "local", "thread", "list"])?;
    ensure!(
        explicit_local.as_array().is_some_and(|rows| {
            rows.iter().any(|row| row["id"] == local_id)
                && rows.iter().all(|row| row["id"] != remote_id)
        }),
        "--on local must select the local daemon: {explicit_local}"
    );
    let peer = local.json(&["--on", "other", "thread", "list"])?;
    ensure!(
        peer.as_array().is_some_and(|rows| {
            rows.iter().any(|row| row["id"] == remote_id)
                && rows.iter().all(|row| row["id"] != local_id)
        }),
        "--on other must select the peer daemon: {peer}"
    );

    let environments = local.json(&["env", "list"])?;
    let environments = environments.as_array().context("env list array")?;
    let other_entry = environments
        .iter()
        .find(|entry| entry["name"] == "other")
        .context("other environment entry")?;
    ensure_eq(
        &other_entry["endpoint"],
        &json!(other.endpoint()?),
        "other endpoint",
    )?;
    ensure_eq(&other_entry["local"], &json!(false), "other local flag")?;
    let alias_entry = environments
        .iter()
        .find(|entry| entry["name"] == "workstation")
        .context("local alias environment entry")?;
    ensure_eq(
        &alias_entry["endpoint"],
        &json!(local.endpoint()?),
        "alias endpoint",
    )?;
    ensure_eq(&alias_entry["local"], &json!(true), "alias local flag")?;

    let alias = local.json(&["--on", "workstation", "thread", "launch", "--cwd", "."])?;
    ensure_eq(&alias["summary"]["repo"], &json!(local_work), "alias cwd")?;

    let relative = local.command_output(&["--on", "other", "thread", "launch", "--cwd", "."])?;
    ensure!(!relative.status.success(), "remote relative cwd must fail");
    ensure!(
        String::from_utf8_lossy(&relative.stderr).contains("absolute"),
        "remote relative stderr: {}",
        String::from_utf8_lossy(&relative.stderr)
    );
    let implicit_cwd = local.command_output(&["--on", "other", "thread", "launch"])?;
    ensure!(
        !implicit_cwd.status.success(),
        "remote cwd default must fail"
    );

    let shown = local.json(&["--on", "other", "thread", "show", &remote_id])?;
    ensure_eq(
        &shown["summary"]["id"],
        &json!(remote_id),
        "remote thread target",
    )?;

    local.append_config("\n[client]\nenvironment = \"workstation\"\n")?;
    let default_alias = local.json(&["thread", "launch", "--cwd", "."])?;
    ensure_eq(
        &default_alias["summary"]["repo"],
        &json!(local_work),
        "default client alias cwd",
    )?;
    Ok(())
}

#[test]
fn form_questions_round_trip() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;

    sandbox.json(&["thread", "send", &thread, "ask"])?;
    let question = pending_question(&sandbox, &thread)?;
    ensure_eq(&question["kind"], &json!("form"), "form kind")?;
    ensure_eq(&question["message"], &json!("Which color?"), "form message")?;
    let request = question["id"].as_str().context("form request id")?;
    sandbox.json(&["thread", "answer", &thread, request, "--field", "color=red"])?;
    let outcome = wait_completed(&sandbox, &thread)?;
    ensure_eq(&outcome["answer"], &json!("echo: color red"), "form answer")?;
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one answer-validation workflow reads in order"
)]
fn answers_cover_empty_forms_typed_json_and_validation() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;

    sandbox.json(&["thread", "send", &thread, "ask-typed"])?;
    let question = pending_question(&sandbox, &thread)?;
    let request = question["id"].as_str().context("typed request id")?;
    sandbox.json(&[
        "thread",
        "answer",
        &thread,
        request,
        "--json-field",
        "ratio=1.5",
        "--json-field",
        "tags=[\"alpha\"]",
        "--field",
        "note=blue",
    ])?;
    let outcome = wait_completed(&sandbox, &thread)?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: typed ratio=1.5 tags=alpha note=blue"),
        "typed answer",
    )?;

    sandbox.json(&["thread", "send", &thread, "ask-empty"])?;
    let question = pending_question(&sandbox, &thread)?;
    ensure_eq(
        &question["fields"].as_array().map(Vec::len),
        &Some(0),
        "empty form fields",
    )?;
    let request = question["id"].as_str().context("empty request id")?;
    sandbox.json(&["thread", "answer", &thread, request])?;
    let outcome = wait_completed(&sandbox, &thread)?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: empty accept"),
        "empty form",
    )?;

    let duplicate = sandbox.command_output(&[
        "thread",
        "answer",
        &thread,
        "req_01900000-0000-7000-8000-000000000000",
        "--field",
        "color=red",
        "--field",
        "color=blue",
    ])?;
    ensure!(!duplicate.status.success(), "duplicate field must fail");
    ensure!(
        String::from_utf8_lossy(&duplicate.stderr).contains("given more than once"),
        "duplicate stderr: {}",
        String::from_utf8_lossy(&duplicate.stderr)
    );

    let conflicting = sandbox.command_output(&[
        "thread",
        "answer",
        &thread,
        "req_01900000-0000-7000-8000-000000000000",
        "--field",
        "color=red",
        "--decline",
    ])?;
    ensure!(!conflicting.status.success(), "conflicting modes must fail");
    ensure!(
        String::from_utf8_lossy(&conflicting.stderr).contains("contradictory answer choices"),
        "conflicting stderr: {}",
        String::from_utf8_lossy(&conflicting.stderr)
    );
    Ok(())
}

#[test]
fn failed_wait_human_output_keeps_partial_text() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    sandbox.json(&["thread", "send", &thread, "crash"])?;
    let output = sandbox.command_output(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(&output.status.code(), &Some(3), "failed wait exit code")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        stdout.contains("failed:"),
        "failed outcome missing: {stdout}"
    );
    ensure!(
        stdout.contains("partial answer:\nbefore crash"),
        "partial answer missing: {stdout}"
    );
    Ok(())
}

#[test]
fn stopped_turn_wait_exits_cancelled() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;

    sandbox.json(&["thread", "send", &thread, "wait-cancel"])?;
    let stop = sandbox.command_output(&["thread", "stop", &thread])?;
    ensure!(stop.status.success(), "stop failed");
    ensure!(
        String::from_utf8_lossy(&stop.stdout).contains("stop requested"),
        "stop text: {}",
        String::from_utf8_lossy(&stop.stdout)
    );
    let (code, outcome) = sandbox.json_status(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(&code, &4, "cancelled exit code")?;
    ensure_eq(&outcome["outcome"], &json!("completed"), "wait outcome")?;
    ensure_eq(&outcome["status"], &json!("cancelled"), "turn status")?;
    Ok(())
}

fn pending_question(sandbox: &Sandbox, thread: &str) -> Result<Value> {
    let (code, outcome) = sandbox.json_status(&["thread", "wait", thread, "--timeout", "20"])?;
    ensure_eq(&code, &EXIT_QUESTION, "question exit code")?;
    ensure_eq(
        &outcome["outcome"],
        &json!("waiting_question"),
        "question outcome",
    )?;
    Ok(outcome["question"].clone())
}

fn wait_completed(sandbox: &Sandbox, thread: &str) -> Result<Value> {
    let outcome = sandbox.json(&["thread", "wait", thread, "--timeout", "20"])?;
    ensure_eq(&outcome["outcome"], &json!("completed"), "wait outcome")?;
    Ok(outcome)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one CLI fork and worktree workflow reads in order"
)]
fn thread_fork_and_worktree_launch() -> Result<()> {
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

    let source = sandbox.json(&["thread", "launch", "--cwd", &work, "--title", "Source"])?;
    let source_id = source["summary"]["id"]
        .as_str()
        .context("source thread id")?
        .to_owned();
    sandbox.json(&["thread", "send", &source_id, "hello"])?;
    let outcome = sandbox.json(&["thread", "wait", &source_id, "--timeout", "20"])?;
    ensure_eq(&outcome["answer"], &json!("echo: hello"), "source answer")?;

    let forked = sandbox.json(&["thread", "fork", &source_id, "--title", "Fork"])?;
    let fork_id = forked["summary"]["id"]
        .as_str()
        .context("forked thread id")?
        .to_owned();
    ensure!(fork_id != source_id, "fork must be a new thread");
    ensure_eq(&forked["summary"]["title"], &json!("Fork"), "fork title")?;
    ensure_eq(
        &forked["summary"]["cwd"],
        &source["summary"]["cwd"],
        "fork cwd",
    )?;
    ensure_eq(
        &forked["summary"]["repo"],
        &source["summary"]["repo"],
        "fork repo",
    )?;
    let page = sandbox.json(&["thread", "read", &fork_id])?;
    ensure!(
        page["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["data"]["kind"] == "prompt" && entry["data"]["text"] == "hello"
            })),
        "forked transcript: {page}"
    );
    sandbox.json(&["thread", "send", &fork_id, "next"])?;
    let outcome = sandbox.json(&["thread", "wait", &fork_id, "--timeout", "20"])?;
    let answer = outcome["answer"].as_str().context("fork answer")?;
    ensure!(
        answer.contains("</context>")
            && answer.contains("user: hello")
            && answer.contains("assistant: echo: hello"),
        "fork must be seeded from the source transcript: {answer}"
    );

    let worktree = sandbox.json(&[
        "thread",
        "launch",
        "--cwd",
        &work,
        "--title",
        "Worktree",
        "--worktree-branch",
        "feature/cli",
    ])?;
    ensure_eq(
        &worktree["summary"]["repo"],
        &source["summary"]["repo"],
        "worktree repo grouping",
    )?;
    let checkout = worktree["summary"]["worktree"]
        .as_str()
        .context("worktree path")?;
    ensure!(
        checkout.ends_with("worktrees/") || checkout.contains("/worktrees/"),
        "managed worktree path: {checkout}"
    );
    ensure!(
        Path::new(checkout).join("note.txt").is_file(),
        "worktree checkout exists: {checkout}"
    );
    Ok(())
}

#[test]
fn usage_reports_empty_subscriptions_without_providers() -> Result<()> {
    let sandbox = Sandbox::start()?;
    ensure_eq(
        &sandbox.json(&["usage"])?,
        &json!([]),
        "usage subscriptions",
    )?;
    ensure_eq(
        &sandbox.json(&["usage", "--refresh"])?,
        &json!([]),
        "refreshed subscriptions",
    )?;
    Ok(())
}

#[test]
fn plan_entries_render_as_a_checklist() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    sandbox.json(&["thread", "send", &thread, "plan"])?;
    let outcome = sandbox.json(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(&outcome["status"], &json!("completed"), "plan turn status")?;
    let output = sandbox.command_output(&["thread", "read", &thread])?;
    ensure!(
        output.status.success(),
        "thread read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        stdout.contains("[plan]\n  [x] inspect\n  [x] ship"),
        "plan checklist missing: {stdout}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one crash, restart, interrupted-wait, and fresh-send workflow reads in order"
)]
fn crashed_running_turn_is_interrupted_and_pending_steer_is_lost() -> Result<()> {
    let mut sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let parent = sandbox.launch(&work)?;
    let gate = sandbox.work().join("crash-gate");
    sandbox.json(&[
        "thread",
        "send",
        &parent,
        &format!("hold {}", gate.display()),
    ])?;
    let started = gate.with_extension("started");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        ensure!(Instant::now() < deadline, "held turn did not start");
        thread::sleep(Duration::from_millis(10));
    }
    sandbox.json(&["thread", "send", &parent, "after crash"])?;
    sandbox.crash()?;
    fs::write(&gate, "go")?;
    sandbox.restart()?;
    let (code, outcome) = sandbox.json_status(&["thread", "wait", &parent, "--timeout", "20"])?;
    ensure_eq(&code, &5, "interrupted turn exit code")?;
    ensure_eq(
        &outcome["status"],
        &json!("interrupted"),
        "interrupted turn status",
    )?;
    let fresh = sandbox.json(&["thread", "send", &parent, "after restart"])?;
    ensure_eq(
        &fresh["outcome"],
        &json!("started"),
        "fresh send after restart",
    )?;
    let completed = sandbox.json(&["thread", "wait", &parent, "--timeout", "20"])?;
    ensure_eq(
        &completed["status"],
        &json!("completed"),
        "fresh turn status",
    )?;
    ensure!(
        completed["answer"]
            .as_str()
            .is_some_and(|answer| answer.ends_with("after restart")),
        "fresh turn answer: {completed}"
    );
    let page = sandbox.json(&["thread", "read", &parent])?;
    let turns = page["turns"].as_array().context("thread turns")?;
    ensure!(
        turns
            .iter()
            .all(|turn| turn["prompt"]["text"] != json!("after crash")),
        "discarded pending steer must not persist a turn: {page}"
    );
    let entries = page["entries"].as_array().context("thread entries")?;
    ensure!(
        entries.iter().all(|entry| {
            !(entry["data"]["kind"] == json!("prompt")
                && entry["data"]["text"] == json!("after crash"))
        }),
        "discarded pending steer must not persist an entry: {page}"
    );
    ensure!(
        turns.iter().any(|turn| turn["status"] == "interrupted"
            && turn["prompt"]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("hold "))),
        "interrupted turn recorded: {page}"
    );
    ensure!(
        turns.iter().any(|turn| {
            turn["status"] == "completed" && turn["prompt"]["text"] == "after restart"
        }),
        "fresh turn completed: {page}"
    );
    Ok(())
}

fn git(work: &str, args: &[&str]) -> Result<()> {
    let mut command = Command::new("git");
    command.current_dir(work).args(args);
    let output = command.output().context("run git")?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test covers config env, thread env, explicit config, and both opt-in paths"
)]
fn debug_build_ignores_inherited_viz_config_and_thread_without_opt_in() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let config = sandbox.config_path().to_str().context("config UTF-8")?;

    let inherited = sandbox.command_output_without_config(
        &["--json", "thread", "list"],
        &[("VIZ_CONFIG", config), ("VIZ_THREAD", &thread)],
    )?;
    if cfg!(debug_assertions) {
        ensure!(
            !inherited.status.success(),
            "debug build must ignore inherited VIZ_CONFIG; stdout: {} stderr: {}",
            String::from_utf8_lossy(&inherited.stdout),
            String::from_utf8_lossy(&inherited.stderr)
        );
    } else {
        ensure!(
            inherited.status.success(),
            "release build honors inherited VIZ_CONFIG; stderr: {}",
            String::from_utf8_lossy(&inherited.stderr)
        );
    }

    let opted_in = sandbox.command_output_without_config(
        &["--json", "thread", "list"],
        &[("VIZ_CONFIG", config), ("VIZ_DEV_SANDBOX", "1")],
    )?;
    ensure!(
        opted_in.status.success(),
        "VIZ_DEV_SANDBOX=1 must honor inherited VIZ_CONFIG; stderr: {}",
        String::from_utf8_lossy(&opted_in.stderr)
    );
    let listed: Value = serde_json::from_slice(&opted_in.stdout)?;
    ensure!(
        listed
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == json!(thread))),
        "opted-in list missing thread: {listed}"
    );

    let explicit = sandbox.command_output_with_env(
        &[
            "--json",
            "agent",
            "spawn",
            "--title",
            "Ignored parent",
            "task",
        ],
        &[("VIZ_THREAD", &thread)],
    )?;
    if cfg!(debug_assertions) {
        ensure!(
            !explicit.status.success(),
            "debug build must ignore inherited VIZ_THREAD without opt-in"
        );
        let stderr = String::from_utf8_lossy(&explicit.stderr);
        ensure!(
            stderr.contains("no thread given"),
            "unexpected stderr: {stderr}"
        );
    } else {
        ensure!(
            explicit.status.success(),
            "release build honors inherited VIZ_THREAD; stderr: {}",
            String::from_utf8_lossy(&explicit.stderr)
        );
    }

    let explicit_opt_in = sandbox.command_output_with_env(
        &[
            "--json",
            "agent",
            "spawn",
            "--title",
            "Opt-in parent",
            "task",
        ],
        &[("VIZ_THREAD", &thread), ("VIZ_DEV_SANDBOX", "1")],
    )?;
    ensure!(
        explicit_opt_in.status.success(),
        "VIZ_DEV_SANDBOX=1 must honor inherited VIZ_THREAD; stderr: {}",
        String::from_utf8_lossy(&explicit_opt_in.stderr)
    );
    let spawned: Value = serde_json::from_slice(&explicit_opt_in.stdout)?;
    ensure_eq(
        &spawned["parent"]["thread_id"],
        &json!(thread),
        "spawned parent",
    )?;
    Ok(())
}

fn ensure_eq<T: PartialEq + std::fmt::Debug>(left: &T, right: &T, what: &str) -> Result<()> {
    ensure!(left == right, "{what}: expected {right:?}, got {left:?}");
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one CLI catalog workflow checks JSON, human, and refresh shapes in order"
)]
fn harness_list_and_refresh_render_catalog() -> Result<()> {
    let sandbox = Sandbox::start()?;

    let listed = sandbox.json(&["harness", "list"])?;
    let harnesses = listed.as_array().context("harness list array")?;
    let echo = harnesses
        .iter()
        .find(|harness| harness["id"] == "echo")
        .context("echo harness")?;
    ensure_eq(&echo["default"], &json!(true), "echo default")?;
    ensure_eq(
        &echo["probe_state"],
        &json!({ "state": "ready" }),
        "echo probe state",
    )?;
    let options = echo["options"].as_array().context("echo options array")?;
    for option_id in ["model", "speed", "verbose"] {
        ensure!(
            options
                .iter()
                .any(|option| option["id"] == json!(option_id)),
            "echo option {option_id} missing: {options:?}"
        );
    }
    ensure!(
        echo["model_thinking"]
            .as_object()
            .is_some_and(|thinking| thinking.contains_key("echo")),
        "echo model thinking catalog: {}",
        echo["model_thinking"]
    );

    let human = sandbox.command_output(&["harness", "list"])?;
    ensure!(human.status.success(), "human harness list failed");
    let stdout = String::from_utf8_lossy(&human.stdout);
    for needle in [
        "echo",
        "Echo",
        "(default)",
        "state: ready",
        "models:",
        "echo (Echo)",
        "deep",
        "thinking:",
        "options:",
        "speed",
        "Speed",
        "fast",
        "verbose",
        "Verbose",
    ] {
        ensure!(
            stdout.contains(needle),
            "human harness list missing {needle:?}: {stdout}"
        );
    }

    let refreshed = sandbox.json(&["harness", "refresh"])?;
    ensure!(
        refreshed.as_array().is_some_and(|harnesses| {
            harnesses.iter().any(|harness| {
                harness["id"] == "echo" && harness["probe_state"] == json!({ "state": "ready" })
            })
        }),
        "refreshed harness catalog: {refreshed}"
    );
    let human_refresh = sandbox.command_output(&["harness", "refresh"])?;
    ensure!(
        human_refresh.status.success(),
        "human harness refresh failed: {}",
        String::from_utf8_lossy(&human_refresh.stderr)
    );
    let stdout = String::from_utf8_lossy(&human_refresh.stdout);
    ensure!(
        stdout.contains("state: ready") && stdout.contains("speed"),
        "human harness refresh output: {stdout}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one CLI options workflow covers launch, set, and rejected options in order"
)]
fn thread_options_validate_through_the_catalog() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let before = sandbox.json(&["thread", "list"])?;
    let before_rows = before.as_array().map_or(0, Vec::len);

    let detail = sandbox.json(&[
        "thread",
        "launch",
        "--cwd",
        &work,
        "--title",
        "Options",
        "--option",
        "speed=fast",
        "--option",
        "verbose=true",
    ])?;
    ensure_eq(
        &detail["summary"]["settings"]["options"],
        &json!({
            "speed": { "select": "fast" },
            "verbose": { "boolean": true }
        }),
        "launch options",
    )?;
    let thread = detail["summary"]["id"]
        .as_str()
        .context("thread id")?
        .to_owned();
    sandbox.json(&["thread", "send", &thread, "hello"])?;
    let outcome = sandbox.json(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(
        &outcome["status"],
        &json!("completed"),
        "option turn status",
    )?;
    ensure_eq(
        &outcome["answer"],
        &json!("echo: hello"),
        "option turn answer",
    )?;

    let updated = sandbox.json(&["thread", "set", &thread, "--option", "speed=standard"])?;
    ensure_eq(
        &updated["summary"]["settings"]["options"],
        &json!({
            "speed": { "select": "standard" },
            "verbose": { "boolean": true }
        }),
        "updated options",
    )?;

    let invalid = sandbox.command_output(&[
        "thread",
        "launch",
        "--cwd",
        &work,
        "--option",
        "speed=turbo",
    ])?;
    ensure!(
        !invalid.status.success(),
        "invalid catalog option must fail"
    );
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    ensure!(
        stderr.contains("speed") || stderr.contains("turbo"),
        "invalid option stderr: {stderr}"
    );

    let malformed =
        sandbox.command_output(&["thread", "launch", "--cwd", &work, "--option", "speed"])?;
    ensure!(!malformed.status.success(), "malformed option must fail");
    let stderr = String::from_utf8_lossy(&malformed.stderr);
    ensure!(
        stderr.contains("KEY=VALUE"),
        "malformed option stderr: {stderr}"
    );

    let after = sandbox.json(&["thread", "list"])?;
    let after_rows = after.as_array().map_or(0, Vec::len);
    ensure_eq(
        &after_rows,
        &(before_rows + 1),
        "invalid options must create zero threads",
    )?;
    Ok(())
}

#[test]
fn tui_pty_smoke_restores_terminal() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let editor = editor_script();
    let visual = format!("{} rewrite-fixed", editor.display());
    let mut pty = sandbox.spawn_tui_pty(&thread, &[("VISUAL", visual.as_str())])?;
    wait_for_tui_ready(&mut pty)?;
    pty.send(&[0x07])?;
    pty.wait_output(b"edited via editor", Duration::from_secs(10))?;
    pty.send(&[0x11])?;
    let status = pty.wait_exit(Duration::from_secs(10))?;
    ensure!(
        status.success(),
        "tui exit {status}; output:\n{}",
        String::from_utf8_lossy(pty.output())
    );
    let output = pty.output();
    let enter_alt = first_escape(output, b"\x1b[?1049h")?;
    let mouse_on = first_escape(output, b"\x1b[?1000h")?;
    let paste_on = first_escape(output, b"\x1b[?2004h")?;
    let hide_cursor = first_escape(output, b"\x1b[?25l")?;
    let paste_off = last_escape(output, b"\x1b[?2004l")?;
    let mouse_off = last_escape(output, b"\x1b[?1000l")?;
    let leave_alt = last_escape(output, b"\x1b[?1049l")?;
    let show_cursor = last_escape(output, b"\x1b[?25h")?;
    ensure!(
        enter_alt < mouse_on && mouse_on < paste_on && paste_on < hide_cursor,
        "terminal setup escapes out of order: {output:?}"
    );
    ensure!(
        paste_off < mouse_off && mouse_off < leave_alt && leave_alt < show_cursor,
        "terminal restore escapes out of order: {output:?}"
    );
    for sequence in [
        b"\x1b[?1049h".as_slice(),
        b"\x1b[?1049l".as_slice(),
        b"\x1b[?1000h".as_slice(),
        b"\x1b[?1000l".as_slice(),
        b"\x1b[?2004h".as_slice(),
        b"\x1b[?2004l".as_slice(),
    ] {
        ensure!(
            count_escapes(output, sequence) >= 2,
            "editor handoff did not cycle terminal escape {sequence:?} twice; output:\n{}",
            String::from_utf8_lossy(output)
        );
    }
    ensure!(
        pty.termios_restored()?,
        "terminal attributes were not restored"
    );
    Ok(())
}

#[test]
fn tui_pty_skips_terminal_probes_under_multiplexers_and_dumb_term() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    for env in [
        &[("TERM", "xterm-256color"), ("TMUX", "1")][..],
        &[("TERM", "xterm-256color"), ("ZELLIJ", "")][..],
        &[("TERM", "dumb")][..],
    ] {
        let mut pty = sandbox.spawn_tui_pty(&thread, env)?;
        wait_for_tui_ready(&mut pty)?;
        pty.send(&[0x11])?;
        let status = pty.wait_exit(Duration::from_secs(5))?;
        ensure!(
            status.success(),
            "tui exit {status} for env {env:?}; output:\n{}",
            String::from_utf8_lossy(pty.output())
        );
        ensure!(
            pty.termios_restored()?,
            "terminal attributes were not restored for env {env:?}"
        );
        let output = pty.output();
        for query in [
            b"\x1b[6n".as_slice(),
            b"\x1b[?u".as_slice(),
            b"\x1b[c".as_slice(),
        ] {
            ensure!(
                !output.windows(query.len()).any(|window| window == query),
                "terminal probe sequence {query:?} emitted under {env:?}"
            );
        }
    }
    Ok(())
}

fn editor_script() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/e2e/editor.sh")
}

fn wait_for_tui_ready(pty: &mut super::support::PtySession) -> Result<()> {
    // Guard::enter enables raw mode before entering the alternate screen.
    pty.wait_output(b"\x1b[?1049h", Duration::from_secs(10))
}

fn read_draft(path: &Path) -> Result<String> {
    let file: Value = serde_json::from_slice(&fs::read(path)?)?;
    Ok(file["drafts"][0]["text"]
        .as_str()
        .context("thread draft")?
        .to_owned())
}
fn wait_for_draft(draft: &Path, expected: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match read_draft(draft) {
            Ok(text) if text == expected => return Ok(()),
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(text) => bail!(
                "timed out waiting for draft {} == {expected:?}; got {text:?}",
                draft.display()
            ),
            Err(error) => bail!(
                "timed out waiting for draft {} == {expected:?}: {error}",
                draft.display()
            ),
        }
    }
}

fn ensure_pty_editor_success(pty: &mut super::support::PtySession, needle: &[u8]) -> Result<()> {
    pty.wait_output(needle, Duration::from_secs(10))?;
    pty.send(&[0x11])?;
    let status = pty.wait_exit(Duration::from_secs(10))?;
    ensure!(
        status.success(),
        "tui exit {status}; output:\n{}",
        String::from_utf8_lossy(pty.output())
    );
    ensure!(
        pty.termios_restored()?,
        "terminal attributes were not restored"
    );
    Ok(())
}

#[test]
fn tui_pty_editor_visual_args_beat_editor_and_verify_draft() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let draft = sandbox.draft_path();
    let draft_text = draft.to_string_lossy().into_owned();
    let editor = editor_script();
    let visual = format!("{} check before from-visual", editor.display());
    let fallback = format!("{} check before from-editor", editor.display());
    let env = [
        ("VISUAL", visual.as_str()),
        ("EDITOR", fallback.as_str()),
        ("DRAFT_PATH", draft_text.as_str()),
        ("EXPECT_DRAFT", "before"),
    ];
    let mut pty = sandbox.spawn_tui_pty(&thread, &env)?;
    wait_for_tui_ready(&mut pty)?;
    pty.send(b"before")?;
    wait_for_draft(&draft, "before")?;
    pty.send(&[0x07])?;
    pty.wait_output(b"from-visual", Duration::from_secs(10))?;
    wait_for_draft(&draft, "from-visual")?;
    ensure!(
        !pty.output()
            .windows(b"from-editor".len())
            .any(|window| window == b"from-editor"),
        "EDITOR ran despite VISUAL priority"
    );
    ensure_eq(
        &read_draft(&draft)?,
        &"from-visual".to_owned(),
        "draft flushed after editor",
    )?;
    pty.send(b"\r")?;
    pty.wait_output(b"echo: from-visual", Duration::from_secs(10))?;
    ensure_pty_editor_success(&mut pty, b"from-visual")?;
    Ok(())
}

#[test]
fn tui_pty_editor_empty_visual_falls_back_to_editor() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let draft = sandbox.draft_path();
    let draft_text = draft.to_string_lossy().into_owned();
    let editor = editor_script();
    let fallback = format!("{} check original from-editor", editor.display());
    let env = [
        ("VISUAL", ""),
        ("EDITOR", fallback.as_str()),
        ("DRAFT_PATH", draft_text.as_str()),
        ("EXPECT_DRAFT", "original"),
    ];
    let mut pty = sandbox.spawn_tui_pty(&thread, &env)?;
    wait_for_tui_ready(&mut pty)?;
    pty.send(b"original")?;
    wait_for_draft(&draft, "original")?;
    pty.send(&[0x07])?;
    pty.wait_output(b"from-editor", Duration::from_secs(10))?;
    wait_for_draft(&draft, "from-editor")?;
    ensure_eq(
        &read_draft(&draft)?,
        &"from-editor".to_owned(),
        "fallback editor draft",
    )?;
    pty.send(b"\r")?;
    pty.wait_output(b"echo: from-editor", Duration::from_secs(10))?;
    ensure_pty_editor_success(&mut pty, b"from-editor")?;
    Ok(())
}

#[test]
fn tui_pty_editor_nonzero_exit_preserves_original_draft() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let draft = sandbox.draft_path();
    let editor = editor_script();
    let visual = format!("{} fail-after-write corrupted", editor.display());
    let mut pty = sandbox.spawn_tui_pty(&thread, &[("VISUAL", visual.as_str())])?;
    wait_for_tui_ready(&mut pty)?;
    pty.send(b"original draft")?;
    wait_for_draft(&draft, "original draft")?;
    pty.send(&[0x07])?;
    pty.wait_output(b"editor:", Duration::from_secs(10))?;
    ensure!(
        !pty.output()
            .windows(b"corrupted".len())
            .any(|window| window == b"corrupted"),
        "failed editor replaced the composer"
    );
    pty.send(b"\r")?;
    pty.wait_output(b"echo: original draft", Duration::from_secs(10))?;
    ensure_pty_editor_success(&mut pty, b"original draft")?;
    Ok(())
}

#[test]
fn tui_pty_editor_temp_failure_keeps_composer_and_tui_up() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let draft = sandbox.draft_path();
    let editor = editor_script();
    let visual = format!("{} rewrite-fixed", editor.display());
    let env = [
        ("VISUAL", visual.as_str()),
        ("TMPDIR", "/nonexistent-viz-editor-tmp"),
    ];
    let mut pty = sandbox.spawn_tui_pty(&thread, &env)?;
    wait_for_tui_ready(&mut pty)?;
    pty.send(b"temp draft")?;
    wait_for_draft(&draft, "temp draft")?;
    pty.send(&[0x07])?;
    pty.wait_output(b"editor:", Duration::from_secs(10))?;
    pty.send(b"\r")?;
    pty.wait_output(b"echo: temp draft", Duration::from_secs(10))?;
    ensure_pty_editor_success(&mut pty, b"temp draft")?;
    Ok(())
}

fn count_escapes(output: &[u8], sequence: &[u8]) -> usize {
    output
        .windows(sequence.len())
        .filter(|window| *window == sequence)
        .count()
}

fn first_escape(output: &[u8], sequence: &[u8]) -> Result<usize> {
    output
        .windows(sequence.len())
        .position(|window| window == sequence)
        .with_context(|| {
            format!(
                "missing terminal escape {sequence:?}; output:\n{}",
                String::from_utf8_lossy(output)
            )
        })
}

fn last_escape(output: &[u8], sequence: &[u8]) -> Result<usize> {
    output
        .windows(sequence.len())
        .rposition(|window| window == sequence)
        .with_context(|| {
            format!(
                "missing terminal escape {sequence:?}; output:\n{}",
                String::from_utf8_lossy(output)
            )
        })
}
