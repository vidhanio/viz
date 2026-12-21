//! Errors returned by the shared client crate.

use viz_config::EnvId;
use viz_protocol::ThreadId;

/// Failure from a client operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Endpoint(#[from] viz_config::ResolveEndpointError),
    #[error(transparent)]
    Rpc(#[from] viz_rpc::Error),
    #[error("workspace client is not connected")]
    NotConnected,
    #[error("unknown environment {0}")]
    UnknownEnv(EnvId),
    #[error("thread {0} is not open")]
    ThreadNotOpen(ThreadId),
}

/// Result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
