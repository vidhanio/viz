//! Shared protocol types and the server's JSON-RPC envelope.

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use viz_protocol::rpc::{ErrorCode, Response as JsonResponse, RpcError};
pub(crate) use viz_protocol::{
    AttachmentCapabilities, ClientKind, ConfigOption, ContextUsage as Usage, Entry,
    EntryData as NewEntry, EntryId, EntryPage, Environment, EnvironmentStatus, Harness, Hello,
    HelloParams, LiveTurn, Notification, OptionValue, Origin, PROTOCOL_VERSION, Project,
    PromptAttachment, QueuedInput, Run, RunId, RunKind, RunStatus, SearchHit,
    SlashCommand as Command, Task, TaskStatus, ThreadId, ThreadState, ThreadSummary,
    ThreadWorktree, ToolCallStatus, WaitResult,
    rpc::{Id, IncomingRequest as Request},
};

use crate::error::{Error, Kind, RequestError};

pub(crate) const RPC_PATH: &str = "/v2/rpc";
pub(crate) const HEALTH_PATH: &str = "/v2/health";
pub(crate) const BLOBS_PATH: &str = "/v2/blobs/{sha}";

pub(crate) use viz_acp::StoredAttachment;

/// Keep the peer's code and message while classifying what its answer means.
pub(crate) fn peer_error(code: ErrorCode, message: &str) -> Error {
    Error::Peer {
        kind: match code {
            ErrorCode::INVALID_PARAMS => Kind::Invalid,
            ErrorCode::NOT_FOUND => Kind::NotFound,
            ErrorCode::UNAVAILABLE => Kind::Unavailable,
            _ => Kind::Internal,
        },
        code,
        message: message.to_owned(),
    }
}

pub(crate) const fn error_code(error: &Error) -> ErrorCode {
    match error {
        Error::Peer { code, .. } => *code,
        Error::Request(request) => match request {
            RequestError::Malformed(_) => ErrorCode::PARSE_ERROR,
            RequestError::NotARequest(_) => ErrorCode::INVALID_REQUEST,
            RequestError::UnknownMethod(_) => ErrorCode::METHOD_NOT_FOUND,
            RequestError::HelloRequired => ErrorCode::HELLO_REQUIRED,
            RequestError::Forbidden(_) => ErrorCode::UNAUTHORIZED,
        },
        error => match error.kind() {
            Kind::Invalid => ErrorCode::INVALID_PARAMS,
            Kind::NotFound => ErrorCode::NOT_FOUND,
            Kind::Unavailable => ErrorCode::UNAVAILABLE,
            Kind::Internal => ErrorCode::INTERNAL,
        },
    }
}

const fn git_failure(error: &Error) -> Option<viz_protocol::GitFailure> {
    use viz_git::{CommandFailure as Command, Error as Git};
    use viz_protocol::GitFailure as Failure;

    let Error::Git(error) = error else {
        return None;
    };
    Some(match error {
        Git::Busy => Failure::Busy,
        Git::Dirty => Failure::Dirty,
        Git::Conflicted => Failure::Conflicted,
        Git::Cancelled => Failure::Cancelled,
        Git::Bare | Git::NotRepository => Failure::NotRepository,
        Git::Invalid(_) => Failure::Invalid,
        Git::StaleCheckpoint => Failure::StaleCheckpoint,
        Git::CheckpointObstruction(_) => Failure::CheckpointObstruction,
        Git::Command { kind, .. } => match kind {
            Command::NonFastForward => Failure::NonFastForward,
            Command::Authentication => Failure::Authentication,
            Command::HostKey => Failure::HostKey,
            Command::HookRejected => Failure::HookRejected,
            Command::NothingToCommit => Failure::NothingToCommit,
            Command::MissingUpstream => Failure::MissingUpstream,
            Command::MissingIdentity => Failure::MissingIdentity,
            Command::BranchAlreadyExists => Failure::BranchAlreadyExists,
            Command::Other => Failure::Command,
        },
        _ => Failure::Unavailable,
    })
}

pub(crate) fn decode<T: DeserializeOwned>(params: Value) -> Result<T, Error> {
    serde_json::from_value(params).map_err(|error| Error::invalid(error.to_string()))
}

pub(crate) fn encode(value: impl Serialize) -> Result<Box<RawValue>, Error> {
    Ok(serde_json::value::to_raw_value(&value)?)
}

pub(crate) fn raw_params<'a>(request: &'a Request<'_>) -> &'a str {
    request
        .params
        .as_deref()
        .map_or("{}", serde_json::value::RawValue::get)
}

pub(crate) fn params<T: DeserializeOwned>(request: &Request<'_>) -> Result<T, Error> {
    crate::rpc::parse(raw_params(request))
}

#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct Response<'a, T>(JsonResponse<'a, T>);

impl<'a, T> Response<'a, T> {
    pub(crate) fn new(id: Id<'a>, result: Result<T, Error>) -> Self {
        Self(JsonResponse::new(
            id,
            result.map_err(|error| RpcError {
                code: error_code(&error),
                message: error.to_string(),
                data: git_failure(&error).and_then(|failure| serde_json::to_value(failure).ok()),
            }),
        ))
    }
}
