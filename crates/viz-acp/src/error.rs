//! Failures opening or driving a harness session.

/// A live harness session rejected or did not confirm requested settings.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReconcileError {
    /// The harness offers nothing that matches the requested setting.
    #[error("{field}: {reason}")]
    Missing {
        /// Setting that could not be matched.
        field: String,
        /// Why nothing matched.
        reason: String,
    },
    /// The harness offers a different option kind or value domain.
    #[error("{field}: {reason}")]
    Unsupported {
        /// Setting that was not accepted.
        field: String,
        /// Why the offered options do not accept the value.
        reason: String,
        /// Values the harness does offer.
        offered: Vec<String>,
    },
    /// The harness rejected the setting with an RPC error.
    #[error("{field}: harness rejected {value:?}: {message}")]
    Rejected {
        /// Setting that was rejected.
        field: String,
        /// Requested value.
        value: String,
        /// Error reported by the harness.
        message: String,
    },
    /// The harness answered success but did not report the requested value
    /// active in its refreshed options.
    #[error("{field}: harness did not confirm {value:?}")]
    Unconfirmed {
        /// Setting that was not confirmed.
        field: String,
        /// Requested value.
        value: String,
    },
    /// A model, thinking, or mode option was requested through the generic
    /// options map.
    #[error("{option}: model, thinking, and mode options cannot be set as generic options")]
    ForbiddenOption {
        /// Requested specialized option identifier.
        option: String,
    },
    /// The harness connection closed while settings were being reconciled.
    #[error("the harness connection closed while applying settings")]
    TransportClosed,
    /// A previous settings request did not settle before the next turn started.
    #[error("timed out waiting for a previous settings request to finish")]
    TimedOut,
}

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
