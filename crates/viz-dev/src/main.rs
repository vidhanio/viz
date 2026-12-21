//! Dev-only lifecycle CLI for isolated viz sandboxes (`just dev`).

mod real;
mod sandbox;

use std::{
    ffi::OsString,
    fs, io,
    path::Path,
    process::{Child, Command, ExitCode, ExitStatus},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand};
use viz_config::DEV_SANDBOX_ENV;
use viz_testkit::{ProcessIdentity, SignalGuard, TerminationSignal, path_with_viz, signal_process};

use crate::sandbox::{EphemeralSession, Peer, Sandbox, SandboxName, UpOutcome, viz_binary};

#[derive(Debug, Parser)]
#[command(version, about = "Manage isolated viz development sandboxes")]
struct Cli {
    #[command(subcommand)]
    command: DevCommand,
}

#[derive(Debug, Subcommand)]
enum DevCommand {
    /// Create or reuse a named sandbox and start its daemon(s).
    Up(UpArgs),
    /// Attach the TUI to a running named sandbox or an ephemeral one.
    Tui(SessionArgs),
    /// Open an interactive shell configured for a sandbox.
    Shell(SessionArgs),
    /// Run a viz CLI command against a named sandbox.
    Cli(CliArgs),
    /// Show sandbox paths and daemon status.
    Status(NameArgs),
    /// Print sandbox daemon logs.
    Logs(NameArgs),
    /// Stop sandbox daemons while keeping config and state.
    Down(NameArgs),
    /// Stop sandbox daemons and delete the sandbox directory.
    Reset(NameArgs),
}

#[derive(Debug, Args)]
struct NameArgs {
    /// Sandbox name (default: default).
    #[arg(long, default_value = "default")]
    name: String,
}

#[derive(Debug, Args)]
struct UpArgs {
    #[command(flatten)]
    name: NameArgs,
    /// Total local daemons: one main daemon plus N-1 peers.
    #[arg(long, default_value_t = 1)]
    peers: usize,
    /// Copy real harness definitions from the live config.
    #[arg(long)]
    real: bool,
}

#[derive(Debug, Args)]
struct SessionArgs {
    /// Attach to this named sandbox when it is already running.
    #[arg(long)]
    name: Option<String>,
    /// Total local daemons for an ephemeral sandbox.
    #[arg(long, default_value_t = 1)]
    peers: usize,
    /// Copy real harness definitions from the live config.
    #[arg(long)]
    real: bool,
}

#[derive(Debug, Args)]
struct CliArgs {
    /// Sandbox name (default: default).
    #[arg(long, default_value = "default")]
    name: String,
    /// Arguments passed to the viz CLI.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
    args: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(exit) => exit,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        DevCommand::Up(args) => run_up(&args),
        DevCommand::Tui(args) => run_tui(&args),
        DevCommand::Shell(args) => run_shell(&args),
        DevCommand::Cli(args) => run_cli(&args),
        DevCommand::Status(args) => run_status(&args.name),
        DevCommand::Logs(args) => run_logs(&args.name),
        DevCommand::Down(args) => run_down(&args.name),
        DevCommand::Reset(args) => run_reset(&args.name),
    }
}

fn run_up(args: &UpArgs) -> Result<ExitCode> {
    let name = SandboxName::parse(&args.name.name)?;
    let sandbox = Sandbox::create(name)?;
    let outcome = sandbox.up(args.peers, args.real)?;
    print_sandbox_info(&sandbox, outcome);
    Ok(ExitCode::SUCCESS)
}

fn run_tui(args: &SessionArgs) -> Result<ExitCode> {
    let guard = SignalGuard::install()?;
    let session = acquire_session(args.name.as_deref(), args.peers, args.real, "ephemeral")?;
    let config = session.config_path();
    let mut command = Command::new(viz_binary()?);
    command.arg("--config").arg(config).arg("tui");
    command.env_remove("VIZ_THREAD");
    let mut child = command.spawn().context("run viz tui")?;
    let status = wait_child(&mut child, &guard)?;
    Ok(exit_code(status))
}

fn run_shell(args: &SessionArgs) -> Result<ExitCode> {
    let guard = SignalGuard::install()?;
    let session = acquire_session(args.name.as_deref(), args.peers, args.real, "ephemeral")?;
    let binary = viz_binary()?;
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh"));
    let mut command = Command::new(shell);
    command.env("VIZ_CONFIG", session.config_path());
    command.env(DEV_SANDBOX_ENV, "1");
    command.env("PATH", path_with_viz(&binary));
    command.env_remove("VIZ_THREAD");
    let mut child = command.spawn().context("run shell")?;
    let status = wait_child(&mut child, &guard)?;
    Ok(exit_code(status))
}

fn run_cli(args: &CliArgs) -> Result<ExitCode> {
    let name = SandboxName::parse(&args.name)?;
    let sandbox = Sandbox::open(name)?;
    let mut command = Command::new(viz_binary()?);
    command
        .arg("--config")
        .arg(sandbox.config_path())
        .args(&args.args);
    command.env_remove("VIZ_THREAD");
    let status = command
        .status()
        .with_context(|| format!("run viz {}", args.args.join(" ")))?;
    Ok(exit_code(status))
}

fn run_status(raw_name: &str) -> Result<ExitCode> {
    let name = SandboxName::parse(raw_name)?;
    let path = Sandbox::named_path(&name);
    if !path.is_dir() {
        println!("sandbox {name}: not created ({})", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    let sandbox = Sandbox::open(name)?;
    let running = sandbox.is_running()?;
    println!("sandbox: {}", sandbox.name());
    println!("path:    {}", sandbox.dir().path().display());
    println!("config:  {}", sandbox.config_path().display());
    println!("socket:  {}", sandbox.socket_path()?.display());
    match sandbox.main_identity()? {
        Some(identity) => println!(
            "main:    pid {} ({})",
            identity.pid(),
            if running { "running" } else { "stale" }
        ),
        None => println!("main:    stopped"),
    }
    for peer in sandbox.existing_peers()? {
        print_peer_status(&peer)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn print_peer_status(peer: &Peer) -> Result<()> {
    match ProcessIdentity::read(&peer.pid_path())? {
        Some(identity) => println!(
            "{}: pid {} ({})",
            peer.name(),
            identity.pid(),
            if identity.matches_config(&peer.config_path()) {
                "running"
            } else {
                "stale"
            }
        ),
        None => println!("{}: stopped", peer.name()),
    }
    Ok(())
}

fn run_logs(raw_name: &str) -> Result<ExitCode> {
    let name = SandboxName::parse(raw_name)?;
    let path = Sandbox::named_path(&name);
    if !path.is_dir() {
        bail!("sandbox {name} does not exist");
    }
    let sandbox = Sandbox::open(name)?;
    print_log("main", &sandbox.log_path())?;
    for peer in sandbox.existing_peers()? {
        print_log(peer.name(), &peer.log_path())?;
    }
    Ok(ExitCode::SUCCESS)
}

fn print_log(label: &str, path: &Path) -> Result<()> {
    match fs::read_to_string(path) {
        Ok(text) => {
            println!("==> {label} ({}) <==", path.display());
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            println!("==> {label} ({}) <== (no log)", path.display());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read log {}", path.display()));
        }
    }
    Ok(())
}

fn run_down(raw_name: &str) -> Result<ExitCode> {
    let name = SandboxName::parse(raw_name)?;
    let path = Sandbox::named_path(&name);
    if !path.is_dir() {
        println!("sandbox {name} is not created");
        return Ok(ExitCode::SUCCESS);
    }
    let sandbox = Sandbox::open(name)?;
    sandbox.stop_all()?;
    println!("sandbox {} stopped", sandbox.name());
    Ok(ExitCode::SUCCESS)
}

fn run_reset(raw_name: &str) -> Result<ExitCode> {
    let name = SandboxName::parse(raw_name)?;
    let path = Sandbox::named_path(&name);
    if !path.is_dir() {
        println!("sandbox {name} is not created");
        return Ok(ExitCode::SUCCESS);
    }
    let sandbox = Sandbox::open(name)?;
    sandbox.reset()?;
    println!("sandbox {} reset", sandbox.name());
    Ok(ExitCode::SUCCESS)
}

enum Session {
    Existing(Sandbox),
    Ephemeral(EphemeralSession),
}

impl Session {
    fn config_path(&self) -> std::path::PathBuf {
        match self {
            Self::Existing(sandbox) => sandbox.config_path(),
            Self::Ephemeral(session) => session.config_path(),
        }
    }
}

fn acquire_session(
    name: Option<&str>,
    peers: usize,
    real: bool,
    default_name: &str,
) -> Result<Session> {
    if let Some(raw_name) = name {
        let name = SandboxName::parse(raw_name)?;
        if Sandbox::exists(&name) {
            let sandbox = Sandbox::open(name.clone())?;
            if sandbox.is_running()? {
                return Ok(Session::Existing(sandbox));
            }
        }
        let sandbox = Sandbox::ephemeral(name)?;
        let daemons = sandbox.start_ephemeral(peers, real)?;
        return Ok(Session::Ephemeral(EphemeralSession::new(sandbox, daemons)));
    }
    let name = SandboxName::parse(default_name)?;
    let sandbox = Sandbox::ephemeral(name)?;
    let daemons = sandbox.start_ephemeral(peers, real)?;
    Ok(Session::Ephemeral(EphemeralSession::new(sandbox, daemons)))
}

fn print_sandbox_info(sandbox: &Sandbox, outcome: UpOutcome) {
    match outcome {
        UpOutcome::Started => println!("sandbox {} started", sandbox.name()),
        UpOutcome::AlreadyRunning => println!("sandbox {} is already running", sandbox.name()),
    }
    println!("config: {}", sandbox.config_path().display());
    if let Ok(socket) = sandbox.socket_path() {
        println!("socket: {}", socket.display());
    }
    println!("tui:    just dev tui --name {}", sandbox.name());
    println!(
        "cli:    just dev cli --name {} -- harness list",
        sandbox.name()
    );
    println!("shell:  just dev shell --name {}", sandbox.name());
    println!("down:   just dev down --name {}", sandbox.name());
}

fn exit_code(status: ExitStatus) -> ExitCode {
    if status.success() {
        return ExitCode::SUCCESS;
    }
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or_else(|| ExitCode::from(1), ExitCode::from)
}

fn wait_child(child: &mut Child, guard: &SignalGuard) -> Result<ExitStatus> {
    let mut interrupts = 0_u32;
    let mut terminate_sent = false;
    let mut kill_deadline = None;
    loop {
        if let Some(status) = child.try_wait().context("poll child process")? {
            return Ok(status);
        }
        let received_interrupts = guard.take_interrupts();
        let received_terminate = guard.take_terminate();
        if received_interrupts > 0 {
            let first = interrupts == 0;
            interrupts = interrupts.saturating_add(received_interrupts);
            if first && interrupts == 1 {
                let _ignored = signal_process(child.id(), TerminationSignal::Interrupt);
            } else if !terminate_sent {
                let _ignored = signal_process(child.id(), TerminationSignal::Terminate);
                terminate_sent = true;
                kill_deadline = Some(Instant::now() + Duration::from_secs(3));
            }
        }
        if received_terminate && !terminate_sent {
            let _ignored = signal_process(child.id(), TerminationSignal::Terminate);
            terminate_sent = true;
            kill_deadline = Some(Instant::now() + Duration::from_secs(3));
        }
        if kill_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ignored = child.kill();
            kill_deadline = None;
        }
        thread::sleep(Duration::from_millis(25));
    }
}
