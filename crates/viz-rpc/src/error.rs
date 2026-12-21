//! Transport and RPC error types.

use std::{io, sync::Arc};

use viz_protocol::{PROTOCOL_VERSION, Refusal, RpcError, UnexpectedResponse};

/// Result alias using [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors produced while connecting, framing, or executing RPCs.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Could not establish a transport connection to the endpoint.
    #[error("connecting to {endpoint}: {source}")]
    Connect {
        /// Human-readable endpoint string.
        endpoint: String,
        /// Underlying transport or configuration error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Mutual `tailscaled` `whois` admission refused the peer.
    #[error("tailnet refused: {0}")]
    Refused(Refusal),
    /// The server returned a structured RPC error.
    #[error(transparent)]
    Rpc(#[from] RpcError),
    /// The server answered a request with another method's response.
    #[error(transparent)]
    Unexpected(#[from] UnexpectedResponse),
    /// The server speaks a different protocol version.
    #[error("server speaks protocol {server}, expected {PROTOCOL_VERSION}")]
    VersionMismatch {
        /// Protocol version reported by the server.
        server: u32,
    },
    /// Frame exceeded limits or contained malformed JSON / unexpected wire
    /// messages.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The underlying connection closed before the operation completed.
    #[error("connection closed: {0}")]
    Closed(Arc<str>),
    /// A bounded queue is full, so the operation could not be queued.
    #[error("{0}")]
    Full(&'static str),
    /// Low-level I/O error on the stream.
    #[error(transparent)]
    Io(#[from] io::Error),
}
