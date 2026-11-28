//! viz-server runs ACP threads and delegates work to configured environments.

#![expect(
    clippy::redundant_pub_crate,
    reason = "the binary uses pub(crate) explicitly for APIs shared across modules"
)]

mod acp;
mod config;
mod daemon;
mod environments;
mod error;
mod rpc;
mod server;
mod stdio;
mod tasks;
mod tools;
mod wire;
mod workspace;

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use crate::{
    acp::mcp::{Dispatch, Mcp},
    config::Config,
    environments::Peers,
    server::Server,
    tasks::Tasks,
    tools::Tools,
    workspace::Workspace,
};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Read this config file instead of `$VIZ_SERVER_CONFIG` or the default
    /// location.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the server (also the default when no command is given).
    Serve,
    /// Bridge stdin and stdout to the server Unix socket.
    Stdio,
    /// Write JSON Schema for the shared wire types.
    Schema {
        /// Write to this file instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    #[command(hide = true)]
    McpBridge,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let _ = rustls::crypto::ring::default_provider().install_default();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Stdio => stdio(cli.config.as_deref()),
        Command::McpBridge => runtime()?.block_on(acp::bridge::run()).map_err(Into::into),
        Command::Schema { output } => {
            let schema = serde_json::json!({
                "protocol": wire::PROTOCOL_VERSION,
                "contentProtocol": viz_protocol::CONTENT_PROTOCOL_VERSION,
                "methods": viz_protocol::method_schemas(),
                "notification": schemars::schema_for!(wire::Notification),
                "gitErrorData": schemars::schema_for!(viz_protocol::GitFailure),
                "content": {
                    "request": schemars::schema_for!(viz_protocol::ContentRequest),
                    "response": schemars::schema_for!(viz_protocol::ContentResponse),
                    "variant": schemars::schema_for!(viz_protocol::ContentVariant),
                },
            });
            let mut json = serde_json::to_string_pretty(&schema)?;
            json.push('\n');
            if let Some(output) = output {
                std::fs::write(&output, json)
                    .with_context(|| format!("writing {}", output.display()))?;
            } else {
                print!("{json}");
            }
            Ok(())
        }
        Command::Serve => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "viz_server=info".into()),
                )
                .with_writer(std::io::stderr)
                .init();
            let config = Config::load(cli.config.as_deref())?;
            let activation = daemon::activated_listener()?;
            let host = viz_config::local_host_fingerprint();
            runtime()?.block_on(run(config, activation, host))
        }
    }
}

fn stdio(explicit: Option<&std::path::Path>) -> Result<()> {
    let path = config::load_socket(explicit)?;
    let runtime = runtime()?;
    let result = runtime.block_on(stdio::bridge(&path));
    runtime.shutdown_background();
    result
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting Tokio")
}

async fn run(
    config: Config,
    activation: Option<std::os::unix::net::UnixListener>,
    host: Option<String>,
) -> Result<()> {
    let (unix, _socket_guard) = daemon::unix_listener(&config.socket, activation)?;
    let stop = CancellationToken::new();
    let signals = daemon::shutdown_signals(stop.clone())?;
    let peers = Arc::new(Peers::new(&config));
    let (mcp, listener) = Mcp::bind(tools::definitions()).await?;
    let workspace = Workspace::open(&config, mcp.clone()).await?;
    let tasks = Tasks::new(Arc::clone(&workspace), Arc::clone(&peers));
    let tools = Arc::new(Tools::new(
        Arc::clone(&workspace),
        Arc::clone(&peers),
        Arc::clone(&tasks),
    ));
    let dispatch: Arc<dyn Dispatch> = Arc::new(tools::ToolDispatch(Arc::downgrade(&tools)));
    listener.serve(dispatch);
    let server = Arc::new(Server::new(
        &config,
        host,
        Arc::clone(&workspace),
        Arc::clone(&peers),
        Arc::clone(&tasks),
        stop.clone(),
    ));
    let mut supervisor = None;
    let mut peer_links = None;
    let result = async {
        peer_links = Some(peers.resume(&stop));
        workspace.resume().await?;
        supervisor = Some(tasks.resume());
        server.run(&config, unix).await
    }
    .await;
    stop.cancel();
    signals.abort();
    tasks.shutdown();
    if let Some(supervisor) = supervisor {
        let _ = supervisor.await;
    }
    if let Some(peer_links) = peer_links {
        peer_links.wait().await;
    }
    workspace.shutdown().await;
    mcp.stop();
    drop(tools);
    result
}
