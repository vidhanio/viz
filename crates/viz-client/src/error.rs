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
    #[error("unexpected {method} response: {detail}")]
    UnexpectedResponse {
        method: &'static str,
        detail: String,
    },
}

/// Result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

pub fn unexpected(method: &'static str, response: &viz_protocol::Response) -> Error {
    Error::UnexpectedResponse {
        method,
        detail: format!("{response:?}"),
    }
}
