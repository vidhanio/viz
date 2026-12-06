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
mod rpc;
mod server;
mod stdio;
mod wire;
mod workspace;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Config, ConfigError},
    daemon::DaemonError,
    delegations::Delegations,
    environments::Peers,
    error::Error,
    server::Server,
    workspace::{OpenError, Workspace},
};

/// Why the server, or its stdio bridge, stopped. Its [`source`] chain names
/// each cause in turn: a config field, a socket path, a database file.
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
    #[error("resuming threads and delegations")]
    Resume(#[source] Error),
    #[error("serving viz Unix RPC")]
    Serve(#[source] std::io::Error),
    #[error("connecting to server socket {path}")]
    Connect {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("bridging the server socket")]
    Bridge(#[source] std::io::Error),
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

/// Bridges stdin and stdout to the server's Unix socket: the remote end of an
/// SSH connection.
///
/// # Errors
///
/// Returns an error if the socket cannot be resolved or reached.
pub fn stdio(config: Option<&Path>) -> Result<(), ServeError> {
    let path = config::load_socket(config).map_err(Failure::from)?;
    let runtime = runtime()?;
    let result = runtime.block_on(stdio::bridge(&path));
    runtime.shutdown_background();
    Ok(result?)
}

/// The socket the server configured by `config` listens on.
///
/// # Errors
/// Returns configuration errors.
pub fn socket(config: Option<&Path>) -> Result<PathBuf, ServeError> {
    Ok(config::load_socket(config).map_err(Failure::from)?)
}

/// JSON Schema for the shared wire types, as written to
/// `protocol/schema.json`.
///
/// # Errors
///
/// Returns an error if the schema cannot be serialized.
pub fn schema() -> serde_json::Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Schema {
        protocol: u32,
        content_protocol: u8,
        methods: serde_json::Value,
        notification: schemars::Schema,
        git_error_data: schemars::Schema,
        content: ContentSchema,
    }
    #[derive(Serialize)]
    struct ContentSchema {
        request: schemars::Schema,
        response: schemars::Schema,
        variant: schemars::Schema,
    }

    let schema = Schema {
        protocol: wire::PROTOCOL_VERSION,
        content_protocol: viz_protocol::CONTENT_PROTOCOL_VERSION,
        methods: viz_protocol::method_schemas(),
        notification: schemars::schema_for!(wire::Notification),
        git_error_data: schemars::schema_for!(viz_protocol::GitFailure),
        content: ContentSchema {
            request: schemars::schema_for!(viz_protocol::ContentRequest),
            response: schemars::schema_for!(viz_protocol::ContentResponse),
            variant: schemars::schema_for!(viz_protocol::ContentVariant),
        },
    };
    let mut json = serde_json::to_string_pretty(&schema)?;
    json.push('\n');
    Ok(json)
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
    let (workspace, thread_supervisor) = Workspace::open(&config).await?;
    let (delegations, dispatch) = Delegations::new(Arc::clone(&workspace), Arc::clone(&peers));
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
        workspace
            .resume(thread_supervisor)
            .await
            .map_err(Failure::Resume)?;
        supervisor = Some(delegations.resume(dispatch));
        server.run(&config, unix).await
    }
    .await;
    stop.cancel();
    signals.abort();
    delegations.shutdown();
    if let Some(supervisor) = supervisor {
        let _ = supervisor.await;
    }
    if let Some(peer_links) = peer_links {
        peer_links.wait().await;
    }
    workspace.shutdown().await;
    result
}
