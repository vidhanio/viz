//! Tokio execution of transport commands emitted by the pure client core.

use crate::{
    Client, Connection, ContentClient, Endpoint, Result,
    core::{Change, Command, Core, Event},
    protocol::{
        ClientInfo, Hello, Method, Notification, Snapshot, ThreadId, ThreadSnapshot,
        WorkspaceSnapshot, rpc::ErrorCode,
    },
};

/// Executes core commands using a connected transport.
///
/// # Errors
///
/// Returns the underlying request error.
async fn execute(client: &Client, command: Command) -> Result<Option<Event>> {
    Ok(match command {
        Command::WatchWorkspace(request) => {
            Some(Event::WorkspaceSnapshot(client.request(&request).await?))
        }
        Command::WatchThread(request) => Some(Event::ThreadSnapshot(Box::new(
            client.request(&request).await?,
        ))),
        Command::UnwatchThread(request) => {
            client.request(&request).await?;
            None
        }
        Command::WatchGit(request) => Some(Event::GitSnapshot(client.request(&request).await?)),
        Command::UnwatchGit(request) => {
            client.request(&request).await?;
            None
        }
    })
}

/// A tokio-driven, pull-based client for consumers that own their event loop.
/// Owns the handshake and subscription cursors for one live connection.
#[derive(Debug)]
pub struct Driver {
    connection: Connection,
    core: Core,
}

/// Baselines for an interactive session's workspace and selected thread.
#[derive(Debug)]
pub struct RestoredWatches {
    pub workspace: Snapshot<WorkspaceSnapshot>,
    pub thread: Option<(ThreadId, Box<ThreadSnapshot>)>,
}

impl Driver {
    /// Connects, negotiates a protocol, and installs the session's identity.
    ///
    /// # Errors
    ///
    /// See [`Client::connect`].
    pub async fn connect(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<Self> {
        let connection = Client::connect(endpoint, info, environment).await?;
        Ok(Self {
            connection,
            core: Core::default(),
        })
    }

    /// Server identity and negotiated protocol for this connection.
    #[must_use]
    pub const fn hello(&self) -> &Hello {
        &self.connection.hello
    }

    /// Whether workspace paths on this connection are on the local filesystem.
    /// See [`Connection::same_host`].
    #[must_use]
    pub const fn same_host(&self) -> bool {
        self.connection.same_host
    }

    /// Shares the request handle with jobs running on the same connection.
    #[must_use]
    pub fn requests(&self) -> Client {
        self.connection.client.clone()
    }

    /// Opens both channels against the same environment.
    ///
    /// # Errors
    ///
    /// Returns the connection or handshake error for either channel.
    pub async fn connect_with_content(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<(Self, ContentClient)> {
        let driver = Self::connect(endpoint, info.clone(), environment).await?;
        let content =
            ContentClient::connect(endpoint, info, Some(driver.hello().environment.clone()))
                .await?;
        Ok((driver, content))
    }

    /// Executes a typed one-off method on the current session.
    ///
    /// # Errors
    ///
    /// See [`Client::request`].
    pub async fn request<M: Method>(&self, params: &M) -> Result<M::Response> {
        self.connection.client.request(params).await
    }

    async fn apply(&mut self, event: Event) -> Result<Option<Change>> {
        let transition = self.core.apply(event);
        let Some(command) = transition.command else {
            return Ok(transition.change);
        };
        let failed = match &command {
            Command::WatchWorkspace(request) => Some(Event::WatchWorkspaceFailed(request.stream)),
            Command::WatchThread(request) => Some(Event::WatchThreadFailed(request.stream)),
            Command::WatchGit(request) => Some(Event::WatchGitFailed(request.stream)),
            _ => None,
        };
        match execute(&self.connection.client, command).await {
            Ok(Some(event)) => {
                let mut next = self.core.apply(event);
                if let Some(followup) = next.command.take()
                    && let Err(error) = execute(&self.connection.client, followup).await
                {
                    if matches!(error, crate::Error::Closed) {
                        self.core.apply(Event::Disconnected);
                        return Err(error);
                    }
                    tracing::debug!(%error, "releasing replaced watch subscription");
                }
                Ok(next.change)
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if matches!(error, crate::Error::Closed) {
                    self.core.apply(Event::Disconnected);
                } else if let Some(failure) = failed {
                    self.core.apply(failure);
                }
                Err(error)
            }
        }
    }

    /// Restores the workspace and, if it still exists, the selected thread.
    ///
    /// # Errors
    ///
    /// Returns a watch error unless the selected thread has been deleted.
    pub async fn restore_watches(&mut self, selected: Option<ThreadId>) -> Result<RestoredWatches> {
        let Some(Change::WorkspaceSnapshot(workspace)) = self.watch_workspace().await? else {
            return Err(crate::Error::Closed);
        };
        let thread = if let Some(id) = selected {
            match self.watch_thread(id).await {
                Ok(Some(Change::ThreadSnapshot { thread, state })) => Some((thread, state)),
                Err(crate::Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                }) => None,
                Err(error) => return Err(error),
                Ok(_) => return Err(crate::Error::Closed),
            }
        } else {
            None
        };
        Ok(RestoredWatches { workspace, thread })
    }

    /// Starts a workspace watch and reads its baseline.
    ///
    /// # Errors
    ///
    /// Returns an error if the watch request fails.
    pub async fn watch_workspace(&mut self) -> Result<Option<Change>> {
        self.apply(Event::WatchWorkspace).await
    }

    /// Switches the thread watch and reads its baseline.
    ///
    /// # Errors
    ///
    /// Returns an error if the watch request fails.
    pub async fn watch_thread(&mut self, thread: ThreadId) -> Result<Option<Change>> {
        self.apply(Event::WatchThread(thread)).await
    }

    /// Releases the active thread watch.
    ///
    /// # Errors
    ///
    /// Returns an error if the unwatch request fails.
    pub async fn unwatch_thread(&mut self) -> Result<()> {
        self.apply(Event::UnwatchThread).await.map(drop)
    }

    /// Switches the checkout watch and reads its baseline.
    ///
    /// # Errors
    ///
    /// Returns an error if the watch request fails.
    pub async fn watch_git(&mut self, thread: ThreadId) -> Result<Option<Change>> {
        self.apply(Event::WatchGit(thread)).await
    }

    /// Releases the active checkout watch.
    ///
    /// # Errors
    ///
    /// Returns an error if the unwatch request fails.
    pub async fn unwatch_git(&mut self) -> Result<()> {
        self.apply(Event::UnwatchGit).await.map(drop)
    }

    /// Pulls one update. Dropping this future leaves the receive queue intact.
    pub async fn recv(&mut self) -> Option<Incoming> {
        self.connection.notifications.recv().await.map(Incoming)
    }

    /// Accepts a received update, recovering its watch if there is a gap.
    ///
    /// # Errors
    ///
    /// Returns a connection or server error if recovery fails.
    pub async fn accept(&mut self, incoming: Incoming) -> Result<Option<Change>> {
        self.apply(Event::Notification(incoming.0)).await
    }
}

/// A notification awaiting sequencing by its connection driver.
#[derive(Debug)]
pub struct Incoming(Notification);

impl Drop for Driver {
    fn drop(&mut self) {
        self.connection.client.close();
    }
}
