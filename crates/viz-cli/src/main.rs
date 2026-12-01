//! `viz`: a terminal coding agent on a viz server, and one-shot commands.

mod oneshot;
mod placement;
mod tui;

use std::{
    io::{self, IsTerminal as _, Read as _},
    path::PathBuf,
};

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand};
use viz_client::{Endpoint, protocol::ThreadId};
use viz_config::Component;

#[derive(Debug, Parser)]
#[command(version, about, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Use this config file instead of `$VIZ_CLI_CONFIG` or the default
    /// location.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,

    /// Continue the most recent thread in this directory's project.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["thread", "resume"])]
    resume_latest: bool,

    /// Choose a thread to continue.
    #[arg(short, long, conflicts_with = "thread")]
    resume: bool,

    /// Open this thread (`thr_…`).
    #[arg(long)]
    thread: Option<ThreadId>,

    /// Run new threads in this registered project (path, name, or id), or
    /// register this directory. Defaults to the project containing the
    /// current directory.
    #[arg(long)]
    project: Option<String>,

    /// Harness for new threads.
    #[arg(long)]
    harness: Option<String>,

    /// Model for new threads.
    #[arg(long)]
    model: Option<String>,

    /// Thinking level for new threads.
    #[arg(long)]
    thinking: Option<String>,

    /// Send the prompt, print the answer, and exit. Implied when stdout is
    /// not a terminal. Piped stdin is prepended to the prompt.
    #[arg(short, long)]
    print: bool,

    /// The first prompt.
    prompt: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print config file locations and the effective server connection.
    Config,
    /// Connect to the server and print its `hello`.
    Status,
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
    let interactive = !cli.print
        && cli.command.is_none()
        && io::stdin().is_terminal()
        && io::stdout().is_terminal();
    // The TUI owns the screen; diagnostics would corrupt it unless redirected.
    if !interactive || !io::stderr().is_terminal() {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "viz_client=warn".into()),
            )
            .with_writer(io::stderr)
            .init();
    }
    let client = Component::Cli.client(cli.config.as_deref())?;
    let endpoint = Endpoint::from_connection(&client.server)?;
    match cli.command {
        Some(Command::Config) => return oneshot::print_config(cli.config.as_deref(), &endpoint),
        Some(Command::Status) => return oneshot::status(&endpoint).await,
        None => {}
    }
    let settings = tui::Settings {
        project: cli.project,
        harness: cli.harness,
        model: cli.model,
        thinking: cli.thinking,
        ..tui::Settings::default()
    };
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let prompt = cli.prompt.join(" ");
    if interactive {
        return tui::run(tui::Start {
            endpoint,
            settings,
            thread: cli.thread,
            resume_latest: cli.resume_latest,
            pick: cli.resume,
            prompt: (!prompt.trim().is_empty()).then_some(prompt),
            cwd,
        })
        .await;
    }
    let mut text = String::new();
    if !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut text)
            .context("reading stdin")?;
    }
    if !prompt.trim().is_empty() {
        if !text.trim().is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&prompt);
    }
    if text.trim().is_empty() {
        bail!("nothing to send: give a prompt, or run viz in a terminal");
    }
    oneshot::print(
        &endpoint,
        oneshot::Target {
            thread: cli.thread,
            resume_latest: cli.resume_latest,
            settings,
            cwd,
        },
        text,
    )
    .await
}
