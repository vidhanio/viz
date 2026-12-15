//! Why a `viz` command failed, and the exit status that tells scripts.

use std::{io, path::PathBuf};

use viz_client::protocol::{
    BotHandle, FormParseError, HarnessRequestId, IdempotencyKey, ThreadId, rpc::ErrorCode,
};

use crate::context::Exit;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Endpoint(#[from] viz_client::ResolveEndpointError),
    #[error("invalid $VIZ_SOCKET: {0}")]
    SocketEnv(viz_config::Error),
    #[error(transparent)]
    Client(#[from] viz_client::Error),
    #[error(transparent)]
    Server(#[from] viz_server::ServeError),
    #[cfg(feature = "tui")]
    #[error(transparent)]
    Tui(#[from] viz_tui::TuiError),
    #[cfg(not(feature = "tui"))]
    #[error("this viz was built without the terminal client; run `viz --help` for its commands")]
    NoTui,
    #[error("starting Tokio")]
    Runtime(#[source] io::Error),
    #[error("reading {0}")]
    Read(&'static str, #[source] io::Error),
    /// `viz mcp` runs only as a harness viz started runs it.
    #[error("viz mcp needs the segment binding viz gives the harnesses it runs")]
    NoBinding,
    #[error("checking {path}")]
    Check {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("writing {path}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("writing output")]
    Output(#[from] io::Error),
    #[error("encoding JSON")]
    Json(#[from] serde_json::Error),

    #[cfg(feature = "tui")]
    #[error("the TUI needs a terminal; use `viz send` to send a prompt from a script")]
    NotATerminal,
    #[error("nothing to send")]
    NothingToSend,
    #[error("starting the viz server")]
    Spawn(#[source] io::Error),
    #[error("the viz server did not start; its log is {}", log.display())]
    ServerStart { log: PathBuf },
    #[error("no earlier thread here")]
    NoEarlierThread,
    #[error("the server refused the prompt: {0}")]
    Rejected(String),
    #[error(
        "lost the connection before the server confirmed; it may still run. \
         Repeat the command with `--key {key}` to retry it at most once"
    )]
    Unconfirmed { key: IdempotencyKey },

    #[error("no project matches {0}")]
    NoProject(String),
    #[error("thread {0} is not waiting on a question")]
    NoQuestion(ThreadId),
    #[error("thread {thread} has no open question {request}")]
    NoRequest {
        thread: ThreadId,
        request: HarnessRequestId,
    },
    #[error(
        "thread {thread} has {} open questions ({}); choose one with `--request`",
        requests.len(),
        requests.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    ManyQuestions {
        thread: ThreadId,
        requests: Vec<HarnessRequestId>,
    },
    /// `on` names the thread or harness that lacks the option.
    #[error("{on} has no option {option}; it has: {available}")]
    NoOption {
        on: String,
        option: String,
        available: String,
    },
    #[error("option {option} is on or off; expected true or false, not {value}")]
    NotBoolean { option: String, value: String },
    #[error(transparent)]
    Answer(#[from] AnswerError),
    #[error("bot {0} lives on the server's machine; edit it there")]
    RemoteBot(BotHandle),
    #[error(transparent)]
    InvalidEditor(#[from] viz_client::editor::InvalidEditor),
    #[error("running {program}")]
    Editor {
        program: String,
        #[source]
        source: io::Error,
    },
}

impl Error {
    /// The exit status that classifies this failure for scripts.
    pub const fn exit(&self) -> Exit {
        match self {
            Self::Client(
                viz_client::Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                }
                | viz_client::Error::Environment { .. },
            )
            | Self::NoProject(_)
            | Self::NoQuestion(_)
            | Self::NoRequest { .. } => Exit::NotFound,
            Self::Client(
                viz_client::Error::Rpc {
                    code: ErrorCode::UNAVAILABLE,
                    ..
                }
                | viz_client::Error::Connect { .. }
                | viz_client::Error::Refused(_)
                | viz_client::Error::Closed(_),
            )
            | Self::Unconfirmed { .. } => Exit::Unreachable,
            Self::Client(
                viz_client::Error::Rpc { .. }
                | viz_client::Error::Encode { .. }
                | viz_client::Error::Decode { .. }
                | viz_client::Error::WriteContent(_)
                | viz_client::Error::Protocol { .. },
            )
            | Self::Config(_)
            | Self::Endpoint(_)
            | Self::SocketEnv(_)
            | Self::Server(_)
            | Self::Runtime(_)
            | Self::Read(..)
            | Self::NoBinding
            | Self::Check { .. }
            | Self::Write { .. }
            | Self::Output(_)
            | Self::Json(_)
            | Self::NothingToSend
            | Self::Spawn(_)
            | Self::ServerStart { .. }
            | Self::NoEarlierThread
            | Self::Rejected(_)
            | Self::ManyQuestions { .. }
            | Self::NoOption { .. }
            | Self::NotBoolean { .. }
            | Self::Answer(_)
            | Self::RemoteBot(_)
            | Self::InvalidEditor(_)
            | Self::Editor { .. } => Exit::Failure,
            #[cfg(feature = "tui")]
            Self::Tui(_) | Self::NotATerminal => Exit::Failure,
            #[cfg(not(feature = "tui"))]
            Self::NoTui => Exit::Failure,
        }
    }
}

/// Why an answer does not fit the question it answers.
#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    #[error("this question has {0} fields; answer each with --field name=value")]
    NotOneField(usize),
    #[error("the question has no field {0}")]
    NoField(String),
    #[error("field {name}")]
    Field {
        name: String,
        #[source]
        source: FormParseError,
    },
    #[error("field {0} is required")]
    Required(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
