//! What a harness learns about running inside viz: environment variables that
//! let the `viz` CLI act for its thread, and system instructions that say so.
//!
//! Agents drive viz through the same CLI a user runs. `VIZ_THREAD` names the
//! agent's own thread, so `viz agent spawn` delegates from it without the
//! agent passing its id, and `VIZ_SOCKET` points the CLI at this server even
//! when the user's client config names another.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use viz_acp::schema::{ContentBlock, SystemPrompt};
use viz_protocol::ThreadId;

/// The thread the harness runs for.
pub(crate) const THREAD_ENV: &str = "VIZ_THREAD";
/// The server socket the CLI should use.
pub(crate) const SOCKET_ENV: &str = "VIZ_SOCKET";
/// The environment the thread runs in.
pub(crate) const ENVIRONMENT_ENV: &str = "VIZ_ENVIRONMENT";

/// What every harness process of this workspace shares.
#[derive(Debug, Clone)]
pub(super) struct AgentContext {
    environment: String,
    socket: PathBuf,
    /// `PATH` with the running `viz` executable's directory first, so the
    /// agent's shell finds the same binary as the server.
    path: Option<OsString>,
}

impl AgentContext {
    pub(super) fn new(environment: &str, socket: &Path) -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_owned));
        let path = dir.and_then(|dir| {
            let rest = std::env::var_os("PATH").unwrap_or_default();
            std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&rest))).ok()
        });
        Self {
            environment: environment.to_owned(),
            socket: socket.to_owned(),
            path,
        }
    }

    /// The variables a harness for `thread` starts with.
    pub(super) fn env(&self, thread: ThreadId) -> Vec<(String, String)> {
        let mut env = vec![
            (THREAD_ENV.to_owned(), thread.to_string()),
            (ENVIRONMENT_ENV.to_owned(), self.environment.clone()),
            (
                SOCKET_ENV.to_owned(),
                self.socket.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(path) = &self.path {
            env.push(("PATH".to_owned(), path.to_string_lossy().into_owned()));
        }
        env
    }

    /// System instructions for `thread`, appended to the harness's own.
    pub(super) fn system_prompt(&self, thread: ThreadId) -> SystemPrompt {
        let text = instructions(thread, &self.environment);
        SystemPrompt::new(vec![ContentBlock::from(text)])
    }
}

fn instructions(thread: ThreadId, environment: &str) -> String {
    format!(
        "\
You are running inside viz, which keeps this conversation as thread {thread} \
in environment {environment}. The `viz` command line talks to it; your shell \
already has VIZ_THREAD set, so commands act on your behalf without you \
passing your own thread id.

Delegate self-contained work to subagents, which run as child threads of \
yours, possibly with another harness or model, in a new worktree, or on \
another environment:

- `viz agent spawn \"<task>\"` starts a subagent and prints its thread id. It \
sees only the text you give it. Options: `--title`, `--worktree` (isolate its \
changes), `--harness`, `--model`, `--env <environment>`, `--to <thread>` (give \
an existing subagent another task), `--wait`.
- Subagents run while you keep working; nothing about them is sent to you. \
`viz agent wait <thread>` blocks until one finishes and prints its result, or \
stops early if it is waiting on a question. `viz agent list` shows your \
subagents with their status and results.
- `viz agent show <thread>` shows one, with the question it is waiting on; \
`viz agent answer <thread> <answer>` answers it; `viz agent cancel <thread>` \
stops it.

Other commands: `viz thread list`, `viz thread read <thread>`, \
`viz thread send <thread> <message>`, `viz harness list`, `viz env list`, \
`viz project list`. Every command takes `--json` for machine-readable output, \
and `viz help <command>` explains it."
    )
}
