//! Validated server endpoints for Unix sockets and OpenSSH.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::{Connection, default_socket, validate_socket_path};

/// A validated server endpoint.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// Local Unix domain socket authenticated by filesystem permissions.
    Unix { path: PathBuf },
    /// A server socket on an OpenSSH host, reached by `sshd` forwarding the
    /// connection straight to it: no remote shell or remote process.
    Ssh {
        destination: String,
        /// Absolute path of the server's Unix socket on `destination`.
        remote_socket: PathBuf,
    },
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
            (Some(destination), Some(remote_socket)) => Self::ssh(destination, remote_socket),
            (Some(_), None) => Err(ResolveEndpointError::MissingRemoteSocket),
            (None, Some(_)) => Err(ResolveEndpointError::RemoteSocketWithoutSsh),
            (None, None) => {
                let path = match &connection.socket {
                    Some(path) => {
                        validate_socket_path(path)?;
                        path.clone()
                    }
                    None => default_socket()?,
                };
                Ok(Self::Unix { path })
            }
        }
    }

    /// Validates an SSH destination and the server socket path on it.
    fn ssh(destination: &str, remote_socket: &Path) -> Result<Self, ResolveEndpointError> {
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
        Ok(Self::Ssh {
            destination: destination.to_owned(),
            remote_socket: remote_socket.to_owned(),
        })
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix { path } => write!(f, "unix://{}", path.display()),
            Self::Ssh { destination, .. } => {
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
