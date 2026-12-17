//! Black-box harness session setup: the viz system prompt, access modes,
//! and thinking levels, observed through the echo fixture.

use anyhow::{Context as _, Result, ensure};
use serde_json::json;

use super::support::Sandbox;

/// A sandbox with the default `echo` harness, which takes an ACP system
/// prompt, and `plain`, which does not.
fn two_harness_sandbox() -> Result<Sandbox> {
    Sandbox::start_configured("test", |_root| {
        Sandbox::fixture_harness("plain", "Plain fixture", &["--no-system-prompt"])
    })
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

fn ensure_eq<T: PartialEq + std::fmt::Debug>(left: &T, right: &T, what: &str) -> Result<()> {
    ensure!(left == right, "{what}: expected {right:?}, got {left:?}");
    Ok(())
}
