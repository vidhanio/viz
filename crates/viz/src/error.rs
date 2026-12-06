//! Why a `viz` command failed.

use std::{io, path::PathBuf};

use viz_client::protocol::{FormParseError, RunStatus, ThreadId};
use viz_transcript::present::delegation_status;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error(transparent)]
    Endpoint(#[from] viz_client::ResolveEndpointError),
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
    #[error("the thread started without a run")]
    NoRun,
    #[error("the server refused the prompt: {0}")]
    Rejected(String),
    #[error("lost the connection before the server confirmed the prompt; it may still run")]
    Unconfirmed,

    #[error("no delegating thread: pass --parent, or run this from an agent viz started")]
    NoParent,
    #[error("subagent {0} has not started")]
    NotStarted(ThreadId),
    #[error("subagent {task} is still {}", delegation_status(*status))]
    StillRunning { task: ThreadId, status: RunStatus },
    #[error(
        "subagent {task} is waiting on a question: {message}\n\
         Answer it with `viz agent answer {task} <answer>`"
    )]
    ChildAsks { task: ThreadId, message: String },
    #[error("subagent {0} is not waiting on a question")]
    ChildHasNoQuestion(ThreadId),
    #[error(
        "thread {thread} is waiting on a question: {message}\n\
         Answer it with `viz thread answer {thread} <answer>`"
    )]
    ThreadAsks { thread: ThreadId, message: String },
    #[error("thread {0} is not waiting on a question")]
    ThreadHasNoQuestion(ThreadId),
    #[error("thread {0} has no turn to wait for")]
    NoTurn(ThreadId),
    #[error(transparent)]
    Run(#[from] RunError),
    #[error(transparent)]
    Answer(#[from] AnswerError),
}

/// How a turn someone waited on ended without an answer.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{}", .0.as_deref().unwrap_or("run failed"))]
    Failed(Option<String>),
    #[error("{}", .0.as_deref().unwrap_or("run was interrupted"))]
    Interrupted(Option<String>),
    #[error("run was cancelled")]
    Cancelled,
    #[error("wait returned before the run finished")]
    Unfinished,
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
