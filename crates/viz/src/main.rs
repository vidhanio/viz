//! `viz`: the server, the desktop app, the terminal client, and one-shot
//! commands, behind one binary.

mod autostart;
mod cli;
mod complete;
mod error;
mod oneshot;

use std::{
    io::{self, IsTerminal as _, Read as _},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Args, Parser, Subcommand};
use clap_complete::ArgValueCandidates;
use viz_client::{
    Endpoint,
    protocol::{ThreadId, WorktreeTarget},
};
use viz_config::Component;

use crate::error::{Error, Result};

/// The server socket a harness viz started should use.
const SOCKET_ENV: &str = "VIZ_SOCKET";

#[derive(Debug, Parser)]
#[command(version, about, propagate_version = true)]
struct Cli {
    /// Use this config file instead of `$VIZ_CONFIG` or the default location.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open the terminal coding agent (the default).
    Tui(TuiArgs),
    /// Send a prompt, print the answer, and exit. Piped stdin is prepended to
    /// the prompt.
    Send(SendArgs),
    /// Run the server in the foreground, or its SSH bridge and schema tools.
    Server {
        #[command(subcommand)]
        command: Option<ServerCommand>,
    },
    /// Open the desktop app. Other arguments go to Rune's tooling, such as
    /// `--snap out.png --scene <name>`.
    #[cfg(feature = "desktop")]
    Desktop {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print the config file location and the effective server connection.
    Config,
    /// Connect to the server and print its identity and protocol.
    Status,
    /// Delegate to subagents and manage them. Agents viz runs use this to
    /// spawn their own subagents.
    Agent {
        #[command(subcommand)]
        command: cli::AgentCommand,
        #[command(flatten)]
        output: cli::Output,
    },
    /// List, read, message, and stop threads.
    Thread {
        #[command(subcommand)]
        command: cli::ThreadCommand,
        #[command(flatten)]
        output: cli::Output,
    },
    /// List the harnesses this environment runs, and their options.
    Harness {
        #[command(subcommand)]
        command: ListCommand,
        #[command(flatten)]
        output: cli::Output,
    },
    /// List this environment and its peers.
    Env {
        #[command(subcommand)]
        command: ListCommand,
        #[command(flatten)]
        output: cli::Output,
    },
    /// List registered projects.
    Project {
        #[command(subcommand)]
        command: ListCommand,
        #[command(flatten)]
        output: cli::Output,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
enum ListCommand {
    /// List them.
    List,
}

#[derive(Debug, Subcommand)]
enum ServerCommand {
    /// Start the server (the default).
    Serve,
    /// Bridge stdin and stdout to the server's Unix socket, for SSH clients
    /// and peers.
    Stdio,
    /// Write JSON Schema for the shared wire types.
    Schema {
        /// Write to this file instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

/// Which thread to talk to, and how to start a new one.
/// The checkout the `--worktree` and `--local` flags ask for; neither
/// inherits the project's default.
fn checkout(worktree: bool, local: bool) -> Option<WorktreeTarget> {
    if worktree {
        Some(WorktreeTarget::New {
            base: None,
            branch: None,
        })
    } else {
        local.then_some(WorktreeTarget::Local)
    }
}

#[derive(Debug, Default, Args)]
struct ThreadArgs {
    /// Continue the most recent thread in this directory's project.
    #[arg(short = 'c', long = "continue", conflicts_with = "thread")]
    resume_latest: bool,

    /// Open this thread (`thr_…`).
    #[arg(long, add = ArgValueCandidates::new(complete::threads))]
    thread: Option<ThreadId>,

    /// Run new threads in this registered project (path, name, or id), or
    /// register this directory. Defaults to the project containing the
    /// current directory.
    #[arg(long, add = ArgValueCandidates::new(complete::projects))]
    project: Option<String>,

    /// Harness for new threads.
    #[arg(long, add = ArgValueCandidates::new(complete::harnesses))]
    harness: Option<String>,

    /// Model for new threads.
    #[arg(long, add = ArgValueCandidates::new(complete::models))]
    model: Option<String>,

    /// Thinking level for new threads.
    #[arg(long)]
    thinking: Option<String>,

    /// Run new threads in a new Git worktree on a new branch.
    #[arg(short, long)]
    worktree: bool,

    /// Run new threads in the project's own checkout, even when the project
    /// defaults to new worktrees.
    #[arg(long, conflicts_with = "worktree")]
    local: bool,
}

impl ThreadArgs {
    /// Splits into new-thread settings, the thread to open, and whether to
    /// continue the latest one.
    fn split(
        self,
    ) -> (
        viz_client::placement::LaunchSettings,
        Option<ThreadId>,
        bool,
    ) {
        let settings = viz_client::placement::LaunchSettings {
            project: self.project,
            harness: self.harness,
            model: self.model,
            thinking: self.thinking,
            worktree: checkout(self.worktree, self.local),
            ..viz_client::placement::LaunchSettings::default()
        };
        (settings, self.thread, self.resume_latest)
    }
}

#[derive(Debug, Default, Args)]
struct TuiArgs {
    #[command(flatten)]
    thread: ThreadArgs,

    /// Choose a thread to continue.
    #[arg(short, long, conflicts_with_all = ["thread", "resume_latest"])]
    resume: bool,

    /// The first prompt.
    prompt: Vec<String>,
}

#[derive(Debug, Args)]
struct SendArgs {
    #[command(flatten)]
    thread: ThreadArgs,

    /// The prompt.
    prompt: Vec<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        // A reader that stopped early, like `head`, is not a failure.
        Err(Error::Output(error)) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", viz_client::report(&error));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    complete::handle();
    let cli = Cli::parse();
    let config = cli.config.as_deref();
    match cli
        .command
        .unwrap_or_else(|| Command::Tui(TuiArgs::default()))
    {
        Command::Tui(args) => tui(config, args),
        Command::Send(args) => {
            logging("viz_client=warn");
            send(config, args)
        }
        Command::Server { command } => match command.unwrap_or(ServerCommand::Serve) {
            ServerCommand::Serve => {
                logging("viz_server=info");
                Ok(viz_server::serve(config)?)
            }
            ServerCommand::Stdio => {
                let path = viz_server::socket(config)?;
                autostart::ensure(config, &Endpoint::Unix { path })?;
                Ok(viz_server::stdio(config)?)
            }
            ServerCommand::Schema { output } => {
                let schema = viz_server::schema()?;
                if let Some(output) = output {
                    std::fs::write(&output, schema).map_err(|source| Error::Write {
                        path: output,
                        source,
                    })
                } else {
                    print!("{schema}");
                    Ok(())
                }
            }
        },
        #[cfg(feature = "desktop")]
        Command::Desktop { args } => {
            logging("viz_desktop=warn,viz_client=warn");
            autostart::ensure(config, &endpoint(config)?)?;
            viz_desktop::run(config, args);
            Ok(())
        }
        Command::Config => oneshot::print_config(config, &endpoint(config)?),
        Command::Status => {
            logging("viz_client=warn");
            let endpoint = endpoint(config)?;
            client_runtime()?.block_on(oneshot::status(&endpoint))
        }
        Command::Agent { command, output } => client(config, async |client| {
            cli::agent(client, command, output).await
        }),
        Command::Thread { command, output } => client(config, async |client| {
            cli::thread(client, command, output).await
        }),
        Command::Harness {
            command: ListCommand::List,
            output,
        } => client(config, async |client| {
            cli::list(client, cli::ListWhat::Harnesses, output).await
        }),
        Command::Env {
            command: ListCommand::List,
            output,
        } => client(config, async |client| {
            cli::list(client, cli::ListWhat::Environments, output).await
        }),
        Command::Project {
            command: ListCommand::List,
            output,
        } => client(config, async |client| {
            cli::list(client, cli::ListWhat::Projects, output).await
        }),
    }
}

/// Connects to the server and runs one command against it.
fn client(
    config: Option<&Path>,
    command: impl AsyncFnOnce(&viz_client::Driver) -> Result<()>,
) -> Result<()> {
    logging("viz_client=warn");
    let endpoint = endpoint(config)?;
    autostart::ensure(config, &endpoint)?;
    client_runtime()?.block_on(async {
        let client = viz_client::Driver::connect(&endpoint, None).await?;
        command(&client).await
    })
}

#[cfg(not(feature = "tui"))]
fn tui(_config: Option<&Path>, _args: TuiArgs) -> Result<()> {
    Err(Error::NoTui)
}

#[cfg(feature = "tui")]
fn tui(config: Option<&Path>, args: TuiArgs) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Error::NotATerminal);
    }
    // The TUI owns the screen; diagnostics would corrupt it unless redirected.
    if !io::stderr().is_terminal() {
        logging("viz_client=warn");
    }
    let prompt = args.prompt.join(" ");
    let (settings, thread, resume_latest) = args.thread.split();
    let endpoint = endpoint(config)?;
    autostart::ensure(config, &endpoint)?;
    let start = viz_tui::Start {
        endpoint,
        settings,
        thread,
        resume_latest,
        pick: args.resume,
        prompt: (!prompt.trim().is_empty()).then_some(prompt),
        cwd: current_dir()?,
    };
    Ok(client_runtime()?.block_on(viz_tui::run(start))?)
}

fn send(config: Option<&Path>, args: SendArgs) -> Result<()> {
    let mut text = String::new();
    if !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|source| Error::Read("stdin", source))?;
    }
    let prompt = args.prompt.join(" ");
    if !prompt.trim().is_empty() {
        if !text.trim().is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&prompt);
    }
    if text.trim().is_empty() {
        return Err(Error::NothingToSend);
    }
    let endpoint = endpoint(config)?;
    autostart::ensure(config, &endpoint)?;
    let (settings, thread, resume_latest) = args.thread.split();
    let target = oneshot::Target {
        settings,
        thread,
        resume_latest,
        cwd: current_dir()?,
    };
    client_runtime()?.block_on(oneshot::send(&endpoint, target, text))
}

/// The server connection: `$VIZ_SOCKET` inside a harness viz started, so an
/// agent reaches the server running it, and otherwise the shared `[client]`
/// table.
fn endpoint(config: Option<&Path>) -> Result<Endpoint> {
    if config.is_none()
        && let Some(path) = std::env::var_os(SOCKET_ENV)
    {
        return Ok(Endpoint::Unix { path: path.into() });
    }
    let client = Component::Cli.client(config)?;
    Ok(Endpoint::from_connection(&client.server)?)
}

/// A single-threaded runtime for clients, which wait on one connection.
fn client_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)
}

fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().map_err(|source| Error::Read("the current directory", source))
}

/// Writes diagnostics to stderr, filtered by `RUST_LOG` or `default`.
fn logging(default: &str) {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default.into()),
        )
        .with_writer(io::stderr)
        .init();
}
