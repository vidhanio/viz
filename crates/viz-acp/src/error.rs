#![expect(
    clippy::multiple_inherent_impl,
    reason = "`Error` impls split between `error` and `failure`; the adapter details live here"
)]

use std::{io, path::PathBuf};

use agent_client_protocol::ErrorCode;
use thiserror::Error;

/// ACP transport, lifecycle, and turn errors.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("starting ACP harness {command}")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("ACP harness {0} was not started with piped stdio")]
    MissingPipe(String),
    #[error("ACP harness closed: {0}")]
    Closed(String),
    #[error("ACP {method}")]
    Protocol {
        method: String,
        #[source]
        source: Box<agent_client_protocol::Error>,
    },
    #[error("outgoing ACP frame exceeded maximum line length")]
    FrameTooLarge,
    #[error("serializing JSON-RPC")]
    Json(#[from] serde_json::Error),
    #[error("unsupported ACP protocol version {0}")]
    Version(u16),
    #[error("the harness does not support {0}")]
    Unsupported(&'static str),
    #[error("invalid ACP path {0}")]
    Path(PathBuf),
    #[error("{operation}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("resolving harness environment variable {0}")]
    Environment(String),
    #[error("{0} is not available")]
    Unavailable(String),
    #[error("the harness did not apply {0}")]
    Selection(String),
    #[error("invalid value for option {0}")]
    InvalidOption(String),
    #[error("ACP {0} timed out")]
    Timeout(String),
    #[error("the turn was cancelled before it started")]
    Cancelled,
    /// A prompt failure classified for the run's end entry.
    #[error(transparent)]
    Turn(#[from] crate::TurnFailure),
    #[error("the ACP harness did not end the cancelled turn")]
    CancelTimeout,
    #[error("publishing ACP updates")]
    Publish(#[source] Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    #[must_use]
    pub fn protocol(method: &str, source: agent_client_protocol::Error) -> Self {
        Self::Protocol {
            method: method.to_owned(),
            source: Box::new(source),
        }
    }

    /// Whether the harness reported that it does not implement the method.
    #[must_use]
    pub(crate) fn is_method_missing(&self) -> bool {
        matches!(
            self,
            Self::Protocol { source, .. } if source.code == ErrorCode::METHOD_NOT_FOUND
        )
    }

    /// Harnesses that drop or never persisted a session report missing-resource
    /// or invalid-params on restore; we then fall back to a fresh session with
    /// durable history instead of wedging the thread.
    #[must_use]
    pub(crate) fn is_session_missing(&self) -> bool {
        matches!(
            self,
            Self::Protocol { source, .. }
                if source.code == ErrorCode::RESOURCE_NOT_FOUND
                    || source.code == ErrorCode::INVALID_PARAMS
        )
    }

    /// The error for a launch racing workspace shutdown.
    #[must_use]
    pub(crate) fn workspace_closed() -> Self {
        Self::Closed("the workspace is shutting down".to_owned())
    }
}
