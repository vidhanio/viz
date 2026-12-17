//! Black-box harness session setup: the viz system prompt and thread
//! settings (model, thinking, access), observed through the echo fixture.

use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::json;

use super::support::Sandbox;

/// A sandbox with the default `echo` harness, which takes an ACP system
/// prompt; `plain`, which does not; and `strict`, whose configured settings
/// default to read-only with the `deep` model thinking `low`.
fn two_harness_sandbox() -> Result<Sandbox> {
    Sandbox::start_configured("test", |_root| {
        let plain = Sandbox::fixture_harness("plain", "Plain fixture", &["--no-system-prompt"])?;
        let strict = Sandbox::fixture_harness("strict", "Strict fixture", &[])?;
        Ok(format!(
            "{plain}{strict}[server.harnesses.strict.settings]\n\
             model = \"deep\"\nthinking = \"low\"\naccess = \"read_only\"\n"
        ))
    })
}

fn wait_for(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        if Instant::now() > deadline {
            bail!("{} was not created", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn launch(sandbox: &Sandbox, args: &[&str]) -> Result<String> {
    let work = sandbox.work_str();
    let launch = [&["thread", "launch", "--cwd", work.as_str()], args].concat();
    let detail = sandbox.json(&launch)?;
    Ok(detail["summary"]["id"]
        .as_str()
        .context("launched thread id")?
        .to_owned())
}

/// Sends `prompt` and returns the completed turn's answer.
fn answer(sandbox: &Sandbox, thread: &str, prompt: &str) -> Result<String> {
    sandbox.json(&["thread", "send", thread, prompt])?;
    let outcome = sandbox.json(&["thread", "wait", thread, "--timeout", "20"])?;
    ensure_eq(&outcome["status"], &json!("completed"), "turn status")?;
    Ok(outcome["answer"].as_str().context("answer")?.to_owned())
}

#[test]
fn system_prompt_goes_over_acp_or_leads_the_first_prompt() -> Result<()> {
    let sandbox = two_harness_sandbox()?;

    let over_acp = launch(&sandbox, &["--harness", "echo"])?;
    let told = answer(&sandbox, &over_acp, "system-prompt")?;
    ensure!(
        told.starts_with("echo: via=acp\n")
            && told.contains(&format!("Your thread ID is {over_acp}")),
        "ACP system prompt: {told}"
    );
    for expected in [
        "viz --help",
        "viz agent --help",
        "viz remind --help",
        "viz search",
    ] {
        ensure!(
            told.contains(expected),
            "system prompt lacks {expected}: {told}"
        );
    }
    let page = sandbox.json(&["thread", "read", &over_acp])?;
    ensure!(
        !page.to_string().contains("<system>"),
        "the system prompt must not enter the transcript: {page}"
    );

    let prepended = launch(&sandbox, &["--harness", "plain"])?;
    let told = answer(&sandbox, &prepended, "system-prompt")?;
    ensure!(
        told.starts_with("echo: via=prompt\n")
            && told.contains(&format!("Your thread ID is {prepended}")),
        "prepended system prompt: {told}"
    );
    // Only a fresh session's first prompt leads with it.
    let second = answer(&sandbox, &prepended, "again")?;
    ensure_eq(&second, &"echo: again".to_owned(), "second prompt")?;
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one launch, mid-turn change, and next-turn workflow reads in order"
)]
fn thread_settings_apply_from_launch_and_change_mid_turn() -> Result<()> {
    let sandbox = two_harness_sandbox()?;
    let thread = launch(
        &sandbox,
        &[
            "--harness",
            "echo",
            "--model",
            "deep",
            "--thinking",
            "low",
            "--access",
            "read-only",
        ],
    )?;
    ensure_eq(
        &answer(&sandbox, &thread, "settings")?,
        &"echo: mode=read-only model=deep thinking=low".to_owned(),
        "launch settings",
    )?;
    ensure_eq(
        &answer(&sandbox, &thread, "approve-read-edit")?,
        &"echo: read=allow edit=reject".to_owned(),
        "read-only permission answers",
    )?;

    let gate = sandbox.work().join("hold-settings");
    sandbox.json(&[
        "thread",
        "send",
        &thread,
        &format!("hold {}", gate.display()),
    ])?;
    wait_for(&gate.with_file_name("hold-settings.started"))?;
    let changed = sandbox.json(&[
        "thread",
        "set",
        &thread,
        "--thinking",
        "high",
        "--access",
        "full",
    ])?;
    ensure_eq(
        &changed["summary"]["settings"],
        &json!({"model": "deep", "thinking": "high", "access": "full_access", "options": {}}),
        "settings change accepted mid-turn",
    )?;
    ensure!(
        changed["running_turn"].is_object(),
        "the turn was still running: {changed}"
    );
    fs::write(&gate, "go")?;
    let held = sandbox.json(&["thread", "wait", &thread, "--timeout", "20"])?;
    ensure_eq(&held["status"], &json!("completed"), "held turn")?;
    ensure_eq(
        &answer(&sandbox, &thread, "settings")?,
        &"echo: mode=full-access model=deep thinking=high".to_owned(),
        "the next turn runs with the change",
    )?;
    ensure_eq(
        &answer(&sandbox, &thread, "approve-read-edit")?,
        &"echo: read=allow edit=allow".to_owned(),
        "full-access permission answers",
    )?;

    let output = sandbox.command_output(&["thread", "set", &thread])?;
    ensure!(!output.status.success(), "set without flags must fail");
    ensure!(
        String::from_utf8_lossy(&output.stderr).contains("no setting given"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = sandbox.command_output(&["thread", "show", &thread])?;
    let shown = String::from_utf8_lossy(&text.stdout);
    ensure!(
        shown.contains("model: deep thinking: high access: full"),
        "text detail shows settings: {shown}"
    );
    Ok(())
}

#[test]
fn harness_settings_are_defaults_under_the_threads_own() -> Result<()> {
    let sandbox = two_harness_sandbox()?;
    let strict = launch(&sandbox, &["--harness", "strict"])?;
    ensure_eq(
        &answer(&sandbox, &strict, "settings")?,
        &"echo: mode=read-only model=deep thinking=low".to_owned(),
        "configured harness defaults",
    )?;
    let loosened = launch(
        &sandbox,
        &[
            "--harness",
            "strict",
            "--access",
            "full",
            "--thinking",
            "high",
        ],
    )?;
    ensure_eq(
        &answer(&sandbox, &loosened, "settings")?,
        &"echo: mode=full-access model=deep thinking=high".to_owned(),
        "thread settings over harness defaults",
    )?;
    let plain = launch(&sandbox, &["--harness", "echo"])?;
    ensure_eq(
        &answer(&sandbox, &plain, "settings")?,
        &"echo: mode=full-access model=echo thinking=-".to_owned(),
        "full access by default",
    )?;
    Ok(())
}

#[test]
fn agent_spawn_takes_model_thinking_and_access() -> Result<()> {
    let sandbox = two_harness_sandbox()?;
    let parent = launch(&sandbox, &["--harness", "echo"])?;
    let child = sandbox.json(&[
        "agent",
        "spawn",
        "--parent",
        &parent,
        "--harness",
        "echo",
        "--model",
        "deep",
        "--thinking",
        "low",
        "--access",
        "read-only",
        "settings",
    ])?;
    let child = child["child"]["thread_id"]
        .as_str()
        .context("child thread id")?
        .to_owned();
    let done = sandbox.json(&["agent", "wait", &child, "--timeout", "20"])?;
    ensure_eq(
        &done["answer"],
        &json!("echo: mode=read-only model=deep thinking=low"),
        "spawned with settings",
    )?;
    Ok(())
}

fn ensure_eq<T: PartialEq + std::fmt::Debug>(left: &T, right: &T, what: &str) -> Result<()> {
    ensure!(left == right, "{what}: expected {right:?}, got {left:?}");
    Ok(())
}
