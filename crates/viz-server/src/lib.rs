//! The viz server: durable ACP threads, delegations, and delegation across
//! environments. The `viz` binary runs it as `viz server`.

#![expect(
    clippy::redundant_pub_crate,
    reason = "modules use pub(crate) explicitly for APIs shared across the crate"
)]

mod acp;
mod config;
mod daemon;
mod delegations;
mod environments;
mod error;
mod mcp;
mod rpc;
mod server;
mod wire;
mod workspace;

use std::{path::Path, sync::Arc};

use tokio_util::sync::CancellationToken;
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub use workspace::test_util;

use crate::{
    config::{Config, ConfigError},
    daemon::DaemonError,
    delegations::Delegations,
    environments::Peers,
    server::Server,
    workspace::{OpenError, Workspace},
};

/// Why the server stopped. Its [`source`] chain names each cause in turn: a
/// config field, a socket path, a database file.
///
/// [`source`]: std::error::Error::source
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ServeError(#[from] Failure);

/// The causes behind a [`ServeError`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Daemon(#[from] DaemonError),
    #[error("starting Tokio")]
    Runtime(#[source] std::io::Error),
    #[error(transparent)]
    Workspace(#[from] OpenError),
    #[error("serving viz Unix RPC")]
    Serve(#[source] std::io::Error),
}

type Result<T, E = Failure> = std::result::Result<T, E>;

/// Runs the server in the foreground until SIGTERM or SIGINT.
///
/// # Errors
///
/// Returns an error if the configuration is invalid, the socket cannot be
/// bound, or the state database cannot be opened.
pub fn serve(config: Option<&Path>) -> Result<(), ServeError> {
    let config = Config::load(config).map_err(Failure::from)?;
    let activation = daemon::activated_listener().map_err(Failure::from)?;
    let host = viz_config::local_host_fingerprint();
    Ok(runtime()?.block_on(run(config, activation, host))?)
}

/// The socket the server configured by `config` listens on.
///
/// # Errors
/// Returns configuration errors.
pub fn socket(config: Option<&Path>) -> Result<viz_config::SocketPath, ServeError> {
    Ok(config::load_socket(config).map_err(Failure::from)?)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Failure::Runtime)
}

async fn run(
    config: Config,
    activation: Option<std::os::unix::net::UnixListener>,
    host: Option<String>,
) -> Result<()> {
    let unix = daemon::unix_listener(&config.socket, activation)?;
    let stop = CancellationToken::new();
    let signals = daemon::shutdown_signals(stop.clone())?;
    let peers = Arc::new(Peers::new(&config));
    let (tool_calls, calls) = tokio::sync::mpsc::unbounded_channel();
    let (workspace, thread_supervisor) = Workspace::open(&config, tool_calls).await?;
    let (delegations, inboxes) = Delegations::new(Arc::clone(&workspace), Arc::clone(&peers));
    let server = Arc::new(Server::new(
        &config,
        host,
        Arc::clone(&workspace),
        Arc::clone(&peers),
        Arc::clone(&delegations),
        stop.clone(),
    ));
    let mut supervisor = None;
    let mut peer_links = None;
    let result = async {
        peer_links = Some(peers.resume(&stop));
        workspace.resume(thread_supervisor);
        supervisor = Some(delegations.resume(inboxes));
        tokio::spawn(mcp::host(Arc::clone(&server), calls));
        server.run(&config, unix).await
    }
    .await;
    stop.cancel();
    signals.abort();
    delegations.shutdown();
    if let Some(supervisor) = supervisor
        && let Err(error) = supervisor.await
    {
        tracing::debug!(%error, "delegation supervisor did not stop cleanly");
    }
    if let Some(peer_links) = peer_links {
        peer_links.wait().await;
    }
    workspace.shutdown().await;
    result
}
