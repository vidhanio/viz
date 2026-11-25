//! Validated server endpoints for Unix sockets, HTTP(S), and OpenSSH.

use std::{fmt, net::IpAddr, path::PathBuf};

use tokio_tungstenite::tungstenite::http::Uri;
use viz_config::{
    Connection, ExposeSecret as _, ResolveSecretError, SecretString, default_socket,
    validate_socket_path,
};

/// A validated server endpoint.
///
/// `Debug` never shows the bearer token.
#[derive(Clone)]
pub enum Endpoint {
    /// Local Unix domain socket authenticated by filesystem permissions.
    Unix { path: PathBuf },
    /// Authenticated HTTP(S) TCP origin.
    Http { url: String, token: SecretString },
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
    /// Returns an error for conflicting settings, an invalid transport address,
    /// or an HTTP(S) endpoint without a usable bearer token.
    pub fn from_connection(connection: &Connection) -> Result<Self, ResolveEndpointError> {
        Self::resolve(connection, false)
    }

    /// Resolves a peer connection, allowing an HTTP reverse-proxy path.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid settings or a missing peer destination.
    pub fn from_peer_connection(connection: &Connection) -> Result<Self, ResolveEndpointError> {
        if connection.url.is_none() && connection.ssh.is_none() {
            return Err(ResolveEndpointError::MissingPeerDestination);
        }
        Self::resolve(connection, true)
    }

    fn resolve(connection: &Connection, peer: bool) -> Result<Self, ResolveEndpointError> {
        if let Some(destination) = &connection.ssh {
            if connection.socket.is_some() || connection.url.is_some() || connection.token.is_some()
            {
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
        if connection.socket.is_some() && connection.url.is_some() {
            return Err(ResolveEndpointError::BothSocketAndUrl);
        }
        if let Some(url) = connection.url.as_deref() {
            let uri: Uri = url.parse().map_err(|_| ResolveEndpointError::InvalidUrl)?;
            let scheme = uri.scheme_str().ok_or(ResolveEndpointError::InvalidUrl)?;
            let authority = uri.authority().ok_or(ResolveEndpointError::InvalidUrl)?;
            if !matches!(scheme, "http" | "https")
                || authority.as_str().contains('@')
                || url.contains('#')
                || !peer && !matches!(uri.path(), "" | "/")
                || uri.query().is_some()
            {
                return Err(ResolveEndpointError::InvalidUrl);
            }
            let host = authority.host();
            let loopback = host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback && scheme == "http" {
                return Err(ResolveEndpointError::RemoteHttp);
            }
            let token = connection
                .token
                .as_ref()
                .map(viz_config::Secret::resolve)
                .transpose()?
                .filter(|token| !token.expose_secret().trim().is_empty())
                .ok_or(ResolveEndpointError::MissingToken)?;
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(token.expose_secret())
                .map_err(|_| ResolveEndpointError::InvalidToken)?;
            return Ok(Self::Http {
                url: format!("{scheme}://{authority}{}", uri.path().trim_end_matches('/')),
                token,
            });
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

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix { path } => f
                .debug_struct("Endpoint::Unix")
                .field("path", path)
                .finish(),
            Self::Ssh {
                destination,
                command,
            } => f
                .debug_struct("Endpoint::Ssh")
                .field("destination", destination)
                .field("command", command)
                .finish(),
            Self::Http { url, .. } => f
                .debug_struct("Endpoint::Http")
                .field("url", url)
                .finish_non_exhaustive(),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix { path } => write!(f, "unix://{}", path.display()),
            Self::Http { url, .. } => f.write_str(url),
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
    /// A peer requires an explicit remote destination.
    #[error("peer requires url or ssh")]
    MissingPeerDestination,
    /// SSH cannot share its settings with another transport.
    #[error("ssh cannot be combined with socket, url, or token")]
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
    /// Both `socket` and `url` were configured simultaneously.
    #[error("[client.server] cannot set both socket and url")]
    BothSocketAndUrl,
    /// The address is not a valid HTTP(S) origin.
    #[error(
        "[client.server].url must be an HTTP or HTTPS origin without a path, query, or credentials"
    )]
    InvalidUrl,
    /// Only loopback origins may use plaintext HTTP.
    #[error("[client.server].url must use HTTPS outside loopback")]
    RemoteHttp,
    /// Every TCP origin requires a bearer token.
    #[error("[client.server].url requires a non-empty [client.server].token")]
    MissingToken,
    /// The token cannot be represented in an HTTP header.
    #[error("the bearer token contains invalid HTTP header characters")]
    InvalidToken,
    /// The configured token could not be resolved.
    #[error(transparent)]
    Token(#[from] ResolveSecretError),
    /// The default or configured Unix socket path is invalid.
    #[error(transparent)]
    Socket(#[from] viz_config::Error),
}
