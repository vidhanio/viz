mod agent;
mod answer;
mod catalog;
mod context;
mod error;
mod mcp;
mod output;
mod remind;
mod repo;
mod search;
mod thread;
#[cfg(feature = "tui")]
mod tui;
mod usage;

use std::{
    future::Future,
    io::{self, Write as _},
    path::PathBuf,
    process::ExitCode,
};

use clap::{Args, CommandFactory as _, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use viz_protocol::ThreadId;

use crate::{
    context::Context,
    error::{EXIT_STATUS, Error, Exit, Result},
};
#[derive(Debug, Parser)]
#[command(version, about, propagate_version = true, after_help = EXIT_STATUS)]
struct Cli {
    /// Use this config file instead of `$VIZ_CONFIG` or the default location.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Connect to this environment from `[environments]` instead of local.
    #[arg(long = "on", global = true, value_name = "ENVIRONMENT")]
    on: Option<String>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Debug, Subcommand)]
enum Command {
    /// Run the viz server daemon in the foreground.
    Server,
    /// Open the terminal client.
    Tui(TuiArgs),
    /// Print shell completions to stdout.
    Completions {
        /// Shell to generate completions for.
        shell: clap_complete::Shell,
    },
    /// List this machine and configured peer environments.
    Env {
        #[command(subcommand)]
        command: catalog::EnvCommand,
    },
    /// Serve this thread's viz tools over MCP on stdin and stdout.
    Mcp {
        /// Thread identifier these tools act as.
        #[arg(long)]
        thread: ThreadId,
    },
    #[command(flatten)]
    Client(ClientCommand),
}

#[derive(Debug, Subcommand)]
enum ClientCommand {
    /// Launch, read, message, wait for, and answer threads.
    Thread {
        #[command(subcommand)]
        command: thread::ThreadCommand,
    },
    /// List repositories and inspect Git status or diffs.
    Repo {
        #[command(subcommand)]
        command: repo::RepoCommand,
    },
    /// List configured harnesses.
    Harness {
        #[command(subcommand)]
        command: catalog::HarnessCommand,
    },
    /// Search transcripts across threads.
    Search(search::SearchArgs),
    /// Schedule, list, and cancel bot reminders and timers.
    Remind {
        #[command(subcommand)]
        command: remind::RemindCommand,
    },
    /// Spawn, inspect, wait for, answer, and cancel subagent threads.
    Agent {
        #[command(subcommand)]
        command: agent::AgentCommand,
    },
    /// Show subscription usage limits for configured harnesses.
    Usage(usage::UsageArgs),
}

impl ClientCommand {
    async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Thread { command } => command.run(context).await,
            Self::Repo { command } => command.run(context).await,
            Self::Harness { command } => command.run(context).await,
            Self::Search(args) => args.run(context).await,
            Self::Remind { command } => command.run(context).await,
            Self::Agent { command } => command.run(context).await,
            Self::Usage(args) => args.run(context).await,
        }
    }
}
#[derive(Debug, Args)]
struct TuiArgs {
    /// Open this thread.
    #[arg(long)]
    thread: Option<ThreadId>,
    /// Initial prompt for a new thread.
    prompt: Vec<String>,
}
fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(exit) => exit.into(),
        Err(Error::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe => Exit::Success.into(),
        Err(Error::Json(error)) if error.io_error_kind() == Some(io::ErrorKind::BrokenPipe) => {
            Exit::Success.into()
        }
        Err(error) => {
            if writeln!(io::stderr(), "Error: {error}").is_err() {
                return Exit::Failure.into();
            }
            error.exit().into()
        }
    }
}
fn run(cli: Cli) -> Result<Exit> {
    let Cli {
        config,
        json,
        on,
        command,
    } = cli;
    let default_log = if matches!(command, Command::Server) {
        "viz_server=info"
    } else {
        "viz=warn"
    };
    init_logging(default_log);
    match command {
        Command::Server => {
            viz_server::serve(config.as_deref())?;
            Ok(Exit::Success)
        }
        Command::Tui(args) => {
            let prompt = args.prompt.join(" ");
            let prompt = (!prompt.trim().is_empty()).then_some(prompt);
            run_tui(config, args.thread, prompt)
        }
        Command::Completions { shell } => {
            print_completions(shell)?;
            Ok(Exit::Success)
        }
        Command::Env { command } => command.run(config.as_deref(), json),
        Command::Mcp { thread } => block_on(async move {
            mcp::McpBridge::relay(config, on, thread).await?;
            Ok(Exit::Success)
        }),
        Command::Client(command) => block_on(async move {
            let context = Context::connect(config, json, on).await?;
            command.run(&context).await
        }),
    }
}
fn run_tui(
    config: Option<PathBuf>,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<Exit> {
    #[cfg(feature = "tui")]
    {
        block_on(tui::run(config, thread, prompt))
    }
    #[cfg(not(feature = "tui"))]
    {
        drop((config, thread, prompt));
        Err(Error::NoTui)
    }
}
fn block_on(future: impl Future<Output = Result<Exit>>) -> Result<Exit> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    runtime.block_on(future)
}
fn print_completions(shell: clap_complete::Shell) -> Result<()> {
    let mut command = Cli::command();
    let mut buffer = Vec::new();
    clap_complete::generate(shell, &mut command, "viz", &mut buffer);
    io::stdout().write_all(&buffer)?;
    Ok(())
}
fn init_logging(default: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let _guard = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .try_init();
}
