//! What a thread's agent gets from viz: a line on its role, and viz's MCP
//! tools, which act as that thread.
//!
//! A session's tools are bound to the segment it runs in, by a proof only
//! this server can mint ([`SegmentBinding`]). Every call presents it and is
//! admitted only while that segment is still its thread's open one, so the
//! tools of a session lapse the moment its segment closes (a harness switch
//! or a handoff to a fresh session) or the server restarts, with nothing
//! stored to revoke.

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use uuid::Uuid;
use viz_config::SocketPath;
use viz_protocol::{BotHandle, RunId, SegmentBinding, SegmentId, ThreadId};

use super::{StoredId as _, Workspace};
use crate::{
    error::Error,
    rpc::{AgentAuthority, CallCtx, Tenure},
};

/// A tool request that reached viz over a harness's ACP connection, for the
/// server to answer as the segment it presents.
#[derive(Debug)]
pub(crate) struct ToolCall {
    pub(crate) message: viz_acp::ToolMessage,
}

/// Mints and checks segment bindings, and sets up each session with them.
#[derive(Debug)]
pub(crate) struct ThreadTools {
    environment: String,
    /// `viz mcp` as each harness runs it, before the session's binding.
    relay: Option<Relay>,
    /// Drawn at startup and never stored, so bindings lapse with the server.
    key: [u8; 32],
    /// To the server, which answers tool calls made over ACP.
    calls: mpsc::UnboundedSender<ToolCall>,
}

impl ThreadTools {
    pub(super) fn new(
        environment: &str,
        socket: &SocketPath,
        calls: mpsc::UnboundedSender<ToolCall>,
    ) -> Self {
        let command = std::env::current_exe()
            .inspect_err(|error| tracing::warn!(%error, "threads get no viz tools: no executable"))
            .ok();
        let relay = command.map(|command| Relay {
            command,
            env: vec![("VIZ_SOCKET".to_owned(), socket.as_str().to_owned())],
        });
        let mut key = [0; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Self {
            environment: environment.to_owned(),
            relay,
            key,
            calls,
        }
    }

    /// Serves the tools of a thread's sessions to its harness over ACP, when
    /// it can take them so. Each call presents its own session's binding.
    pub(super) fn host(&self) -> viz_acp::ToolHost {
        let calls = self.calls.clone();
        viz_acp::ToolHost::new(move |message| {
            // A closed channel means the server is stopping; dropping the
            // message answers that the call was cancelled.
            drop(calls.send(ToolCall { message }));
        })
    }

    /// The setup of a session of `thread` in `cwd` with no tools: its role
    /// line. For a session that only forks another; the fork's own session
    /// is declared its tools when it reopens in the fork's segment.
    pub(super) fn setup(&self, thread: ThreadId, cwd: &Path) -> viz_acp::SessionSetup {
        let mut setup = viz_acp::SessionSetup::new(cwd);
        setup.instructions = Some(format!(
            "You are running inside viz as thread {thread} in environment {}. Your viz tools \
             start subagents, child threads that take self-contained tasks while you keep \
             working, and manage them.",
            self.environment
        ));
        setup
    }

    /// The setup of a session of `thread` running in `segment` in `cwd`: its
    /// role line, and its tools, bound to the segment.
    pub(super) fn bound_setup(
        &self,
        thread: ThreadId,
        segment: SegmentId,
        cwd: &Path,
    ) -> viz_acp::SessionSetup {
        let mut setup = self.setup(thread, cwd);
        setup.tools = self
            .relay
            .clone()
            .map(|Relay { command, env }| viz_acp::ToolServer {
                command,
                args: vec!["mcp".to_owned()],
                env,
                binding: self.bind(segment),
            });
        setup
    }

    /// Whether this server minted `binding`.
    fn admits(&self, binding: &SegmentBinding) -> bool {
        // `blake3::Hash` compares in constant time.
        self.proof(binding.segment) == blake3::Hash::from_bytes(binding.proof)
    }

    fn bind(&self, segment: SegmentId) -> SegmentBinding {
        SegmentBinding {
            segment,
            proof: *self.proof(segment).as_bytes(),
        }
    }

    fn proof(&self, segment: SegmentId) -> blake3::Hash {
        blake3::keyed_hash(&self.key, segment.as_uuid().as_bytes())
    }
}

/// `viz mcp`, the stdio relay a harness runs to reach this server.
#[derive(Debug, Clone)]
struct Relay {
    command: PathBuf,
    env: Vec<(String, String)>,
}

/// The agent a segment binding admits, as its thread's open segment stands.
pub(crate) struct Agent {
    thread: ThreadId,
    bot: Option<BotHandle>,
    segment: SegmentId,
    /// The run running in the segment, if a turn is under way there.
    turn: Option<RunId>,
}

impl Agent {
    /// The context a tool of `tenure` acts in, if the agent holds it now.
    /// The returned authority is checked again inside the tool's committing
    /// write transaction.
    pub(crate) fn admit(&self, tenure: Tenure) -> Result<CallCtx, Error> {
        let run = match tenure {
            Tenure::Turn => Some(self.turn.ok_or_else(|| {
                Error::invalid("this tool acts for a turn, and none is running in this session")
            })?),
            Tenure::Segment => None,
        };
        Ok(CallCtx::agent(
            self.thread,
            self.bot.clone(),
            AgentAuthority {
                thread: self.thread,
                segment: self.segment,
                tenure,
                run,
            },
        ))
    }
}

impl Workspace {
    /// The agent `binding` admits: the thread whose open segment it names,
    /// as a bot when the thread is a bot's home. Fails unless this server
    /// minted it and the segment is still open.
    pub(crate) async fn agent(&self, binding: &SegmentBinding) -> Result<Agent, Error> {
        if !self.tools.admits(binding) {
            return Err(Error::invalid("invalid segment binding"));
        }
        let segment = binding.segment;
        let segment_key = segment.stored();
        let row = self
            .db
            .read(async move |db| {
                Ok(sqlx::query!(
                    "SELECT t.id AS thread, t.bot,
                        (SELECT r.id FROM runs r
                          WHERE r.thread = s.thread AND r.segment = s.id
                            AND r.status = 'running') AS turn
                     FROM segments s JOIN threads t ON t.id = s.thread
                     WHERE s.id = ?1 AND s.closed_at IS NULL",
                    segment_key
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?
            .ok_or_else(|| {
                Error::invalid(format!(
                    "revoked segment binding: {segment} is no longer its thread's open segment"
                ))
            })?;
        let bot = row
            .bot
            .map(|bot| bot.parse())
            .transpose()
            .map_err(Error::corrupt)?;
        Ok(Agent {
            thread: ThreadId::from_stored(&row.thread)?,
            bot,
            segment,
            turn: row.turn.as_deref().map(RunId::from_stored).transpose()?,
        })
    }
}
