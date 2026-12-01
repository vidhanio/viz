//! The viz server: durable ACP threads, tasks, and delegation across
//! environments. The `viz` binary runs it as `viz server`.

#![expect(
    clippy::redundant_pub_crate,
    reason = "modules use pub(crate) explicitly for APIs shared across the crate"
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

use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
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

/// Runs the server in the foreground until SIGTERM or SIGINT.
///
/// # Errors
///
/// Returns an error if the configuration is invalid, the socket cannot be
/// bound, or the state database cannot be opened.
pub fn serve(config: Option<&Path>) -> Result<()> {
    install_crypto();
    let config = Config::load(config)?;
    let activation = daemon::activated_listener()?;
    let host = viz_config::local_host_fingerprint();
    runtime()?.block_on(run(config, activation, host))
}

/// Bridges stdin and stdout to the server's Unix socket: the remote end of an
/// SSH connection.
///
/// # Errors
///
/// Returns an error if the socket cannot be resolved or reached.
pub fn stdio(config: Option<&Path>) -> Result<()> {
    let path = config::load_socket(config)?;
    let runtime = runtime()?;
    let result = runtime.block_on(stdio::bridge(&path));
    runtime.shutdown_background();
    result
}

/// Serves viz's tools to a harness over stdio MCP, forwarding to the endpoint
/// in the bridge's environment.
///
/// # Errors
///
/// Returns an error if the endpoint is missing or unreachable.
pub fn mcp_bridge() -> Result<()> {
    install_crypto();
    runtime()?.block_on(acp::bridge::run()).map_err(Into::into)
}

/// JSON Schema for the shared wire types, as written to
/// `protocol/schema.json`.
///
/// # Errors
///
/// Returns an error if the schema cannot be serialized.
pub fn schema() -> Result<String> {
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
    Ok(json)
}

/// Selects rustls's process-wide crypto provider before any TLS use.
fn install_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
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
