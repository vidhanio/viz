//! Failures opening or driving a harness session.

/// A harness session operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("harness environment variable {name}: {source}")]
    Secret {
        name: String,
        source: viz_config::ResolveSecretError,
    },
    #[error("could not start harness {command:?}: {source}")]
    Spawn {
        command: String,
        source: std::io::Error,
    },
    #[error("harness failed to start: {error}\n{exit}")]
    Startup {
        error: Box<agent_client_protocol::Error>,
        exit: String,
    },
    #[error(transparent)]
    Acp(#[from] agent_client_protocol::Error),
    #[error("a turn is already running in this session")]
    Busy,
    #[error("the harness has exited")]
    Exited,
}
