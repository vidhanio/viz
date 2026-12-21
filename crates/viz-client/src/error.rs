//! Errors returned by the shared client crate.

use viz_protocol::ThreadId;

/// Failure from a client operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Rpc(#[from] viz_rpc::Error),
    #[error("workspace client is not connected")]
    NotConnected,
    #[error("thread {0} is not open")]
    ThreadNotOpen(ThreadId),
}

/// Result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
