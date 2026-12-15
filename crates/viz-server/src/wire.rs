//! Shared protocol types and the server's RPC envelope.

use serde::Serialize;
pub(crate) use viz_acp::StoredAttachment;
pub(crate) use viz_protocol::{
    Entry, EntryData as NewEntry, EntryId, EntryPage, Environment, EnvironmentStatus, Harness,
    LiveTurn, Project, PromptAttachment, Run, RunKind, RunStatus, SearchHit, SetupFailure,
    ThreadId, ThreadState, WaitEnd, WaitResult, WaitUntil,
};
use viz_protocol::{
    Notification, WireBytes,
    rpc::{ErrorCode, ResponseFrame, RpcError, RpcErrorData, ServerFrame},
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
        Git::Dirty | Git::UncommittedChanges => Failure::Dirty,
        Git::Conflicted => Failure::Conflicted,
        Git::Cancelled => Failure::Cancelled,
        Git::Bare | Git::NotRepository => Failure::NotRepository,
        Git::Invalid(_) => Failure::Invalid,
        Git::Hook(_) => Failure::Hook,
        Git::Git { .. }
        | Git::Io(_)
        | Git::Worker(_)
        | Git::Watch(_)
        | Git::RevertAbort(_)
        | Git::PostCommit(_) => Failure::Unavailable,
    })
}

/// Encodes a method's declared response type, so a route returning any other
/// type fails to compile at the call site.
pub(crate) fn encode_response<M: viz_protocol::Method>(
    response: &M::WireResponse,
) -> Result<Vec<u8>, Error> {
    viz_protocol::encode(response).map_err(Error::Encode)
}

/// Maps a server error to the RPC error carried on the wire.
pub(crate) fn rpc_error(error: &Error) -> RpcError {
    RpcError {
        code: error_code(error),
        message: viz_rpc::report(error),
        data: git_failure(error).map(RpcErrorData::Git),
    }
}

/// Encodes one response frame around an encoded result, shared by the hello
/// handshake and sessions.
pub(crate) fn encode_reply(
    id: u64,
    result: Result<Vec<u8>, RpcError>,
) -> Result<Vec<u8>, postcard::Error> {
    viz_protocol::encode(&ServerFrame::<Notification>::Response(ResponseFrame {
        id,
        result: result.map(WireBytes),
    }))
}

/// Encodes one response frame around a value, shared by the hello handshake
/// and sessions.
pub(crate) fn encode_value_reply<T: Serialize>(
    id: u64,
    result: Result<T, RpcError>,
) -> Result<Vec<u8>, postcard::Error> {
    let result = match result {
        Ok(value) => Ok(viz_protocol::encode(&value)?),
        Err(error) => Err(error),
    };
    encode_reply(id, result)
}
