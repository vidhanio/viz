//! Connection settings common to all viz clients.

use std::path::PathBuf;

use serde::Deserialize;

/// The `[client.server]` connection table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// Local Unix domain socket path. Defaults to [`crate::default_socket`]
    /// when no transport is configured.
    pub socket: Option<PathBuf>,
    /// OpenSSH destination or host alias.
    pub ssh: Option<String>,
    /// Remote `viz` executable, defaulting to `viz` on the remote `PATH`. The
    /// connection runs `<command> server stdio`.
    pub command: Option<String>,
}

/// The shared `[client]` table, read by every program that talks to a server.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Client {
    /// The server every client connects to.
    pub server: Connection,
}
