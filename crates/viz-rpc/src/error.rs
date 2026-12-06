//! Errors talking to the server.

use crate::protocol::PROTOCOL_VERSION;

/// Errors talking to the server.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Couldn't reach the server.
    #[error("connecting to {endpoint}")]
    Connect {
        /// The endpoint tried.
        endpoint: String,
        /// The underlying error.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// OpenSSH could not establish the remote transport.
    #[error("SSH: {message}")]
    Ssh {
        /// OpenSSH diagnostic or upgrade failure.
        message: String,
        /// Whether manual intervention is needed before reconnecting.
        permanent: bool,
    },
    /// The server returned a JSON-RPC error.
    #[error("{method}: server error {code}: {message}")]
    Rpc {
        /// The method called.
        method: &'static str,
        /// JSON-RPC error code.
        code: viz_protocol::rpc::ErrorCode,
        /// Error message.
        message: String,
        /// Machine-readable Git operation failure, when applicable.
        git_failure: Option<viz_protocol::GitFailure>,
    },
    /// A request's params couldn't be encoded as JSON.
    #[error("{method}: encoding params")]
    Encode {
        /// The method called.
        method: &'static str,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// A response didn't match the expected shape.
    #[error("{method}: unexpected response")]
    Decode {
        /// The method called.
        method: &'static str,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// The content request exceeded its deadline.
    #[error("{0}: content request timed out")]
    ContentTimeout(&'static str),
    /// A local content destination could not be written.
    #[error("writing downloaded content")]
    WriteContent(#[source] std::io::Error),
    /// The connection closed.
    #[error("connection to the server closed: {0}")]
    Closed(std::sync::Arc<str>),
    /// The peer reported a different environment from the configured
    /// destination.
    #[error("expected environment {expected}, server reported {actual}")]
    Environment {
        /// Configured destination.
        expected: String,
        /// Environment reported by the server.
        actual: String,
    },
    /// The server refused the WebSocket upgrade.
    #[error("the server refused the connection ({status}): {message}")]
    Rejected {
        /// HTTP status: `4xx` when retrying cannot help, `5xx` when it may.
        status: u16,
        /// The server's reason.
        message: String,
    },
    /// The upgrade response lacks a header every viz server sends.
    #[error("the server did not send {0}; it may run an older viz")]
    Upgrade(&'static str),
    /// The server speaks another protocol version.
    #[error("server supports protocol {server}, this client supports {PROTOCOL_VERSION}")]
    Protocol {
        /// The server's protocol version.
        server: u32,
    },
}

impl Error {
    /// Whether retrying requires user intervention.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Ssh { permanent, .. } => *permanent,
            Self::Protocol { .. } | Self::Environment { .. } | Self::Upgrade(_) => true,
            Self::Rejected { status, .. } => (400..500).contains(status),
            _ => false,
        }
    }
}

/// A `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// `error` and its sources, outermost first, joined with `: `: the one-line
/// form of an error chain for status lines and logs.
#[must_use]
pub fn report(error: &dyn std::error::Error) -> String {
    Report(error).to_string()
}

/// Displays an error with its sources, as [`report`] does, for `format!` and
/// tracing fields (`error = %Report(&error)`) without an extra allocation.
#[derive(Debug, Clone, Copy)]
pub struct Report<'a>(pub &'a dyn std::error::Error);

impl std::fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
    }
}
