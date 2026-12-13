//! `viz`: the server, the desktop app, the terminal client, and one-shot
//! commands, behind one binary.

mod autostart;
mod bot;
mod catalog;
mod complete;
mod context;
mod error;
mod launch;
mod mcp;
mod operation;
mod project;
mod question;
mod schema;
mod send;
mod thread;
mod wait;

use std::{
    io::{self, Write as _},
    path::PathBuf,
    process::ExitCode,
};

use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use viz_client::{Client, Endpoint};
use viz_config::Component;

use crate::{
    context::{ClientOptions, Context, EXIT_STATUS, Exit},
    error::{Error, Result},
    launch::TargetArgs,
};

/// The server socket a harness viz started should use.
const SOCKET_ENV: &str = "VIZ_SOCKET";

#[derive(Debug, Parser)]
#[command(version, about, propagate_version = true, after_help = EXIT_STATUS)]
struct Cli {
    #[command(flatten)]
    setup: Setup,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open the terminal coding agent (the default).
    Tui(TuiArgs),
    /// Send a prompt, print the answer, and exit. Piped stdin is prepended to
    /// the prompt.
    Send {
        #[command(flatten)]
        args: send::SendArgs,
        #[command(flatten)]
        options: ClientOptions,
    },
    /// Run the server in the foreground.
    Server,
    /// Open the desktop app. Other arguments go to Rune's tooling, such as
    /// `--snap out.png --scene <name>`.
    #[cfg(feature = "desktop")]
    Desktop {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print the config file location and the effective server connection.
    Config {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print every operation the server answers: its wire name, who may
    /// call it, and the command that runs it alone.
    Schema {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Connect to the server and print its identity and protocol.
    Status {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Serve a thread's viz tools over MCP on stdin and stdout. A harness
    /// viz runs starts it for its thread.
    #[command(hide = true)]
    Mcp,
    /// Start, read, message, wait for, and manage threads.
    Thread {
        #[command(subcommand)]
        command: thread::ThreadCommand,
        #[command(flatten)]
        options: ClientOptions,
    },
    /// Manage projects, and read their branches, worktrees, and changes.
    Project {
        #[command(subcommand)]
        command: project::ProjectCommand,
        #[command(flatten)]
        options: ClientOptions,
    },
    /// Manage bots: their repositories, history, and files.
    Bot {
        #[command(subcommand)]
        command: bot::BotCommand,
        #[command(flatten)]
        options: ClientOptions,
    },
    /// List harnesses and their options.
    Harness {
        #[command(subcommand)]
        command: operation::HarnessOperation,
        #[command(flatten)]
        options: ClientOptions,
    },
    /// List this environment and its peers.
    Env {
        #[command(subcommand)]
        command: operation::EnvOperation,
        #[command(flatten)]
        options: ClientOptions,
    },
}

#[derive(Debug, Default, Args)]
struct TuiArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Choose a thread to continue.
    #[arg(short, long, conflicts_with_all = ["thread", "resume_latest"])]
    resume: bool,
    /// The first prompt.
    prompt: Vec<String>,
}

/// Where this invocation finds its configuration and its server.
#[derive(Debug, Clone, Default, Args)]
struct Setup {
    /// Use this config file instead of `$VIZ_CONFIG` or the default location.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
}

fn main() -> ExitCode {
    complete::handle();
    let Cli { setup, command } = Cli::parse();
    match setup.run(command.unwrap_or_else(|| Command::Tui(TuiArgs::default()))) {
        Ok(exit) => exit.into(),
        // A reader that stopped early, like `head`, is not a failure.
        Err(Error::Output(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
            Exit::Success.into()
        }
        Err(Error::Json(error)) if error.io_error_kind() == Some(io::ErrorKind::BrokenPipe) => {
            Exit::Success.into()
        }
        Err(error) => {
            // Nothing more can be reported when stderr itself is gone.
            let reported = writeln!(io::stderr(), "Error: {}", viz_client::report(&error));
            if reported.is_err() {
                return Exit::Failure.into();
            }
            error.exit().into()
        }
    }
}

impl Setup {
    fn run(&self, command: Command) -> Result<Exit> {
        match command {
            #[cfg(feature = "tui")]
            Command::Tui(args) => self.tui(args),
            #[cfg(not(feature = "tui"))]
            Command::Tui(_) => Err(Error::NoTui),
            Command::Send { args, options } => {
                self.connect(&options, async |context| args.run(context).await)
            }
            Command::Server => self.serve(),
            #[cfg(feature = "desktop")]
            Command::Desktop { args } => {
                Self::logging("viz_desktop=warn,viz_client=warn");
                autostart::ensure(self.config.as_deref(), &self.endpoint()?)?;
                let launch_dir = std::env::current_dir()
                    .map_err(|source| Error::Read("the current directory", source))?;
                viz_desktop::run(Self::runtime()?, self.config.as_deref(), launch_dir, args);
                Ok(Exit::Success)
            }
            Command::Config { json } => self.print_config(json),
            Command::Schema { json } => schema::print(json),
            Command::Status { json } => {
                Self::logging("viz_client=warn");
                let endpoint = self.endpoint()?;
                Self::runtime()?.block_on(Self::status(&endpoint, json))
            }
            Command::Mcp => {
                let endpoint = self.endpoint()?;
                Self::runtime()?.block_on(mcp::relay(&endpoint))
            }
            Command::Thread { command, options } => {
                self.connect(&options, async |context| command.run(context).await)
            }
            Command::Project { command, options } => {
                self.connect(&options, async |context| command.run(context).await)
            }
            Command::Bot { command, options } => {
                self.connect(&options, async |context| command.run(context).await)
            }
            Command::Harness { command, options } => {
                self.connect(&options, async |context| command.run(context).await)
            }
            Command::Env {
                command,
                mut options,
            } => {
                options.environment = None;
                self.connect(&options, async |context| command.run(context).await)
            }
        }
    }

    /// The server connection: `$VIZ_SOCKET` in the `viz mcp` a harness viz
    /// started runs, so it reaches the server running it, and otherwise the
    /// shared `[client]` table.
    pub fn endpoint(&self) -> Result<Endpoint> {
        if self.config.is_none()
            && let Some(path) = std::env::var_os(SOCKET_ENV)
        {
            let path = viz_config::SocketPath::new(path.into()).map_err(Error::SocketEnv)?;
            return Ok(Endpoint::Unix(path));
        }
        Ok(Endpoint::from_connection(&self.client_config()?.server)?)
    }

    /// The shared `[client]` table.
    fn client_config(&self) -> Result<viz_config::Client> {
        Ok(Component::Client.load(self.config.as_deref())?)
    }

    /// A single-threaded runtime for clients, which wait on one connection.
    pub fn runtime() -> Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Error::Runtime)
    }

    /// Connects to the server, starting this machine's own when none
    /// answers, and runs one command against the selected environment.
    fn connect(
        &self,
        options: &ClientOptions,
        command: impl AsyncFnOnce(&Context) -> Result<Exit>,
    ) -> Result<Exit> {
        Self::logging("viz_client=warn");
        let endpoint = self.endpoint()?;
        autostart::ensure(self.config.as_deref(), &endpoint)?;
        Self::runtime()?.block_on(async {
            let connection = Client::connect(&endpoint, options.environment.as_deref()).await?;
            command(&Context::new(connection, options, endpoint)).await
        })
    }

    fn serve(&self) -> Result<Exit> {
        Self::logging("viz_server=info");
        viz_server::serve(self.config.as_deref())?;
        Ok(Exit::Success)
    }

    #[cfg(feature = "tui")]
    fn tui(&self, args: TuiArgs) -> Result<Exit> {
        use std::io::IsTerminal as _;

        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(Error::NotATerminal);
        }
        // The TUI owns the screen, so diagnostics go to a file while stderr
        // is the terminal.
        let dir = viz_config::Paths::client_state_dir(self.config.as_deref())?;
        if io::stderr().is_terminal() {
            let path = dir.join("tui.log");
            let log = std::fs::create_dir_all(&dir)
                .and_then(|()| {
                    std::fs::File::options()
                        .create(true)
                        .append(true)
                        .open(&path)
                })
                .map_err(|source| Error::Write { path, source })?;
            Self::logging_to("viz_client=warn", log);
        } else {
            Self::logging("viz_client=warn");
        }
        let prompt = args.prompt.join(" ");
        let endpoint = self.endpoint()?;
        autostart::ensure(self.config.as_deref(), &endpoint)?;
        let start = viz_tui::Start {
            state_dir: dir,
            endpoint,
            settings: args.target.launch.settings(),
            thread: args.target.thread,
            resume_latest: args.target.resume_latest,
            pick: args.resume,
            prompt: (!prompt.trim().is_empty()).then_some(prompt),
            cwd: std::env::current_dir()
                .map_err(|source| Error::Read("the current directory", source))?,
            theme: self.client_config()?.theme,
        };
        Self::runtime()?.block_on(viz_tui::run(start))?;
        Ok(Exit::Success)
    }

    fn print_config(&self, json: bool) -> Result<Exit> {
        let path = viz_config::config_path(self.config.as_deref())?;
        let exists = path.try_exists().map_err(|source| Error::Check {
            path: path.clone(),
            source,
        })?;
        let endpoint = self.endpoint()?;
        let mut out = io::stdout().lock();
        if json {
            let view = ConfigView::new(path, exists, &endpoint);
            serde_json::to_writer_pretty(&mut out, &view)?;
            writeln!(out)?;
            return Ok(Exit::Success);
        }
        let state = if exists { "exists" } else { "missing" };
        writeln!(out, "config: {} ({state})", path.display())?;
        writeln!(out, "\n[client.server]")?;
        match endpoint {
            Endpoint::Unix(path) => writeln!(out, "socket: {}", path.as_path().display())?,
            Endpoint::Ssh(ssh) => {
                writeln!(out, "ssh: {}", ssh.destination())?;
                writeln!(out, "remote_socket: {}", ssh.remote_socket().display())?;
            }
        }
        Ok(Exit::Success)
    }

    async fn status(endpoint: &Endpoint, json: bool) -> Result<Exit> {
        let connection = Client::connect(endpoint, None).await?;
        let hello = &connection.hello;
        let mut out = io::stdout().lock();
        if json {
            serde_json::to_writer_pretty(
                &mut out,
                &StatusView {
                    endpoint: endpoint.to_string(),
                    version: &hello.version,
                    protocol: hello.protocol,
                    environment: &hello.environment,
                    host: hello.host.as_str(),
                },
            )?;
            writeln!(out)?;
            return Ok(Exit::Success);
        }
        writeln!(
            out,
            "{endpoint}: viz {} (protocol {}), environment {}",
            hello.version, hello.protocol, hello.environment
        )?;
        Ok(Exit::Success)
    }

    /// Writes diagnostics to stderr, filtered by `RUST_LOG` or `default`.
    fn logging(default: &str) {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| default.into());
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(io::stderr)
            .init();
    }

    #[cfg(feature = "tui")]
    fn logging_to(default: &str, log: std::fs::File) {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| default.into());
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Arc::new(log))
            .init();
    }
}

#[derive(Serialize)]
struct ConfigView {
    config: PathBuf,
    exists: bool,
    endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    socket: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_socket: Option<PathBuf>,
}

impl ConfigView {
    fn new(config: PathBuf, exists: bool, endpoint: &Endpoint) -> Self {
        let (socket, ssh, remote_socket) = match endpoint {
            Endpoint::Unix(path) => (Some(path.as_path().to_owned()), None, None),
            Endpoint::Ssh(ssh) => (
                None,
                Some(ssh.destination().to_owned()),
                Some(ssh.remote_socket().to_owned()),
            ),
        };
        Self {
            config,
            exists,
            endpoint: endpoint.to_string(),
            socket,
            ssh,
            remote_socket,
        }
    }
}

#[derive(Serialize)]
struct StatusView<'a> {
    endpoint: String,
    version: &'a str,
    protocol: u32,
    environment: &'a str,
    host: &'a str,
}
