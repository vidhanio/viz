//! Binds a process to one ACP session and opens its update stream.

mod configure;
mod drive;
mod state;

use std::{
    fmt,
    sync::{Arc, Mutex},
};

pub use drive::{Outcome, Prompt, stop_reason_name};
pub use state::{SessionSink, SessionSnapshot, is_replay_agent_update};
use state::{State, UpdateReceiver, lock, update_sink};
use tokio::sync::watch;

use crate::{
    Client, ClientEvents, Error, HarnessConfig, Harnesses, OpenSession, SessionSetup, bridge,
    error::Result,
    lifecycle::SessionOrigin,
    mcp::McpEndpoint,
    schema::{EnvVariable, HttpHeader, McpServer, McpServerHttp, McpServerStdio},
};

/// A thread's open ACP session. Dropping it stops the harness.
pub struct Session {
    agent: Client,
    state: Arc<Mutex<State>>,
    changes: Arc<watch::Sender<()>>,
    idle: UpdateReceiver,
    id: String,
    config: HarnessConfig,
    origin: SessionOrigin,
    /// A prompt was sent, so a new session is one the harness has saved.
    prompted: bool,
    mcp: Option<McpEndpoint>,
    /// A failed or abandoned turn left the session in an unknown state.
    broken: bool,
}

impl Session {
    /// Starts the harness in `cwd` and opens the thread's session as
    /// `operation` says. `mcp` gives the agent viz's tools, and `events`
    /// receives the harness's requests. A restore the harness cannot do
    /// opens a new session, which [`Self::fell_back`] reports.
    ///
    /// Dropping the future stops the harness.
    ///
    /// # Errors
    /// Returns handshake or session request errors.
    pub async fn open(
        harnesses: &Harnesses,
        config: &HarnessConfig,
        mut setup: SessionSetup,
        operation: OpenSession<'_>,
        mcp: Option<&McpEndpoint>,
        events: ClientEvents,
    ) -> Result<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let changes = Arc::new(watch::channel(()).0);
        let agent = Client::start_with_endpoint(
            harnesses,
            config,
            &setup.cwd,
            update_sink(&state, &changes),
            events,
            mcp.cloned(),
        )
        .await?;
        if let Some(endpoint) = mcp
            && !setup.mcp_servers.contains(&endpoint.acp_server())
        {
            setup.mcp_servers.push(declaration(&agent, endpoint)?);
        }
        if !agent.capabilities().additional_directories {
            setup.additional_directories.clear();
        }
        let opened = match agent
            .with_deadline("opening session".to_owned(), agent.open(&setup, operation))
            .await
        {
            Ok(opened) => opened,
            Err(error) => {
                agent.close().await;
                return Err(error);
            }
        };
        let session_id = opened.id.0.to_string();
        let idle = lock(&state).bind(&session_id, opened.modes, opened.options);
        Ok(Self {
            agent,
            state,
            changes,
            idle,
            id: session_id,
            config: config.clone(),
            origin: opened.origin,
            prompted: false,
            mcp: mcp.cloned(),
            broken: false,
        })
    }

    /// Whether stopping the harness now loses nothing: the harness can
    /// reopen the session, and has saved it.
    #[must_use]
    pub const fn is_restorable(&self) -> bool {
        self.agent.capabilities().can_restore() && (self.restored() || self.prompted)
    }

    /// The runner's ACP session ID, to persist so the thread reopens the same
    /// session.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether a restore opened a new session instead, which needs the
    /// thread's history handed to it.
    #[must_use]
    pub const fn fell_back(&self) -> bool {
        matches!(self.origin, SessionOrigin::Fallback)
    }

    const fn restored(&self) -> bool {
        matches!(self.origin, SessionOrigin::Restored)
    }

    /// Tells the harness the session is done here, when it supports closing,
    /// then stops the harness.
    pub async fn close(self) {
        if self.agent.capabilities().close
            && self.is_alive()
            && let Ok(Err(error)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                self.agent.close_session(&self.id),
            )
            .await
        {
            tracing::debug!(%error, session = %self.id, "closing an ACP session");
        }
        self.agent.close().await;
    }

    /// Invalidates the session and stops the harness immediately.
    pub async fn disconnect(&self) {
        self.agent.close().await;
    }

    /// Waits for the harness transport to close.
    pub async fn closed(&self) {
        self.agent.closed().await;
    }

    /// Whether the session can take another turn.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        !self.broken && !self.agent.is_closed()
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

/// Declares the scoped endpoint using HTTP, ACP, or the executable's stdio
/// bridge.
fn declaration(agent: &Client, endpoint: &McpEndpoint) -> Result<McpServer> {
    if agent.capabilities().mcp_http {
        return Ok(McpServer::Http(
            McpServerHttp::new("viz", endpoint.url()).headers(vec![HttpHeader::new(
                "Authorization",
                format!("Bearer {}", endpoint.token()),
            )]),
        ));
    }
    if agent.capabilities().mcp_acp {
        return Ok(endpoint.acp_server());
    }
    let executable = std::env::current_exe().map_err(|source| Error::Io {
        operation: "locating the MCP bridge executable",
        source,
    })?;
    Ok(McpServer::Stdio(
        McpServerStdio::new("viz", executable)
            .args(vec!["mcp-bridge".to_owned()])
            .env(vec![
                EnvVariable::new(bridge::URL_ENV, endpoint.url()),
                EnvVariable::new(bridge::TOKEN_ENV, endpoint.token()),
            ]),
    ))
}
