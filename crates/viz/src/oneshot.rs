//! One-shot commands: configuration, status, and sending a prompt.

use std::{
    io::{self, Write as _},
    path::Path,
};

use viz_client::{
    Client, Endpoint, Submission, SubmissionOutcome, placement,
    protocol::{IdempotencyKey, ListProjects, ListThreads, Prompt, SendInput, ThreadId},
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
    let connection = Client::connect(endpoint, None).await?;
    let hello = &connection.hello;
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
    let connection = Client::connect(endpoint, None).await?;
    let client = &connection.client;
    let same_host = connection.same_host;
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
    let prompt = Some(Prompt::new(text));
    let submission = if let Some(thread) = thread {
        Submission::Send(SendInput {
            thread,
            prompt,
            request_id: None,
        })
    } else {
        let mut launch = target.settings.launch(prompt);
        launch.placement.project = project;
        Submission::Launch {
            launch: Box::new(launch),
            register,
        }
    };
    let (thread, run) = match submission
        .submit(client, IdempotencyKey::generate(), &[])
        .await
    {
        SubmissionOutcome::Created(launched) => {
            (launched.thread, launched.run.ok_or(Error::NoRun)?)
        }
        SubmissionOutcome::Sent(sent) => (thread.ok_or(Error::NoRun)?, sent.run),
        SubmissionOutcome::Rejected(detail) => return Err(Error::Rejected(detail)),
        SubmissionOutcome::Unknown => return Err(Error::Unconfirmed),
    };
    let answer = crate::cli::wait_run(client, thread, Some(run)).await?;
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
