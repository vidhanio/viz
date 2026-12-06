//! Binds a process to one ACP session and opens its update stream.

mod configure;
mod drive;
mod state;

use std::fmt;

pub use drive::{FinalOutput, Finished, Follow, Outcome, Prompt, stop_reason_name};
pub use state::{SessionCommand, SessionSink, SessionSnapshot, is_replay_agent_update};
use tokio::sync::watch;

use crate::{
    Client, ClientEvents, HarnessConfig, Harnesses, OpenSession, SessionSetup, UpdateSink,
    error::Result, lifecycle::SessionOrigin, schema::ContentBlock,
};

/// A thread's open ACP session. Dropping it stops the harness.
pub struct Session {
    agent: Client,
    changes: watch::Receiver<()>,
    updates: watch::Receiver<()>,
    id: String,
    config: HarnessConfig,
    origin: SessionOrigin,
    /// A prompt was sent, so a new session is one the harness has saved.
    prompted: bool,
    /// System instructions for a harness that cannot take them as a system
    /// prompt, sent ahead of the session's first prompt instead.
    instructions: Option<String>,
    /// A failed or abandoned turn left the session in an unknown state.
    broken: bool,
}

impl Session {
    /// Starts the harness in `cwd` with `env` added to its environment and
    /// opens the thread's session as `operation` says. `events` receives the
    /// harness's requests. A system prompt the harness cannot take is sent
    /// ahead of a new session's first prompt. A restore the harness cannot do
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
        env: &[(String, String)],
        events: ClientEvents,
    ) -> Result<Self> {
        let (changes, subscriptions) = watch::channel(());
        let (updates, ready) = watch::channel(());
        let agent = Client::start_with_env(
            harnesses,
            config,
            &setup.cwd,
            env,
            UpdateSink::Session(Box::new(SessionSink::new(changes, updates))),
            events,
        )
        .await?;
        let instructions = if agent.capabilities().system_prompt {
            None
        } else {
            setup.system_prompt.take().map(|prompt| {
                prompt
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
        };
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
        let origin = opened.origin;
        agent
            .connection
            .session(|reply| {
                SessionCommand::Bind(Box::new(opened), agent.capabilities().image, reply)
            })
            .await;
        // A restored session already saw them in its history.
        let instructions = instructions.filter(|_| !matches!(origin, SessionOrigin::Restored));
        Ok(Self {
            agent,
            changes: subscriptions,
            updates: ready,
            id: session_id,
            config: config.clone(),
            origin,
            prompted: false,
            instructions,
            broken: false,
        })
    }

    pub async fn snapshot(&self) -> SessionSnapshot {
        self.agent
            .connection
            .session(SessionCommand::Snapshot)
            .await
    }

    /// Signals session-level changes and queued idle transcript content.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<()> {
        let mut changes = self.changes.clone();
        changes.borrow_and_update();
        changes
    }

    /// Whether unsolicited transcript updates are buffered.
    pub async fn has_idle_updates(&self) -> bool {
        self.agent.connection.session(SessionCommand::HasIdle).await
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
            tracing::debug!(error = &error as &dyn std::error::Error, session = %self.id, "closing an ACP session");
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
