//! The connection: JSON-RPC requests out, responses and notifications in, over
//! one WebSocket driven by a background task.

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use viz_protocol::rpc::Response;

use crate::{
    Endpoint, Error, PeerIdentity, Result,
    protocol::{
        ClientInfo, ConfigureThread, CreateProject, DeleteThread, EntryPage, Harness,
        HarnessOptions, HarnessOptionsResult, Hello, HelloParams, LaunchThread, ListEntries,
        ListHarnesses, ListProjects, ListThreads, Method, Notification, PROTOCOL_VERSION, Project,
        ProjectList, RemoveProject, RemoveQueuedInput, RunId, SearchFiles, SearchHit,
        SearchThreads, SendInput, StopThread, ThreadId, ThreadList, ThreadSummary, Unwatch,
        UpdateProject, UpdateThread, Watch, limits,
    },
    transport::{self, Pending, RpcReply, Transport},
};

/// Bounded outgoing WebSocket request queue capacity.
const OUTGOING_CAPACITY: usize = 256;
/// Bounded incoming notification queue capacity before triggering a reconnect
/// resync.
const NOTIFICATION_CAPACITY: usize = 1024;

/// A connected client. Cheap to clone; calls may run concurrently.
#[derive(Debug, Clone)]
pub struct Client {
    transport: Transport<RpcReply>,
}

/// A fresh connection: the client, its notifications, and the server's `hello`
/// answer.
#[derive(Debug)]
pub struct Connection {
    /// Handle for calls.
    pub client: Client,
    /// Notifications pushed by the server. Ends when the connection closes.
    pub notifications: mpsc::Receiver<Notification>,
    /// The `hello` result.
    pub hello: Hello,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<Connection>();
};

impl Client {
    /// Connects and says `hello`. The connection's I/O runs on a task spawned
    /// onto the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the server is unreachable, rejects the client, or
    /// speaks another protocol version.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime.
    pub async fn connect(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<Connection> {
        Self::connect_with_peer(endpoint, info, environment, None).await
    }

    /// Connects a persistent control channel scoped to peer requests.
    ///
    /// # Errors
    ///
    /// As [`Self::connect`].
    pub async fn connect_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        peer: PeerIdentity<'_>,
    ) -> Result<Self> {
        Self::connect_with_peer(
            endpoint,
            info,
            Some(peer.destination.to_owned()),
            Some(peer),
        )
        .await
        .map(|connection| connection.client)
    }

    async fn connect_with_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
        peer: Option<PeerIdentity<'_>>,
    ) -> Result<Connection> {
        let (notify_tx, notifications) = mpsc::channel(NOTIFICATION_CAPACITY);
        let notify_tx = peer.is_none().then_some(notify_tx);
        let (transport, hello) = Transport::connect(
            endpoint,
            HelloParams {
                protocol: PROTOCOL_VERSION,
                client: info,
                environment,
                channel: viz_protocol::ConnectionChannel::Control,
            },
            peer,
            limits::MAX_WS_FRAME,
            OUTGOING_CAPACITY,
            move |message, pending| dispatch(message, pending, notify_tx.as_ref()),
        )
        .await?;
        let client = Self { transport };
        tracing::debug!(%endpoint, environment = %hello.environment, "connected to viz server");
        Ok(Connection {
            client,
            notifications,
            hello,
        })
    }

    /// Whether this connection has disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    /// Closes this WebSocket and fails calls that are still pending.
    pub fn close(&self) {
        self.transport.close();
    }

    /// Lists every thread, titled by the server.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn list_threads(&self) -> Result<Vec<ThreadSummary>> {
        Ok(self.list_threads_snapshot().await?.threads)
    }

    /// Lists every thread along with the workspace revision snapshot.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn list_threads_snapshot(&self) -> Result<ThreadList> {
        self.request(&ListThreads::default()).await
    }

    /// Launches a thread.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn launch_thread(&self, params: &LaunchThread) -> Result<ThreadId> {
        Ok(self.request(params).await?.thread)
    }

    /// Changes a thread's title or project.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn update_thread(&self, params: &UpdateThread) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Sets a thread's configuration.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn configure_thread(&self, params: &ConfigureThread) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Stops a thread's active turn.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn stop_thread(&self, thread: ThreadId) -> Result<()> {
        self.request(&StopThread { thread, run: None })
            .await
            .map(drop)
    }

    /// Deletes a thread without rewriting or deleting other threads.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn delete_thread(&self, params: &DeleteThread) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Lists available project directories.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        Ok(self.list_projects_snapshot().await?.projects)
    }

    /// Lists available project directories along with the workspace revision
    /// snapshot.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn list_projects_snapshot(&self) -> Result<ProjectList> {
        self.request(&ListProjects {}).await
    }

    /// Adds a project directory.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn create_project(&self, params: &CreateProject) -> Result<Project> {
        Ok(self.request(params).await?.project)
    }

    /// Browse the server’s directories and complete a typed path.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn browse_folders(
        &self,
        args: &viz_protocol::BrowseFolders,
    ) -> Result<viz_protocol::FolderEntries> {
        self.request(args).await
    }

    /// Create a directory on the server.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn create_folder(
        &self,
        args: &viz_protocol::CreateFolder,
    ) -> Result<viz_protocol::FolderCreated> {
        self.request(args).await
    }

    /// Initialize Git in a server directory.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn init_repository(
        &self,
        args: &viz_protocol::InitRepository,
    ) -> Result<viz_protocol::FolderCreated> {
        self.request(args).await
    }

    /// Start cloning and return a progress handle.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn start_clone(
        &self,
        args: &viz_protocol::StartClone,
    ) -> Result<viz_protocol::CloneStatus> {
        self.request(args).await
    }

    /// Read clone progress or its terminal result.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn clone_status(
        &self,
        args: &viz_protocol::ReadClone,
    ) -> Result<viz_protocol::CloneStatus> {
        self.request(args).await
    }

    /// Request cancellation of an in-progress clone.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn cancel_clone(
        &self,
        args: &viz_protocol::CancelClone,
    ) -> Result<viz_protocol::CloneStatus> {
        self.request(args).await
    }

    /// List or search repositories the authenticated GitHub viewer owns.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn github_repositories(
        &self,
        args: &viz_protocol::GitHubRepositories,
    ) -> Result<viz_protocol::GitHubRepositoryList> {
        self.request(args).await
    }

    /// File a projectless thread and its scratch directory under a new project.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn promote_thread(
        &self,
        args: &viz_protocol::PromoteThread,
    ) -> Result<viz_protocol::PromotedThread> {
        self.request(args).await
    }

    /// Updates a project's name and preferences.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn update_project(&self, params: &UpdateProject) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Removes a project.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn remove_project(&self, params: &RemoveProject) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Lists configured ACP runners.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn list_harnesses(&self) -> Result<Vec<Harness>> {
        Ok(self.request(&ListHarnesses {}).await?.harnesses)
    }

    /// Fetches the available settings for a model without creating a
    /// thread.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn harness_options(&self, params: &HarnessOptions) -> Result<HarnessOptionsResult> {
        self.request(params).await
    }

    /// Finds files in the thread's working directory.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn search_files(
        &self,
        params: &SearchFiles,
    ) -> Result<Vec<viz_protocol::FileSearchMatch>> {
        Ok(self.request(params).await?.files)
    }

    /// Searches transcript text across threads.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn search_threads(&self, params: &SearchThreads) -> Result<Vec<SearchHit>> {
        Ok(self.request(params).await?.hits)
    }

    /// Reads a page of earlier transcript entries.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn list_entries(&self, params: &ListEntries) -> Result<EntryPage> {
        self.request(params).await
    }

    /// Removes an input that has not yet been dispatched.
    ///
    /// # Errors
    /// See [`Client::send`].
    pub async fn remove_queued_input(&self, params: &RemoveQueuedInput) -> Result<()> {
        self.request(params).await.map(drop)
    }

    /// Sends an input and returns its run ID.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] for a server error, [`Error::Encode`] or
    /// [`Error::Decode`] for a request or response that isn't valid protocol,
    /// or [`Error::Closed`].
    pub async fn send(&self, send: &SendInput) -> Result<RunId> {
        Ok(self.request(send).await?.run)
    }

    /// Starts receiving [`Notification::ThreadView`] for
    /// `thread`, beginning with its full view.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn watch(&self, thread: ThreadId) -> Result<()> {
        self.request(&Watch { thread }).await.map(drop)
    }

    /// Stops watching `thread`.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn unwatch(&self, thread: ThreadId) -> Result<()> {
        self.request(&Unwatch { thread }).await.map(drop)
    }

    /// Calls the method `params` belong to and decodes its result.
    ///
    /// # Errors
    ///
    /// See [`Client::send`].
    pub async fn request<M: Method>(&self, params: &M) -> Result<M::Response> {
        let method = M::NAME;
        let id = self.transport.next_id();
        let reply = self
            .transport
            .call(id, transport::request(id, params)?)
            .await?
            .map_err(|source| Error::Decode { method, source })?
            .map_err(|error| transport::rpc_error(method, error))?;
        serde_json::from_value(reply).map_err(|source| Error::Decode { method, source })
    }
}

/// Routes each parsed frame to its call or the bounded notification queue.
fn dispatch(
    message: Message,
    pending: &Pending<u64, RpcReply>,
    notifications: Option<&mpsc::Sender<Notification>>,
) -> bool {
    let Message::Text(text) = message else {
        return true;
    };
    let value: Value = match serde_json::from_str(text.as_str()) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "server sent invalid JSON");
            return true;
        }
    };
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        let reply = serde_json::from_value::<Response<'_, Value>>(value)
            .map(|reply| reply.payload.into_result());
        pending.resolve(&id, reply);
    } else if let Some(notifications) = notifications
        && value.get("method").is_some()
    {
        match serde_json::from_value(value) {
            Ok(notification) => {
                if let Err(mpsc::error::TrySendError::Full(_)) =
                    notifications.try_send(notification)
                {
                    tracing::warn!("client notification queue overflowed; closing to resync");
                    return false;
                }
            }
            Err(error) => tracing::debug!(%error, "ignoring unknown notification"),
        }
    }
    true
}
