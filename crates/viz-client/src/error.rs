//! Errors returned by the shared client crate.

use viz_config::EnvId;
use viz_protocol::{ErrorCode, ThreadId};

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

impl Error {
    /// Whether the daemon reported that the addressed thread or resource does
    /// not exist.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Rpc(viz_rpc::Error::Rpc(rpc)) if rpc.code == ErrorCode::NotFound
        )
    }

    /// Whether the call was interrupted by a connection loss.
    #[must_use]
    pub const fn is_disconnected(&self) -> bool {
        matches!(
            self,
            Self::NotConnected | Self::Rpc(viz_rpc::Error::Closed(_))
        )
    }
}

/// Result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
