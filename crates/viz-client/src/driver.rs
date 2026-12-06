//! Tokio execution of transport commands emitted by the pure client core.

use viz_rpc::Notification;

use crate::{
    Client, Connection, Endpoint, Result,
    core::{Change, Command, Core, Event, Recovery},
    protocol::{
        Hello, ListQueue, ListRequests, Method, Snapshot, ThreadChange, ThreadId, ThreadSnapshot,
        ThreadState, Watch, WatchPage, WatchWorkspace, WorkspaceSnapshot, limits, rpc::ErrorCode,
    },
};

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

/// The failure event that ends a watch attempt, when `command` starts one.
const fn failure_event(command: &Command) -> Option<Event> {
    match command {
        Command::WatchWorkspace(request) => Some(Event::WatchWorkspaceFailed(request.stream)),
        Command::WatchThread {
            request,
            recovery: false,
        } => Some(Event::WatchThreadFailed(request.stream)),
        Command::WatchGit { request, .. } => Some(Event::WatchGitFailed(request.stream)),
        Command::WatchThread { recovery: true, .. }
        | Command::UnwatchThread(_)
        | Command::UnwatchGit(_) => None,
    }
}

/// The thread whose watch a recovery command re-establishes.
const fn recovering_thread(command: &Command) -> Option<ThreadId> {
    match command {
        Command::WatchThread {
            request,
            recovery: true,
        } => Some(request.thread),
        Command::WatchGit {
            request,
            recovery: true,
        } => Some(request.thread),
        Command::WatchWorkspace(_)
        | Command::WatchThread {
            recovery: false, ..
        }
        | Command::WatchGit {
            recovery: false, ..
        }
        | Command::UnwatchThread(_)
        | Command::UnwatchGit(_) => None,
    }
}

impl Driver {
    /// Connects, checks the protocol version, and installs the session's
    /// identity.
    ///
    /// # Errors
    ///
    /// See [`Client::connect`].
    pub async fn connect(endpoint: &Endpoint, environment: Option<&str>) -> Result<Self> {
        let connection = Client::connect(endpoint, environment).await?;
        Ok(Self {
            connection,
            core: Core::default(),
        })
    }

    /// Server identity and protocol version for this connection.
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

    /// Executes a typed one-off method on the current session.
    ///
    /// # Errors
    ///
    /// See [`Client::request`].
    pub async fn request<M: Method>(&self, params: &M) -> Result<M::Response> {
        self.connection.client.request(params).await
    }

    /// Retain accepted durable cursors and state across a connection loss.
    pub fn take_recovery(&mut self) -> Recovery {
        std::mem::take(&mut self.core.recovery)
    }

    /// Reads the remaining pages of a bounded thread state, leaving the
    /// complete request and queue lists in `state`.
    ///
    /// Watched state is capped by the server so one notification fits a
    /// frame. Interactive clients want the whole list, so the shared driver
    /// finishes it here. Request bodies stay projected; a client reads the
    /// original through `request.body` only when it opens a form.
    ///
    /// # Errors
    ///
    /// Returns a request error if a continuation page cannot be read.
    pub async fn hydrate_thread_state(
        &self,
        thread: ThreadId,
        state: &mut ThreadState,
    ) -> Result<()> {
        if state.requests_next.is_none() && state.queue_next.is_none() {
            return Ok(());
        }
        let mut requests = state.requests.clone();
        let mut requests_next = state.requests_next;
        while let Some(after) = requests_next {
            let page = self
                .request(&ListRequests {
                    thread,
                    after: Some(after),
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            requests.extend(page.requests);
            requests_next = page.next;
        }
        let mut queue = state.queue.clone();
        let mut queue_next = state.queue_next;
        while let Some(after) = queue_next {
            let page = self
                .request(&ListQueue {
                    thread,
                    after: Some(after),
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            queue.extend(page.inputs);
            queue_next = page.next;
        }
        state.requests = requests;
        state.requests_next = requests_next;
        state.queue = queue;
        state.queue_next = queue_next;
        Ok(())
    }

    /// Fills the paged parts of a change before it reaches a client. A thread
    /// deleted during the read has no state to publish; every other failure
    /// propagates.
    async fn hydrate(&self, change: Option<Change>) -> Result<Option<Change>> {
        let Some(mut change) = change else {
            return Ok(None);
        };
        let snapshot = matches!(change, Change::ThreadSnapshot { .. });
        let (thread, state) = match &mut change {
            Change::ThreadSnapshot { thread, state } => (*thread, &mut state.state),
            Change::Thread {
                thread,
                change: ThreadChange::State(state),
            } => (*thread, state.as_mut()),
            Change::Thread {
                change:
                    ThreadChange::Upsert(_)
                    | ThreadChange::Reset
                    | ThreadChange::Live(_)
                    | ThreadChange::Cursor,
                ..
            }
            | Change::WorkspaceSnapshot(_)
            | Change::Workspace { .. }
            | Change::ThreadRemoved { .. }
            | Change::Git { .. }
            | Change::Harnesses => return Ok(Some(change)),
        };
        match self.hydrate_thread_state(thread, state).await {
            Ok(()) => Ok(Some(change)),
            Err(crate::Error::Rpc {
                code: ErrorCode::NOT_FOUND,
                ..
            }) if !snapshot => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Use a checkpoint from the last connection before restoring watches.
    pub fn restore_recovery(&mut self, recovery: Recovery) {
        self.core.recovery = recovery;
    }

    async fn execute(&mut self, command: Command) -> Result<Option<Event>> {
        let client = &self.connection.client;
        Ok(match command {
            Command::WatchWorkspace(request) => Some(self.directory(request).await?),
            Command::WatchThread { request, .. } => Some(self.thread(request).await?),
            Command::UnwatchThread(request) => {
                client.request(&request).await?;
                None
            }
            Command::WatchGit { request, .. } => {
                Some(Event::GitSnapshot(client.request(&request).await?))
            }
            Command::UnwatchGit(request) => {
                client.request(&request).await?;
                None
            }
        })
    }

    async fn directory(&mut self, mut request: WatchWorkspace) -> Result<Event> {
        let mut directory = request
            .since
            .and_then(|_| {
                self.core
                    .recovery
                    .workspace
                    .as_ref()
                    .map(|(_, state)| state.clone())
            })
            .unwrap_or_default();
        loop {
            match self.request(&request).await? {
                WatchPage::Reset => {
                    directory = crate::workspace::WorkspaceReplica::default();
                    request.since = None;
                    request.next = false;
                }
                WatchPage::Baseline {
                    cursor,
                    state,
                    more,
                } => {
                    directory.apply_batch(cursor.seq, state);
                    request.next = more;
                    if !more {
                        request.since = Some(cursor);
                    }
                }
                WatchPage::Replay {
                    cursor,
                    changes,
                    more,
                } => {
                    directory.apply_batch(cursor.seq, changes);
                    if !more {
                        let state = directory.snapshot();
                        self.core.recovery.install_directory(cursor, directory);
                        return Ok(Event::WorkspaceSnapshot(Snapshot {
                            stream: request.stream,
                            seq: cursor.seq,
                            state,
                        }));
                    }
                    request.since = Some(cursor);
                }
            }
        }
    }

    async fn thread(&mut self, mut request: Watch) -> Result<Event> {
        use crate::core::ThreadReplay;
        let mut replay = self
            .core
            .recovery
            .thread
            .as_ref()
            .map(|(_, _, state)| ThreadReplay::new(state.clone()));
        loop {
            let (cursor, state) = match self.request(&request).await? {
                WatchPage::Reset => {
                    request.since = None;
                    replay = None;
                    continue;
                }
                WatchPage::Baseline { cursor, state, .. } => (cursor, state),
                WatchPage::Replay {
                    cursor,
                    changes,
                    more,
                } => {
                    let Some(replay) = &mut replay else {
                        return Err(crate::Error::Closed(
                            "the subscription has no baseline".into(),
                        ));
                    };
                    replay.apply(changes);
                    if more {
                        request.since = Some(cursor);
                        continue;
                    }
                    (cursor, replay.finish())
                }
            };
            self.core
                .recovery
                .install_thread(request.thread, cursor, &state.state);
            return Ok(Event::ThreadSnapshot(Box::new(Snapshot {
                stream: request.stream,
                seq: cursor.seq,
                state,
            })));
        }
    }

    async fn apply(&mut self, event: Event) -> Result<Option<Change>> {
        let transition = self.core.apply(event);
        let Some(command) = transition.command else {
            return self.hydrate(transition.change).await;
        };
        let failed = failure_event(&command);
        let recovering = recovering_thread(&command);
        match self.execute(command).await {
            Ok(Some(event)) => {
                let mut next = self.core.apply(event);
                if let Some(followup) = next.command.take()
                    && let Err(error) = self.execute(followup).await
                {
                    if matches!(error, crate::Error::Closed(_)) {
                        self.core.apply(Event::Disconnected);
                        return Err(error);
                    }
                    tracing::debug!(
                        error = &error as &dyn std::error::Error,
                        "releasing replaced watch subscription"
                    );
                }
                self.hydrate(next.change).await
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if matches!(error, crate::Error::Closed(_)) {
                    self.core.apply(Event::Disconnected);
                } else if let Some(thread) = recovering
                    && matches!(
                        &error,
                        crate::Error::Rpc {
                            code: ErrorCode::NOT_FOUND,
                            ..
                        }
                    )
                {
                    // A recovery is not a user selection: the thread may have
                    // been deleted while notifications were being repaired.
                    // Keep the session for the rest of the workspace.
                    return Ok(self.core.apply(Event::ThreadRemoved(thread)).change);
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
            return Err(crate::Error::Closed(
                "the subscription has no baseline".into(),
            ));
        };
        let thread = if let Some(id) = selected {
            match self.watch_thread(id).await {
                Ok(Some(Change::ThreadSnapshot { thread, state })) => Some((thread, state)),
                Err(crate::Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                }) => None,
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(crate::Error::Closed(
                        "the subscription has no baseline".into(),
                    ));
                }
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

    /// Accepts a received update.
    ///
    /// # Errors
    ///
    /// Returns a connection or server error if applying it fails.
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
