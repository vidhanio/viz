//! Failures opening or driving a harness session.

/// A harness session operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A configured environment secret could not be read.
    #[error("harness environment variable {name}: {source}")]
    Secret {
        /// Environment variable name.
        name: String,
        /// Why the secret could not be resolved.
        source: viz_config::ResolveSecretError,
    },
    /// The harness executable could not be started.
    #[error("could not start harness {command:?}: {source}")]
    Spawn {
        /// Configured executable.
        command: String,
        /// Operating-system error.
        source: std::io::Error,
    },
    /// The harness failed while the session was being opened.
    #[error("harness failed to start: {error}\n{exit}")]
    Startup {
        /// The ACP request that failed.
        error: Box<agent_client_protocol::Error>,
        /// How the process ended, with the tail of its stderr.
        exit: String,
    },
    /// The harness rejected a request.
    #[error(transparent)]
    Acp(#[from] agent_client_protocol::Error),
    /// A prompt was sent while the previous turn was still running.
    #[error("a turn is already running in this session")]
    Busy,
    /// The harness has exited; the session must be reopened.
    #[error("the harness has exited")]
    Exited,
}
