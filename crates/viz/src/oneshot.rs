//! One-shot commands: configuration, status, and sending a prompt.

use std::{
    io::{self, Write as _},
    path::Path,
};

use viz_client::{
    Driver, Endpoint, placement,
    protocol::{
        CreateProject, LaunchThread, ListProjects, ListThreads, Placement, Prompt, SendInput,
        ThreadId,
    },
};

use crate::error::{Error, Result};

pub fn print_config(explicit: Option<&Path>, endpoint: &Endpoint) -> Result<()> {
    let path = viz_config::config_path(explicit)?;
    let exists = path.try_exists().map_err(|source| Error::Check {
        path: path.clone(),
        source,
    })?;
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "config: {} ({})",
        path.display(),
        if exists { "exists" } else { "missing" }
    )?;
    writeln!(out, "\n[client.server]")?;
    match endpoint {
        Endpoint::Unix { path } => writeln!(out, "socket: {}", path.display())?,
        Endpoint::Ssh {
            destination,
            command,
        } => {
            writeln!(out, "ssh: {destination}")?;
            writeln!(
                out,
                "command: {} server stdio",
                command.as_deref().unwrap_or("viz")
            )?;
        }
    }
    Ok(())
}

pub async fn status(endpoint: &Endpoint) -> Result<()> {
    let driver = Driver::connect(endpoint, None).await?;
    let hello = driver.hello();
    writeln!(
        io::stdout().lock(),
        "{endpoint}: viz {} (protocol {}), environment {}",
        hello.version,
        hello.protocol,
        hello.environment
    )?;
    Ok(())
}

/// Sends `text` to a thread, launching one for this directory when none is
/// given, and prints the answer.
pub async fn send(endpoint: &Endpoint, target: Target, text: String) -> Result<()> {
    let client = Driver::connect(endpoint, None).await?;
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
            Some(placement::latest(&threads, project.as_deref()).ok_or(Error::NoEarlierThread)?)
        }
        None => None,
    };
    let (thread, run) = if let Some(thread) = thread {
        let run = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new(text)),
                request_id: None,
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
                child: None,
                title: target.settings.title,
                prompt: Some(Prompt::new(text)),
                placement: Placement {
                    project,
                    worktree: target.settings.worktree,
                    harness: target.settings.harness,
                    model: target.settings.model,
                    thinking: target.settings.thinking,
                },
                ..LaunchThread::default()
            })
            .await?;
        (launched.thread, launched.run.ok_or(Error::NoRun)?)
    };
    let answer = crate::cli::wait_run(&client, thread, Some(run)).await?;
    writeln!(io::stdout().lock(), "{answer}")?;
    Ok(())
}

/// Which thread [`send`] talks to.
#[derive(Debug)]
pub struct Target {
    pub thread: Option<ThreadId>,
    pub resume_latest: bool,
    pub settings: viz_client::placement::LaunchSettings,
    pub cwd: std::path::PathBuf,
}
