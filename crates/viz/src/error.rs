use std::{io, process::ExitCode};

use viz_protocol::{ErrorCode, TurnOutcome, WaitOutcome};
pub const EXIT_STATUS: &str = "\
Exit status:
  0   success; a waited run completed
  1   any other error
  2   invalid usage
  3   a waited run failed
  4   a waited run was cancelled
  5   a waited run was interrupted
  6   waiting stopped on an open question
  7   waiting timed out
  8   the thread, subagent, or question does not exist
  9   the server is unreachable, or the operation is unavailable
  10  the operation conflicted with current state";
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success = 0,
    Failure = 1,
    Failed = 3,
    Cancelled = 4,
    Interrupted = 5,
    Question = 6,
    TimedOut = 7,
    NotFound = 8,
    Unreachable = 9,
    Conflict = 10,
}
impl Exit {
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn wait(outcome: &WaitOutcome) -> Self {
        match outcome {
            WaitOutcome::Completed { status, .. } => match status {
                TurnOutcome::Completed => Self::Success,
                TurnOutcome::Failed => Self::Failed,
                TurnOutcome::Cancelled => Self::Cancelled,
                TurnOutcome::Interrupted => Self::Interrupted,
            },
            WaitOutcome::WaitingQuestion { .. } => Self::Question,
            WaitOutcome::Timeout => Self::TimedOut,
            WaitOutcome::Discarded { error: Some(_) } => Self::Failed,
            WaitOutcome::Discarded { error: None } => Self::Cancelled,
        }
    }
}
impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit.code())
    }
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Endpoint(#[from] viz_config::ResolveEndpointError),
    #[error(transparent)]
    Client(#[from] viz_rpc::Error),
    #[error(transparent)]
    Server(#[from] viz_server::ServeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("starting Tokio runtime: {0}")]
    Runtime(#[source] io::Error),
    #[error("{0}")]
    InvalidInput(String),
    #[error("nothing to send")]
    NothingToSend,
    #[error("terminal client: {0}")]
    Tui(String),
}
impl Error {
    #[must_use]
    pub const fn exit(&self) -> Exit {
        let Self::Client(error) = self else {
            return Exit::Failure;
        };
        match error {
            viz_rpc::Error::Rpc(error) => match error.code {
                ErrorCode::NotFound => Exit::NotFound,
                ErrorCode::Unavailable => Exit::Unreachable,
                ErrorCode::Conflict => Exit::Conflict,
                ErrorCode::Timeout => Exit::TimedOut,
                ErrorCode::InvalidInput | ErrorCode::Internal => Exit::Failure,
            },
            viz_rpc::Error::Connect { .. }
            | viz_rpc::Error::Refused(_)
            | viz_rpc::Error::Closed(_) => Exit::Unreachable,
            viz_rpc::Error::Protocol(_)
            | viz_rpc::Error::Unexpected(_)
            | viz_rpc::Error::VersionMismatch { .. }
            | viz_rpc::Error::Io(_)
            | viz_rpc::Error::Full(_) => Exit::Failure,
        }
    }
}
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use std::io;

    use viz_protocol::{ErrorCode, RpcError};

    use super::{Error, Exit};

    #[test]
    fn timeout_rpc_maps_to_timed_out_exit_code() {
        let error = Error::Client(viz_rpc::Error::Rpc(RpcError::new(
            ErrorCode::Timeout,
            "slow",
        )));
        assert_eq!(error.exit(), Exit::TimedOut);
        assert_eq!(Exit::TimedOut.code(), 7);
    }

    #[test]
    fn runtime_error_display_includes_underlying_source() {
        let error = Error::Runtime(io::Error::other("runtime build failed"));
        let text = error.to_string();
        assert!(
            text.contains("runtime build failed"),
            "runtime Display: {text}"
        );
    }
}
