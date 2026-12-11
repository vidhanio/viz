//! Validated server endpoints for Unix sockets and OpenSSH.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::{Connection, SocketPath, default_socket};

/// A validated server endpoint.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// Local Unix domain socket authenticated by filesystem permissions.
    Unix(SocketPath),
    /// A server socket reached through OpenSSH forwarding.
    Ssh(SshEndpoint),
}

/// An OpenSSH destination and an absolute remote socket path accepted by `ssh
/// -W`.
#[derive(Debug, Clone)]
pub struct SshEndpoint {
    destination: String,
    remote_socket: PathBuf,
}

impl Endpoint {
    /// Resolves connection settings, defaulting to the standard socket.
    ///
    /// # Errors
    ///
    /// Returns an error for conflicting settings or an invalid transport
    /// address.
    pub fn from_connection(connection: &Connection) -> Result<Self, ResolveEndpointError> {
        match (&connection.ssh, &connection.remote_socket) {
            (Some(_), _) if connection.socket.is_some() => Err(ResolveEndpointError::SshConflict),
            (Some(destination), Some(remote_socket)) => {
                Ok(Self::Ssh(SshEndpoint::new(destination, remote_socket)?))
            }
            (Some(_), None) => Err(ResolveEndpointError::MissingRemoteSocket),
            (None, Some(_)) => Err(ResolveEndpointError::RemoteSocketWithoutSsh),
            (None, None) => {
                let path = match &connection.socket {
                    Some(path) => SocketPath::new(path.clone())?,
                    None => default_socket()?,
                };
                Ok(Self::Unix(path))
            }
        }
    }
}

impl SshEndpoint {
    fn new(destination: &str, remote_socket: &Path) -> Result<Self, ResolveEndpointError> {
        if destination.is_empty()
            || destination.starts_with('-')
            || destination
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(ResolveEndpointError::InvalidSshDestination);
        }
        let text = remote_socket.to_string_lossy();
        if !text.starts_with('/') || text.contains(':') || text.chars().any(char::is_control) {
            return Err(ResolveEndpointError::InvalidRemoteSocket);
        }
        Ok(Self {
            destination: destination.to_owned(),
            remote_socket: remote_socket.to_owned(),
        })
    }

    /// The OpenSSH destination argument.
    #[must_use]
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The absolute socket path passed to `ssh -W`.
    #[must_use]
    pub fn remote_socket(&self) -> &Path {
        &self.remote_socket
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{}", path.as_path().display()),
            Self::Ssh(ssh) => {
                let destination = ssh.destination();
                write!(
                    f,
                    "ssh://{}",
                    destination.strip_prefix("ssh://").unwrap_or(destination)
                )
            }
        }
    }
}

/// Why [`Endpoint::from_connection`] failed.
#[derive(Debug, thiserror::Error)]
pub enum ResolveEndpointError {
    /// `socket` names a local socket, which SSH does not use.
    #[error("ssh cannot be combined with socket; set remote_socket instead")]
    SshConflict,
    /// The SSH destination is empty or contains invalid characters.
    #[error("ssh must be a nonempty destination without whitespace or a leading '-'")]
    InvalidSshDestination,
    /// SSH needs to know which socket to reach on the remote host.
    #[error("ssh requires remote_socket, the server's Unix socket path on that host")]
    MissingRemoteSocket,
    /// Only SSH uses a remote socket.
    #[error("remote_socket requires ssh")]
    RemoteSocketWithoutSsh,
    /// `ssh -W` takes an absolute path, and reads `:` as a host:port separator.
    #[error("remote_socket must be an absolute path without ':' or control characters")]
    InvalidRemoteSocket,
    /// The default or configured Unix socket path is invalid.
    #[error(transparent)]
    Socket(#[from] crate::Error),
}
