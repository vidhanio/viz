//! Connection settings common to all viz clients.

use std::path::PathBuf;

use serde::Deserialize;

/// The `[client.server]` connection table: either a local Unix socket, or an
/// OpenSSH destination and the server socket on that host.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// Local Unix domain socket path. Defaults to [`crate::default_socket`]
    /// when no transport is configured.
    pub socket: Option<PathBuf>,
    /// OpenSSH destination or host alias.
    pub ssh: Option<String>,
    /// The server's Unix socket on the `ssh` host, which `sshd` connects to
    /// directly (`ssh -W`). Required with `ssh`; the server there must
    /// already be running or socket-activated.
    pub remote_socket: Option<PathBuf>,
}

/// The shared `[client]` table, read by every program that talks to a server.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Client {
    /// The server every client connects to.
    pub server: Connection,
    /// The base16 schemes the desktop and terminal clients paint with.
    pub theme: crate::theme::ThemeConfig,
}
