//! `viz`: inspect configuration and talk to the server from a terminal.

use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand};
use viz_client::{
    Driver, Endpoint,
    protocol::{
        ClientInfo, ClientKind, ReadThreadState, RequestBody, RunState, SendInput, ThreadId,
        WaitThread,
    },
};
use viz_config::Component;

/// The CLI's client name.
const NAME: &str = "cli";

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Use this config file instead of `$VIZ_CLI_CONFIG` or the default
    /// location.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print config file locations and the effective server connection.
    Config,
    /// Connect to the server and print its `hello`.
    Status,
    /// Send a message to a thread and print its reply.
    Send {
        /// Target thread id (`thr_…`).
        #[arg(long)]
        thread: ThreadId,
        /// The message.
        text: Vec<String>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    match run().await {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        result => result,
    }
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "viz_client=warn".into()),
        )
        .with_writer(io::stderr)
        .init();
    let command = cli.command;
    if let Command::Send { text, .. } = &command
        && text.iter().all(|part| part.trim().is_empty())
    {
        bail!("nothing to send");
    }
    let client = Component::Cli.client(cli.config.as_deref())?;
    let endpoint = Endpoint::from_connection(&client.server)?;
    match command {
        Command::Config => print_config(cli.config.as_deref(), &endpoint),
        Command::Status => status(&endpoint).await,
        Command::Send { thread, text } => send(&endpoint, thread, text.join(" ")).await,
    }
}

fn print_config(explicit: Option<&Path>, endpoint: &Endpoint) -> anyhow::Result<()> {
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

async fn status(endpoint: &Endpoint) -> anyhow::Result<()> {
    let driver = Driver::connect(endpoint, info(), None).await?;
    let hello = driver
        .state()
        .hello
        .as_ref()
        .context("missing server hello")?;
    writeln!(
        io::stdout().lock(),
        "{endpoint}: viz-server {} (protocol {}), environment {}",
        hello.version,
        hello.protocol.context("missing negotiated protocol")?,
        hello.environment
    )?;
    Ok(())
}

async fn send(endpoint: &Endpoint, thread: ThreadId, text: String) -> anyhow::Result<()> {
    let client = Driver::connect(endpoint, info(), None).await?;
    let run = client
        .request(&SendInput {
            thread,
            prompt: viz_client::protocol::Prompt::new(text),
            request_id: None,
            mode: None,
        })
        .await?
        .run;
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
                        "run {run} is queued behind run {}, which is waiting for {action}. Open thread {thread} to respond",
                        request.run
                    );
                }
                bail!("run {run} is waiting for {action}. Open thread {thread} to respond");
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
