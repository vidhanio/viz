//! JSON wire envelope, RPC responses and errors, and the typed [`Method`]
//! contract that decodes a [`Response`] for one request.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    AttachmentData, ChildSummary, EntryPage, Event, FileContent, FileEntry, GitBranch, GitWorktree,
    HarnessInfo, Hello, Request, SearchHit, SubscriptionUsage, ThreadBaseline, ThreadDeleted,
    ThreadDetail, Timer, TurnSummary, WaitOutcome, WorkspaceSnapshot,
};

/// Single frame envelope exchanged over `[u32 big-endian len][UTF-8 JSON]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMessage {
    /// Client-to-server RPC request correlated by `id`.
    Request {
        /// Monotonic per-connection request identifier.
        id: u64,
        /// Request payload.
        request: Request,
    },
    /// Server-to-client reply matching a prior request `id`.
    Response {
        /// Request identifier being answered.
        id: u64,
        /// Typed success response or RPC error.
        result: Result<Response, RpcError>,
    },
    /// Server-to-client asynchronous push event.
    Event {
        /// Event payload.
        event: Event,
    },
}

/// Machine-readable RPC error category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Referenced resource does not exist.
    NotFound,
    /// Request parameters failed validation.
    InvalidInput,
    /// Operation conflicted with current state.
    Conflict,
    /// Peer, harness, or dependency is currently unavailable.
    Unavailable,
    /// Unexpected internal server failure.
    Internal,
    /// Operation timed out before completing.
    Timeout,
}

impl ErrorCode {
    /// Short snake-case label for display and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
            Self::Timeout => "timeout",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error returned by the server inside [`WireMessage::Response`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct RpcError {
    /// Machine-readable error category.
    pub code: ErrorCode,
    /// Human-readable error message.
    pub message: String,
}

impl RpcError {
    /// Constructs a new RPC error with the given code and message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Constructs a [`ErrorCode::NotFound`] error.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// Constructs an [`ErrorCode::InvalidInput`] error.
    #[must_use]
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    /// Constructs a [`ErrorCode::Conflict`] error.
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    /// Constructs an [`ErrorCode::Unavailable`] error.
    #[must_use]
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    /// Constructs an [`ErrorCode::Internal`] error.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// Constructs a [`ErrorCode::Timeout`] error.
    #[must_use]
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Timeout, message)
    }
}

/// Typed server-to-client RPC response matching [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Void acknowledgement for mutations with no return payload.
    Ok,
    /// Reply to [`Request::Hello`].
    Hello(Hello),
    /// Reply to [`Request::WorkspaceSnapshot`].
    WorkspaceSnapshot(WorkspaceSnapshot),
    /// Reply to [`Request::SubscriptionsRefresh`].
    Subscriptions {
        /// Latest subscription usage limits.
        subscriptions: Vec<SubscriptionUsage>,
    },
    /// Reply to [`Request::HarnessesRefresh`].
    Harnesses {
        /// Current harness catalog.
        harnesses: Vec<HarnessInfo>,
    },
    /// Reply to thread creation, fetch, update, move, or fork.
    Thread(Box<ThreadDetail>),
    /// Reply to [`Request::ThreadDelete`].
    ThreadDeleted(ThreadDeleted),
    /// Reply to [`Request::ThreadEntries`].
    Entries(EntryPage),
    /// Reply to [`Request::ThreadSubscribe`].
    ///
    /// Events for later changes follow this response on the connection,
    /// tagged with the baseline's subscription and consecutive revisions.
    ThreadSubscribed(ThreadBaseline),
    /// Reply to [`Request::ThreadSend`] or [`Request::AgentSend`].
    Turn(TurnSummary),
    /// Reply to [`Request::ThreadWait`] or [`Request::AgentWait`].
    Wait {
        /// Outcome of the wait operation.
        outcome: WaitOutcome,
    },
    /// Reply to [`Request::AgentSpawn`] or [`Request::AgentShow`].
    Child(ChildSummary),
    /// Reply to [`Request::AgentList`].
    Children {
        /// Subagents owned by the requested parent thread.
        children: Vec<ChildSummary>,
    },
    /// Reply to [`Request::GitBranches`].
    GitBranches {
        /// Local and remote-tracking branches.
        branches: Vec<GitBranch>,
    },
    /// Reply to [`Request::GitWorktrees`].
    GitWorktrees {
        /// Repository worktrees.
        worktrees: Vec<GitWorktree>,
    },
    /// Reply to [`Request::FileRead`].
    FileContent(FileContent),
    /// Reply to [`Request::FileBrowse`].
    Files {
        /// Matching or listed filesystem entries.
        entries: Vec<FileEntry>,
    },
    /// Reply to [`Request::AttachmentGet`].
    Attachment(AttachmentData),
    /// Reply to [`Request::Search`].
    SearchHits {
        /// Matching transcript snippets.
        hits: Vec<SearchHit>,
    },
    /// Reply to [`Request::BotRemind`].
    Timer(Timer),
    /// Reply to [`Request::BotReminders`].
    Timers {
        /// Scheduled timers.
        timers: Vec<Timer>,
    },
}

/// A [`Response`] variant that does not answer the request it was decoded for.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("unexpected {method} response: {response:?}")]
pub struct UnexpectedResponse {
    /// Wire name of the request that was answered.
    pub method: &'static str,
    /// The response that could not be decoded.
    pub response: Box<Response>,
}

impl UnexpectedResponse {
    /// Records `response` as an unexpected reply to `method`.
    #[must_use]
    pub fn new(method: &'static str, response: Response) -> Self {
        Self {
            method,
            response: Box::new(response),
        }
    }
}

/// Typed parameters of one RPC method and the [`Response`] decoding of its
/// result.
///
/// Every method is defined once in [`crate::methods`], which wires its params
/// struct to a [`Request`] variant and its output to a [`Response`] variant.
pub trait Method: Into<Request> {
    /// Wire method name, such as `"thread.get"`.
    const NAME: &'static str;
    /// Decoded successful result.
    type Output;

    /// Decodes the server's reply to this method.
    ///
    /// # Errors
    /// Returns [`UnexpectedResponse`] when `response` answers another method.
    fn decode(response: Response) -> Result<Self::Output, UnexpectedResponse>;
}

/// A [`Method`] a caller may send directly over a connection someone else
/// manages.
///
/// Every method is direct except the ones that change connection state the
/// owner tracks: the `hello` handshake and thread (un)subscription, which
/// mint and drop the subscription ids its event filtering depends on. Those
/// are marked `@connection` in [`crate::methods`].
pub trait DirectMethod: Method {}
