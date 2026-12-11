//! What a thread's agent gets from viz: a line on its role, and viz's MCP
//! tools, which act as that thread.

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use uuid::Uuid;
use viz_protocol::{ThreadBinding, ThreadId};

/// A thread's tool request that reached viz over its ACP connection, for the
/// server to answer as that thread.
#[derive(Debug)]
pub(crate) struct ToolCall {
    pub(crate) thread: ThreadId,
    pub(crate) message: viz_acp::ToolMessage,
}

/// Mints and checks thread bindings, and sets up each session with them.
#[derive(Debug)]
pub(crate) struct ThreadTools {
    environment: String,
    socket: PathBuf,
    /// The running `viz`, which each harness runs as `viz mcp`.
    executable: Option<PathBuf>,
    /// Drawn at startup and never stored, so bindings lapse with the server.
    key: [u8; 32],
    /// To the server, which answers tool calls made over ACP.
    calls: mpsc::UnboundedSender<ToolCall>,
}

impl ThreadTools {
    pub(super) fn new(
        environment: &str,
        socket: &Path,
        calls: mpsc::UnboundedSender<ToolCall>,
    ) -> Self {
        let executable = std::env::current_exe()
            .inspect_err(|error| tracing::warn!(%error, "threads get no viz tools: no executable"))
            .ok();
        let mut key = [0; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Self {
            environment: environment.to_owned(),
            socket: socket.to_owned(),
            executable,
            key,
            calls,
        }
    }

    /// Serves `thread`'s tools to its harness over ACP, when it can take
    /// them so.
    pub(super) fn host(&self, thread: ThreadId) -> viz_acp::ToolHost {
        let calls = self.calls.clone();
        viz_acp::ToolHost::new(move |message| {
            // A closed channel means the server is stopping; dropping the
            // message answers that the call was cancelled.
            drop(calls.send(ToolCall { thread, message }));
        })
    }

    /// The setup of a session of `thread` in `cwd`: its role line and its
    /// tools.
    pub(super) fn setup(&self, thread: ThreadId, cwd: &Path) -> viz_acp::SessionSetup {
        let mut setup = viz_acp::SessionSetup::new(cwd);
        setup.instructions = Some(format!(
            "You are running inside viz as thread {thread} in environment {}. Your viz tools \
             start subagents, child threads that take self-contained tasks while you keep \
             working, and manage them.",
            self.environment
        ));
        setup.tools = self.executable.as_ref().map(|command| viz_acp::ToolServer {
            command: command.clone(),
            args: vec!["mcp".to_owned()],
            env: vec![
                (
                    "VIZ_SOCKET".to_owned(),
                    self.socket.to_string_lossy().into_owned(),
                ),
                (ThreadBinding::ENV.to_owned(), self.bind(thread).to_string()),
            ],
        });
        setup
    }

    /// Whether this server minted `binding`.
    pub(crate) fn admits(&self, binding: &ThreadBinding) -> bool {
        // `blake3::Hash` compares in constant time.
        self.proof(binding.thread) == blake3::Hash::from_bytes(binding.proof)
    }

    fn bind(&self, thread: ThreadId) -> ThreadBinding {
        ThreadBinding {
            thread,
            proof: *self.proof(thread).as_bytes(),
        }
    }

    fn proof(&self, thread: ThreadId) -> blake3::Hash {
        blake3::keyed_hash(&self.key, thread.as_uuid().as_bytes())
    }
}
