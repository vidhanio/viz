//! Shared protocol types and the server's JSON-RPC envelope.

use serde::Serialize;
use serde_json::value::RawValue;
pub(crate) use viz_acp::StoredAttachment;
use viz_protocol::rpc::{ErrorCode, Response as JsonResponse, RpcError};
pub(crate) use viz_protocol::{
    AttachmentCapabilities, CapacityWait, ContextUsage as Usage, Entry, EntryData as NewEntry,
    EntryId, EntryPage, Environment, EnvironmentStatus, Harness, LiveTurn, Notification, Project,
    PromptAttachment, Run, RunId, RunKind, RunStatus, SearchHit, SetupFailure,
    SlashCommand as Command, ThreadId, ThreadState, ThreadSummary, WaitResult,
    rpc::{Id, IncomingRequest as Request},
};

use crate::error::{Error, Kind, RequestError};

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
    if let Error::Peer { code, .. } = error {
        return *code;
    }
    if let Error::Request(request) = error {
        return match request {
            RequestError::Malformed(_) => ErrorCode::PARSE_ERROR,
            RequestError::NotARequest(_) | RequestError::NoId => ErrorCode::INVALID_REQUEST,
            RequestError::UnknownMethod(_) => ErrorCode::METHOD_NOT_FOUND,
            RequestError::Forbidden(_) => ErrorCode::UNAUTHORIZED,
        };
    }
    match error.kind() {
        Kind::Invalid => ErrorCode::INVALID_PARAMS,
        Kind::NotFound => ErrorCode::NOT_FOUND,
        Kind::Unavailable => ErrorCode::UNAVAILABLE,
        Kind::Internal => ErrorCode::INTERNAL,
    }
}

const fn git_failure(error: &Error) -> Option<viz_protocol::GitFailure> {
    use viz_git::Error as Git;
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
        Git::Hook(_) => Failure::Hook,
        Git::Git { .. } | Git::Io(_) | Git::Worker(_) | Git::Watch(_) => Failure::Unavailable,
    })
}

pub(crate) fn encode(value: impl Serialize) -> Result<Box<RawValue>, Error> {
    Ok(serde_json::value::to_raw_value(&value)?)
}

/// Encodes a method's declared response type, so a route returning any other
/// type fails to compile at the call site.
pub(crate) fn encode_response<M: viz_protocol::Method>(
    response: M::Response,
) -> Result<Box<RawValue>, Error> {
    encode(response)
}

pub(crate) fn raw_params<'a>(request: &'a Request<'_>) -> &'a str {
    request.params.as_deref().map_or("{}", RawValue::get)
}

/// Maps a server error to the JSON-RPC error carried on the wire.
pub(crate) fn rpc_error(error: &Error) -> RpcError {
    RpcError {
        code: error_code(error),
        message: viz_rpc::report(error),
        data: git_failure(error).and_then(|failure| serde_json::to_value(failure).ok()),
    }
}

/// Encodes one JSON-RPC reply, shared by the hello handshake and sessions.
pub(crate) fn encode_reply<T: Serialize>(
    id: Id<'_>,
    result: Result<T, RpcError>,
) -> serde_json::Result<String> {
    serde_json::to_string(&JsonResponse::new(id, result))
}
