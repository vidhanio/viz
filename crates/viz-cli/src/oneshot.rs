//! One-shot commands: configuration, status, and print mode.

use std::{
    io::{self, Write as _},
    path::Path,
};

use anyhow::{Context as _, bail};
use viz_client::{
    Driver, Endpoint,
    protocol::{
        ClientInfo, ClientKind, CreateProject, LaunchThread, ListProjects, ListThreads, Placement,
        Prompt, ReadThreadState, RequestBody, RunId, RunState, SendInput, ThreadId, WaitThread,
    },
};
use viz_config::Component;

use crate::placement;

/// The CLI's client name.
const NAME: &str = "cli";

pub fn print_config(explicit: Option<&Path>, endpoint: &Endpoint) -> anyhow::Result<()> {
    print_path("server", &Component::Server.path(None)?)?;
    print_path("desktop", &Component::Desktop.path(None)?)?;
    print_path("cli", &Component::Cli.path(explicit)?)?;
    writeln!(io::stdout().lock(), "\n[client.server]")?;
    match endpoint {
        Endpoint::Unix { path } => writeln!(io::stdout().lock(), "socket: {}", path.display())?,
        Endpoint::Ssh {
            destination,
            command,
        } => {
            writeln!(io::stdout().lock(), "ssh: {destination}")?;
            writeln!(
                io::stdout().lock(),
                "command: {}",
                command.as_deref().unwrap_or("viz-server")
            )?;
        }
    }
    Ok(())
}

fn print_path(component: &str, path: &Path) -> anyhow::Result<()> {
    let exists = path
        .try_exists()
        .with_context(|| format!("checking {}", path.display()))?;
    writeln!(
        io::stdout().lock(),
        "{component}: {} ({})",
        path.display(),
        if exists { "exists" } else { "missing" }
    )?;
    Ok(())
}

pub async fn status(endpoint: &Endpoint) -> anyhow::Result<()> {
    let driver = Driver::connect(endpoint, info(), None).await?;
    let hello = driver.hello();
    writeln!(
        io::stdout().lock(),
        "{endpoint}: viz-server {} (protocol {}), environment {}",
        hello.version,
        hello.protocol.context("missing negotiated protocol")?,
        hello.environment
    )?;
    Ok(())
}

/// Sends `text` to a thread, launching one for this directory when none is
/// given, and prints the answer.
pub async fn print(endpoint: &Endpoint, target: Target, text: String) -> anyhow::Result<()> {
    let client = Driver::connect(endpoint, info(), None).await?;
    let same_host = client.same_host();
    let projects = client.request(&ListProjects {}).await?.projects;
    let (project, register) = placement::resolve(
        &projects,
        &target.cwd,
        target.settings.project.as_deref(),
        same_host,
    );
    let thread = match target.thread {
        Some(thread) => Some(thread),
        None if target.resume_latest => {
            let threads = client.request(&ListThreads::default()).await?.threads;
            Some(
                placement::latest(&threads, project.as_deref())
                    .context("no earlier thread here")?,
            )
        }
        None => None,
    };
    let (thread, run) = if let Some(thread) = thread {
        let run = client
            .request(&SendInput {
                thread,
                prompt: Prompt::new(text),
                request_id: None,
                mode: None,
            })
            .await?
            .run;
        (thread, run)
    } else {
        let project = match (project, register) {
            (Some(path), true) => Some(
                client
                    .request(&CreateProject { path, name: None })
                    .await?
                    .project
                    .path,
            ),
            (project, _) => project,
        };
        let launched = client
            .request(&LaunchThread {
                title: target.settings.title,
                prompt: Some(Prompt::new(text)),
                placement: Placement {
                    project,
                    worktree: None,
                    harness: target.settings.harness,
                    model: target.settings.model,
                    thinking: target.settings.thinking,
                },
                ..LaunchThread::default()
            })
            .await?;
        (
            launched.thread,
            launched.run.context("the thread started without a run")?,
        )
    };
    wait(&client, thread, run).await
}

/// Which thread `print` talks to.
#[derive(Debug)]
pub struct Target {
    pub thread: Option<ThreadId>,
    pub resume_latest: bool,
    pub settings: crate::tui::Settings,
    pub cwd: std::path::PathBuf,
}

async fn wait(client: &Driver, thread: ThreadId, run: RunId) -> anyhow::Result<()> {
    loop {
        let result = client
            .request(&WaitThread {
                thread,
                run: Some(run),
                timeout_ms: Some(1_000),
            })
            .await?;
        if result.timed_out {
            let state = client.request(&ReadThreadState { thread }).await?.state;
            let queued = state.queue.iter().any(|input| input.run == run);
            if let Some(request) = state
                .requests
                .iter()
                .find(|request| request.run == run || queued)
            {
                let action = match &request.body {
                    RequestBody::Permission { .. } => "approval",
                    RequestBody::Question { .. } => "an answer",
                };
                if request.run != run {
                    bail!(
                        "run {run} is queued behind run {}, which is waiting for {action}. Run `viz --thread {thread}` to respond",
                        request.run
                    );
                }
                bail!("run {run} is waiting for {action}. Run `viz --thread {thread}` to respond");
            }
            continue;
        }
        let run = result.run.context("run no longer exists")?;
        match run.state {
            RunState::Completed { answer } => {
                if let Some(answer) = answer {
                    writeln!(io::stdout().lock(), "{answer}")?;
                    return Ok(());
                }
                bail!("run completed without an answer");
            }
            RunState::Failed { error } => bail!("{}", error.as_deref().unwrap_or("run failed")),
            RunState::Interrupted { error } => {
                bail!("{}", error.as_deref().unwrap_or("run was interrupted"))
            }
            RunState::Cancelled => bail!("run was cancelled"),
            RunState::Queued | RunState::Running => bail!("wait returned before the run finished"),
        }
    }
}

fn info() -> ClientInfo {
    ClientInfo {
        kind: ClientKind::Cli,
        name: NAME.to_owned(),
    }
}
