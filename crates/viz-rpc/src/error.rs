//! Errors talking to the server.

use crate::protocol::{
    HELLO, HelloError, PROTOCOL_VERSION,
    rpc::{RpcError, RpcErrorData},
};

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
        /// OpenSSH diagnostic or handshake failure.
        message: String,
        /// Whether manual intervention is needed before reconnecting.
        permanent: bool,
    },
    /// The server returned an error.
    #[error("{method}: server error {code}: {message}")]
    Rpc {
        /// The method called.
        method: &'static str,
        /// Error code.
        code: viz_protocol::rpc::ErrorCode,
        /// Error message.
        message: String,
        /// Machine-readable Git operation failure, when applicable.
        git_failure: Option<viz_protocol::GitFailure>,
    },
    /// A request's params couldn't be encoded.
    #[error("{method}: encoding params")]
    Encode {
        /// The method called.
        method: &'static str,
        /// The underlying error.
        source: postcard::Error,
    },
    /// A response didn't match the expected shape.
    #[error("{method}: unexpected response")]
    Decode {
        /// The method called.
        method: &'static str,
        /// The underlying error.
        source: postcard::Error,
    },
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
    pub const fn is_permanent(&self) -> bool {
        match self {
            Self::Ssh { permanent, .. } => *permanent,
            Self::Protocol { .. } | Self::Environment { .. } => true,
            Self::Rpc { code, .. } => matches!(
                code,
                &viz_protocol::rpc::ErrorCode::UNAUTHORIZED
                    | &viz_protocol::rpc::ErrorCode::NOT_FOUND
                    | &viz_protocol::rpc::ErrorCode::INVALID_PARAMS
                    | &viz_protocol::rpc::ErrorCode::INVALID_REQUEST
                    | &viz_protocol::rpc::ErrorCode::METHOD_NOT_FOUND
            ),
            Self::Connect { .. }
            | Self::Encode { .. }
            | Self::Decode { .. }
            | Self::WriteContent(_)
            | Self::Closed(_) => false,
        }
    }

    /// Maps an RPC error to a typed transport error.
    ///
    /// Hello carries structured rejection details; mapping them here keeps a
    /// permanent SSH or protocol failure retryable-aware at the caller.
    pub(crate) fn from_rpc(method: &'static str, error: RpcError) -> Self {
        let git_failure = match error.data {
            Some(RpcErrorData::Hello(reason)) if method == HELLO => {
                return match reason {
                    HelloError::Protocol { server } => Self::Protocol { server },
                    HelloError::UnknownEnvironment { expected, actual } => {
                        Self::Environment { expected, actual }
                    }
                    HelloError::Ssh { message } => Self::Ssh {
                        message,
                        permanent: true,
                    },
                };
            }
            Some(RpcErrorData::Git(failure)) => Some(failure),
            Some(RpcErrorData::Hello(_)) | None => None,
        };
        Self::Rpc {
            method,
            code: error.code,
            message: error.message,
            git_failure,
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
