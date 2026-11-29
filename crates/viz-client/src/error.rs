//! Errors talking to the server.

use crate::protocol::{HelloParams, Method as _, PROTOCOL_RANGE, ProtocolRange, rpc::ErrorCode};

/// Errors talking to the server.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Couldn't reach the server.
    #[error("connecting to {endpoint}: {source}")]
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
    #[error("{method}: encoding params: {source}")]
    Encode {
        /// The method called.
        method: &'static str,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// A response didn't match the expected shape.
    #[error("{method}: unexpected response: {source}")]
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
    #[error("writing downloaded content: {0}")]
    WriteContent(#[source] std::io::Error),
    /// The connection closed.
    #[error("connection to the server closed")]
    Closed,
    /// The peer reported a different environment from the configured
    /// destination.
    #[error("expected environment {expected}, server reported {actual}")]
    Environment {
        /// Configured destination.
        expected: String,
        /// Environment reported by the server.
        actual: String,
    },
    /// The server speaks another protocol version.
    #[error("server supports protocol {server}, this client supports {PROTOCOL_RANGE}")]
    Protocol {
        /// The server's supported range.
        server: ProtocolRange,
    },
}

impl Error {
    /// Whether retrying requires user intervention.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Ssh { permanent, .. } => *permanent,
            Self::Protocol { .. } | Self::Environment { .. } => true,
            Self::Rpc { method, code, .. } => {
                *method == HelloParams::NAME && *code == ErrorCode::INVALID_PARAMS
            }
            _ => false,
        }
    }
}

/// A `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
