//! Validated server endpoints for Unix sockets and OpenSSH.

use std::{fmt, path::PathBuf};

use viz_config::{Connection, default_socket, validate_socket_path};

/// A validated server endpoint.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// Local Unix domain socket authenticated by filesystem permissions.
    Unix { path: PathBuf },
    /// OpenSSH destination running the remote server's stdio bridge.
    Ssh {
        destination: String,
        command: Option<String>,
    },
}

impl Endpoint {
    /// Resolves connection settings, defaulting to
    /// [`viz_config::default_socket`] when no transport is configured.
    ///
    /// # Errors
    ///
    /// Returns an error for conflicting settings or an invalid transport
    /// address.
    pub fn from_connection(connection: &Connection) -> Result<Self, ResolveEndpointError> {
        if let Some(destination) = &connection.ssh {
            if connection.socket.is_some() {
                return Err(ResolveEndpointError::SshConflict);
            }
            if destination.is_empty()
                || destination.starts_with('-')
                || destination
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(ResolveEndpointError::InvalidSshDestination);
            }
            if connection.command.as_ref().is_some_and(|command| {
                command.trim().is_empty() || command.chars().any(char::is_control)
            }) {
                return Err(ResolveEndpointError::InvalidSshCommand);
            }
            return Ok(Self::Ssh {
                destination: destination.clone(),
                command: connection.command.clone(),
            });
        }
        if connection.command.is_some() {
            return Err(ResolveEndpointError::CommandWithoutSsh);
        }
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
    /// SSH cannot share its settings with another transport.
    #[error("ssh cannot be combined with socket")]
    SshConflict,
    /// The SSH destination is empty or contains invalid characters.
    #[error("ssh must be a nonempty destination without whitespace or a leading '-'")]
    InvalidSshDestination,
    /// The remote executable is empty or contains control characters.
    #[error("command must be a nonempty remote executable name or path")]
    InvalidSshCommand,
    /// Only SSH uses a remote executable.
    #[error("command requires ssh")]
    CommandWithoutSsh,
    /// The default or configured Unix socket path is invalid.
    #[error(transparent)]
    Socket(#[from] viz_config::Error),
}
