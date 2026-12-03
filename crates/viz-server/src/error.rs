//! Server failures before they are mapped onto a transport response.
//!
//! Callers branch on [`Error::kind`] or on a variant; only `crate::wire` knows
//! JSON-RPC codes.

use viz_protocol::{RunId, TaskId, ThreadId};

use crate::workspace::{
    FileError,
    decisions::{
        lifecycle, placement, projects, requests,
        runs::{Busy, NotQueued},
        threads,
    },
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("no thread {0}")]
    NoThread(ThreadId),
    #[error("no run {run} in thread {thread}")]
    NoRun { thread: ThreadId, run: RunId },
    #[error("no task {0}")]
    NoTask(TaskId),
    #[error("no project {0}")]
    NoProject(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Busy(#[from] Busy),
    #[error(transparent)]
    NotQueued(#[from] NotQueued),
    #[error(transparent)]
    Thread(#[from] threads::Rejection),
    #[error(transparent)]
    Placement(#[from] placement::Rejection),
    #[error(transparent)]
    Triage(#[from] lifecycle::Rejection),
    #[error(transparent)]
    Project(#[from] projects::Rejection),
    #[error(transparent)]
    Answer(#[from] requests::Rejection),
    /// Input that violates a documented constraint.
    #[error("{0}")]
    Invalid(String),
    /// A dependency is stopped, unreachable, or still working.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Request(#[from] RequestError),
    /// A configured environment answered with an error.
    #[error("{message}")]
    Peer {
        kind: Kind,
        code: viz_protocol::rpc::ErrorCode,
        message: String,
    },
    #[error("environment {environment}")]
    PeerTransport {
        environment: String,
        source: crate::environments::PeerRpcError,
    },
    #[error("workspace database")]
    Database(#[from] rusqlite::Error),
    #[error("workspace SQLite writer stopped")]
    WriterStopped,
    /// A stored value this version cannot interpret.
    #[error("corrupt workspace record: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sweep(#[from] crate::workspace::SweepError),
    /// The workspace's own files (blobs, uploads, attachments) could not be
    /// read or written.
    #[error("{0}")]
    Storage(&'static str, #[source] std::io::Error),
    /// A stored blob could not be read.
    #[error("reading blob {blob}")]
    Blob {
        blob: String,
        #[source]
        source: FileError,
    },
    #[error("blob {0} is missing from disk")]
    MissingBlob(String),
    #[error("blob exceeds its {0}-byte limit")]
    BlobTooLarge(u64),
    /// An entry's spilled payload could not be read.
    #[error("reading an entry's payload")]
    EntryPayload(#[source] Box<Self>),
    /// A blocking job stopped before it finished.
    #[error("the {0} worker stopped")]
    Worker(&'static str, #[source] tokio::task::JoinError),
    /// A file the caller named could not be resolved or read.
    #[error("couldn't {0}")]
    File(&'static str, #[source] FileError),
    #[error("cannot read directory {path}")]
    Directory {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("not a directory: {0}")]
    NotADirectory(std::path::PathBuf),
    /// An image the caller supplied could not be read.
    #[error("couldn't {0} the image")]
    Image(&'static str, #[source] image::ImageError),
    /// A preview could not be encoded.
    #[error("encoding a {0} thumbnail")]
    Thumbnail(&'static str, #[source] image::ImageError),
    #[error("invalid parameters")]
    Params(#[source] serde_json::Error),
    #[error(transparent)]
    Key(#[from] viz_protocol::InvalidKey),
    #[error(transparent)]
    Frame(#[from] viz_protocol::ContentFrameError),
    #[error(transparent)]
    Git(#[from] viz_git::Error),
    /// A harness operation failed.
    #[error(transparent)]
    Harness(#[from] viz_acp::Error),
}

/// Failures of the JSON-RPC exchange itself.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RequestError {
    #[error("malformed JSON")]
    Malformed(#[source] serde_json::Error),
    #[error("not a JSON-RPC 2.0 request")]
    NotARequest(#[source] serde_json::Error),
    #[error("expected a JSON-RPC 2.0 request with an ID")]
    NoId,
    #[error("unknown method {0}")]
    UnknownMethod(String),
    #[error("call hello first")]
    HelloRequired,
    #[error("{0} is not permitted for this session")]
    Forbidden(String),
}

/// What a caller can do about an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Invalid,
    NotFound,
    Unavailable,
    Internal,
}

impl Error {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(message.into())
    }

    /// Maps a stopped blocking job, for `map_err`.
    pub(crate) fn worker(job: &'static str) -> impl FnOnce(tokio::task::JoinError) -> Self {
        move |source| Self::Worker(job, source)
    }

    /// Maps a failed storage operation, for `map_err`.
    pub(crate) fn storage(operation: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Storage(operation, source)
    }

    /// Maps a failed read of a file the caller named, for `map_err`.
    pub(crate) fn file(operation: &'static str) -> impl FnOnce(FileError) -> Self {
        move |source| Self::File(operation, source)
    }

    pub(crate) fn corrupt(message: impl std::fmt::Display) -> Self {
        Self::Corrupt(message.to_string())
    }

    pub(crate) const fn kind(&self) -> Kind {
        match self {
            Self::NoThread(_)
            | Self::NoRun { .. }
            | Self::NoTask(_)
            | Self::NoProject(_)
            | Self::NotFound(_)
            | Self::MissingBlob(_) => Kind::NotFound,
            Self::Busy(_)
            | Self::NotQueued(_)
            | Self::Thread(_)
            | Self::Answer(_)
            | Self::Triage(_)
            | Self::Git(_)
            | Self::Project(_)
            | Self::Placement(_)
            | Self::Invalid(_)
            | Self::Request(_)
            | Self::BlobTooLarge(_)
            | Self::File(..)
            | Self::Directory { .. }
            | Self::NotADirectory(_)
            | Self::Image(..)
            | Self::Params(_)
            | Self::Key(_)
            | Self::Frame(_)
            | Self::Harness(viz_acp::Error::InvalidOption(_)) => Kind::Invalid,
            Self::Unavailable(_)
            | Self::PeerTransport { .. }
            | Self::Storage(..)
            | Self::Blob { .. }
            | Self::EntryPayload(_)
            | Self::Worker(..)
            | Self::Thumbnail(..) => Kind::Unavailable,
            Self::Peer { kind, .. } => *kind,
            Self::Database(_)
            | Self::WriterStopped
            | Self::Corrupt(_)
            | Self::Json(_)
            | Self::Io(_)
            | Self::Sweep(_)
            | Self::Harness(_) => Kind::Internal,
        }
    }

    /// Whether repeating the same request cannot succeed, so an offer that got
    /// this answer was definitely refused.
    pub(crate) const fn rejected(&self) -> bool {
        matches!(self.kind(), Kind::Invalid | Kind::NotFound)
    }
}
