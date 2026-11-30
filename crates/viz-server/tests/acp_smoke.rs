//! Exercise the real server and client across the ACP process boundary.

use std::{env, fs, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::{process::Command, time};
use viz_client::{Endpoint, Reconnect, core::Change, driver::Driver};
use viz_protocol::{
    AccessKind, AnswerRequest, Attention, ClientInfo, ClientKind, IdempotencyKey, LaunchThread,
    ListThreads, Prompt, ReadThreadState, RequestAnswer, RunState, SendInput, SetThreadAccess,
    Shelf, ThreadId, TriageAction, TriageThread, WaitThread,
};

#[tokio::test]
async fn prompt_replay_and_approval() -> Result<()> {
    let root = tempfile::tempdir()?;
    let socket = root.path().join("viz.sock");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
    let config = root.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[server]\nenvironment = \"smoke\"\nsocket = {}\nstate_dir = {}\ncwd = {}\n\
             [server.harnesses.echo]\ncommand = \"python3\"\nargs = [ {} ]\n",
            toml_string(&socket)?,
            toml_string(&root.path().join("state"))?,
            toml_string(root.path())?,
            toml_string(&fixture)?,
        ),
    )?;
    let mut server = Command::new(env!("CARGO_BIN_EXE_viz-server"))
        .arg("--config")
        .arg(config)
        .env_clear()
        .env(
            "PATH",
            env::var_os("PATH").context("Python 3 must be on PATH")?,
        )
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .env("XDG_STATE_HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting isolated viz server")?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = Endpoint::Unix { path: socket };
        let info = ClientInfo {
            kind: ClientKind::App,
            name: "acp-smoke".into(),
        };
        let mut client = loop {
            if let Ok(client) = Driver::connect(&endpoint, info.clone(), None).await {
                break client;
            }
            if let Some(status) = server.try_wait()? {
                bail!("viz server exited before accepting connections: {status}");
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        ensure!(
            matches!(
                client.watch_workspace().await?,
                Some(Change::WorkspaceSnapshot(_))
            ),
            "workspace watch did not return a baseline"
        );
        let launched = client.request(&LaunchThread::default()).await?;
        ensure!(
            matches!(
                client.watch_thread(launched.thread).await?,
                Some(Change::ThreadSnapshot { thread, .. }) if thread == launched.thread
            ),
            "thread watch did not return the selected thread's baseline"
        );
        let other = client.request(&LaunchThread::default()).await?;
        for thread in [other.thread, launched.thread] {
            ensure!(
                matches!(
                    client.watch_thread(thread).await?,
                    Some(Change::ThreadSnapshot { thread: watched, .. }) if watched == thread
                ),
                "replacement watch did not return the requested baseline"
            );
        }
        let client = replay_prompt(client, endpoint, info, launched.thread).await?;
        approval_surfaces_on_snoozed_thread(&client, launched.thread).await
    })
    .await;
    if server.try_wait()?.is_none() {
        server
            .kill()
            .await
            .context("stopping isolated viz server")?;
    }
    result.context("ACP smoke test timed out")?
}

async fn replay_prompt(
    client: Driver,
    endpoint: Endpoint,
    info: ClientInfo,
    thread: ThreadId,
) -> Result<Driver> {
    let input = SendInput {
        thread,
        prompt: Prompt::new("smoke"),
        request_id: Some(IdempotencyKey::from(uuid::Uuid::new_v4())),
        mode: None,
    };
    let sent = client.request(&input).await?;
    drop(client);

    let mut reconnect = Reconnect::new(endpoint, info);
    let (mut client, content) = reconnect.connect().await?;
    let watches = client.restore_watches(Some(thread)).await?;
    ensure!(
        watches
            .workspace
            .state
            .threads
            .iter()
            .any(|summary| summary.id == thread)
            && matches!(watches.thread, Some((id, _)) if id == thread),
        "reconnect did not restore the workspace and selected thread"
    );
    content.close();
    let replayed = client.request(&input).await?;
    ensure!(sent.run == replayed.run, "retry created a second run");
    let outcome = client
        .request(&WaitThread {
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(!outcome.timed_out, "echo ACP run did not finish");
    let run = outcome
        .run
        .context("server did not return the submitted run")?;
    match run.state {
        RunState::Completed {
            answer: Some(answer),
        } => {
            ensure!(answer == "echo: smoke", "unexpected ACP answer: {answer:?}");
        }
        other => bail!("echo ACP run did not complete with an answer: {other:?}"),
    }
    Ok(client)
}

async fn approval_surfaces_on_snoozed_thread(client: &Driver, thread: ThreadId) -> Result<()> {
    let access = client
        .request(&ReadThreadState { thread })
        .await?
        .state
        .access
        .modes
        .into_iter()
        .find(|mode| mode.kind == AccessKind::Ask)
        .context("fixture did not offer Ask access")?;
    client
        .request(&SetThreadAccess {
            thread,
            access: Some(access),
        })
        .await?;
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Prompt::new("approve"),
            request_id: None,
            mode: None,
        })
        .await?;
    let approval = loop {
        let state = client.request(&ReadThreadState { thread }).await?.state;
        if let Some(request) = state
            .requests
            .into_iter()
            .find(|entry| entry.run == sent.run)
        {
            break request.id;
        }
        time::sleep(Duration::from_millis(25)).await;
    };
    client
        .request(&TriageThread {
            thread,
            action: TriageAction::Snooze {
                until: jiff::Timestamp::now().as_millisecond() + 60_000,
            },
        })
        .await?;
    let listed = client
        .request(&ListThreads::default())
        .await?
        .threads
        .into_iter()
        .find(|summary| summary.id == thread)
        .context("the snoozed thread disappeared from the workspace")?;
    ensure!(
        listed.shelf == Shelf::Working && listed.attention == Some(Attention::Approval),
        "a snoozed thread with a pending approval must stay visible"
    );
    client
        .request(&AnswerRequest {
            thread,
            request: approval,
            answer: RequestAnswer::Permission {
                option: "allow".into(),
            },
        })
        .await?;
    let outcome = client
        .request(&WaitThread {
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(
        matches!(outcome.run.map(|run| run.state), Some(RunState::Completed { answer: Some(answer) }) if answer == "echo: allow"),
        "the ACP harness did not receive the approval"
    );
    Ok(())
}

fn toml_string(path: &Path) -> Result<String> {
    serde_json::to_string(path.to_str().context("fixture path must be UTF-8")?).map_err(Into::into)
}
