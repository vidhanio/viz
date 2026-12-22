//! Per-environment connection task handle and public state types.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use backon::ExponentialBuilder;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AttachmentInput, DirectMethod, FileEntry, HarnessInfo, Hello, NoticeLevel, SendOutcome,
    SubscriptionUsage, ThreadId, TurnId, methods,
};
use viz_rpc::{Client, Endpoint};

use crate::{
    connection::{Command, ConnectionTask},
    error::{Error, Result},
    link::run_connector,
    workspace::{Workspace, older_cursor},
};

const NOTICE_CAPACITY: usize = 64;
const DEFAULT_PAGE_SIZE: u32 = 100;

/// Nature of an out-of-band client notice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NoticeKind {
    /// A general server or runtime message to surface to the user.
    #[default]
    Message,
    /// A desired thread subscription definitively failed because the thread
    /// no longer exists.
    ThreadMissing,
}

/// Out-of-band notice forwarded to interested frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub message: String,
    pub thread_id: Option<ThreadId>,
    pub kind: NoticeKind,
}

/// One prompt submission to a thread. Create it once per prompt and resend
/// the same value to retry: its `turn_id` makes the daemon return the turn it
/// already created instead of running the prompt twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSubmission {
    pub thread_id: ThreadId,
    pub turn_id: TurnId,
    pub text: String,
    pub attachments: Vec<AttachmentInput>,
}

impl PromptSubmission {
    /// A new submission of `text` without attachments under a fresh turn id.
    #[must_use]
    pub fn new(thread_id: ThreadId, text: impl Into<String>) -> Self {
        Self {
            thread_id,
            turn_id: TurnId::new(),
            text: text.into(),
            attachments: Vec::new(),
        }
    }
}

/// Connection lifecycle of one environment's background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected {
        hello: Hello,
    },
    Reconnecting {
        error: String,
        retry_in: Option<Duration>,
    },
}

/// Latest state published by one environment's connection task.
#[derive(Debug, Clone)]
pub struct ClientState {
    pub connection: ConnectionStatus,
    pub workspace: Workspace,
}

/// The currently live negotiated connection and its connection generation.
#[derive(Debug, Clone)]
pub(crate) struct LiveConnection {
    pub generation: u64,
    pub client: Client,
}

/// Background connection options for [`WorkspaceClient`].
#[derive(Debug, Clone, Copy)]
pub struct ClientOptions {
    pub reconnect: ExponentialBuilder,
    pub page_size: u32,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            reconnect: ExponentialBuilder::default()
                .with_min_delay(Duration::from_millis(500))
                .with_max_delay(Duration::from_secs(30))
                .without_max_times(),
            page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

/// Result handle for newly attempted thread opens after reconciling one
/// environment's desired open set.
#[derive(Debug)]
pub struct OpenSync {
    receivers: oneshot::Receiver<Result<ThreadOpenBatch>>,
}

pub(crate) type ThreadOpenResult = oneshot::Receiver<Result<()>>;
pub(crate) type ThreadOpenBatch = Vec<(ThreadId, ThreadOpenResult)>;

impl OpenSync {
    /// Waits for every newly attempted open to settle and returns failures.
    ///
    /// # Errors
    /// Returns [`Error::NotConnected`] if the connection task stops.
    pub async fn wait(self) -> Result<Vec<(ThreadId, Error)>> {
        let receivers = self
            .receivers
            .await
            .map_err(|_closed| Error::NotConnected)??;
        let mut failures = Vec::new();
        for (id, receiver) in receivers {
            match receiver.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push((id, error)),
                Err(_closed) => failures.push((id, Error::NotConnected)),
            }
        }
        Ok(failures)
    }
}

/// Cloneable handle to one environment's connection task.
#[derive(Debug, Clone)]
pub struct WorkspaceClient {
    inner: Arc<Handle>,
}

#[derive(Debug)]
struct Handle {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<Arc<ClientState>>,
    live: watch::Receiver<Option<LiveConnection>>,
    notices: broadcast::Sender<Notice>,
    cancel: CancellationToken,
    reconnect: watch::Sender<u64>,
    page_size: u32,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl WorkspaceClient {
    /// Starts a background connection task for `endpoint`. Returns immediately;
    /// observe [`Self::state`] for connection progress. Must be called from
    /// within a Tokio runtime.
    #[must_use]
    pub fn connect(endpoint: Endpoint, options: ClientOptions) -> Self {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (link_tx, link_rx) = mpsc::unbounded_channel();
        let initial = Arc::new(ClientState {
            connection: ConnectionStatus::Connecting,
            workspace: Workspace::default(),
        });
        let (state_tx, state_rx) = watch::channel(initial);
        let (live_tx, live_rx) = watch::channel(None);
        let (notice_tx, _) = broadcast::channel(NOTICE_CAPACITY);
        let cancel = CancellationToken::new();
        let (reconnect_tx, reconnect_rx) = watch::channel(0_u64);
        let page_size = options.page_size.max(1);
        tokio::spawn(run_connector(
            endpoint,
            options.reconnect.without_max_times(),
            cancel.clone(),
            link_tx,
            reconnect_rx,
        ));
        let task = ConnectionTask::new(
            command_rx,
            link_rx,
            state_tx,
            live_tx,
            notice_tx.clone(),
            cancel.clone(),
        );
        tokio::spawn(task.run());
        Self {
            inner: Arc::new(Handle {
                commands: command_tx,
                state: state_rx,
                live: live_rx,
                notices: notice_tx,
                cancel,
                reconnect: reconnect_tx,
                page_size,
            }),
        }
    }

    #[must_use]
    pub fn state(&self) -> watch::Receiver<Arc<ClientState>> {
        self.inner.state.clone()
    }

    #[must_use]
    pub fn snapshot(&self) -> Arc<ClientState> {
        self.inner.state.borrow().clone()
    }

    #[must_use]
    pub fn subscribe_notices(&self) -> broadcast::Receiver<Notice> {
        self.inner.notices.subscribe()
    }

    pub fn close(&self) {
        self.inner.cancel.cancel();
    }

    /// Forces the connector to drop any live connection and redial now.
    pub fn reconnect(&self) {
        self.inner
            .reconnect
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Waits until the first connection has installed its workspace snapshot.
    /// # Errors
    /// Returns [`Error::NotConnected`] if the task stops before connecting.
    pub async fn wait_connected(&self) -> Result<Hello> {
        let mut state = self.state();
        loop {
            let hello = {
                let current = state.borrow();
                match &current.connection {
                    ConnectionStatus::Connected { hello } => Some(hello.clone()),
                    ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => None,
                }
            };
            if let Some(hello) = hello {
                return Ok(hello);
            }
            state
                .changed()
                .await
                .map_err(|_closed| Error::NotConnected)?;
        }
    }

    /// Forces a fresh subscription usage probe and returns the updated list.
    /// The server also pushes `Event::SubscriptionsChanged` to all
    /// connections, which updates [`Workspace::subscriptions`].
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn refresh_subscriptions(&self) -> Result<Vec<SubscriptionUsage>> {
        self.call(methods::SubscriptionsRefresh).await
    }

    /// Re-probes the harness catalog and returns the refreshed list.
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn refresh_harnesses(&self) -> Result<Vec<HarnessInfo>> {
        self.call(methods::HarnessesRefresh).await
    }

    /// Learns which thinking levels `model` offers on `harness`. The server
    /// also pushes the updated catalog to every connection.
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn discover_thinking(
        &self,
        harness: String,
        model: String,
    ) -> Result<Vec<HarnessInfo>> {
        self.call(methods::HarnessesThinking { harness, model })
            .await
    }

    /// Sends one typed RPC directly over a cloned live connection. Fails fast
    /// with [`Error::NotConnected`] while disconnected. Plain RPCs run
    /// concurrently with the state task and streaming events. Only
    /// [`DirectMethod`]s are allowed: the handshake and thread subscriptions
    /// belong to the connection task (see [`Self::open_thread`]).
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn call<M: DirectMethod>(&self, params: M) -> Result<M::Output> {
        let client = self.live_client().ok_or(Error::NotConnected)?;
        Ok(client.call(params).await?)
    }

    /// Opens or reopens a thread: subscribes and installs the returned detail
    /// and latest entries page.
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn open_thread(&self, id: ThreadId) -> Result<()> {
        self.send_command(|reply| Command::OpenThread(id, reply))
            .await
    }

    /// Closes a thread's live view and unsubscribes from its events.
    /// # Errors
    /// Returns [`Error::NotConnected`] if the connection task has stopped.
    pub async fn close_thread(&self, id: ThreadId) -> Result<()> {
        self.send_command(|reply| Command::CloseThread { id, reply })
            .await
    }

    /// Reconciles this environment's desired open thread set and returns a
    /// handle awaiting any newly attempted opens. Call synchronously to keep
    /// mailbox ordering aligned with tab intent order.
    ///
    /// # Errors
    /// Returns [`Error::NotConnected`] if the connection task has stopped.
    pub fn sync_open_threads(&self, desired: BTreeSet<ThreadId>) -> Result<OpenSync> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(Command::SyncOpenThreads {
                desired,
                reply: reply_tx,
            })
            .map_err(|_closed| Error::NotConnected)?;
        Ok(OpenSync {
            receivers: reply_rx,
        })
    }

    /// Loads the next older page of entries for an open thread. Returns whether
    /// more older entries remain.
    ///
    /// # Errors
    /// Returns [`Error::ThreadNotOpen`] or transport/server errors.
    pub async fn load_older(&self, id: ThreadId) -> Result<bool> {
        let live = self.live_connection().ok_or(Error::NotConnected)?;
        let (subscription_id, cursor) = {
            let state = self.snapshot();
            let Some(view) = state.workspace.thread(&id) else {
                return Err(Error::ThreadNotOpen(id.clone()));
            };
            if !view.has_more_older() {
                return Ok(false);
            }
            let Some(cursor) = older_cursor(view.entries()) else {
                return Ok(false);
            };
            (view.subscription_id().clone(), cursor)
        };
        let page = live
            .client
            .call(methods::ThreadEntries {
                id: id.clone(),
                cursor,
                limit: Some(self.inner.page_size),
            })
            .await?;
        self.send_command(|reply| Command::PrependPage {
            id,
            subscription_id,
            cursor,
            page,
            reply,
        })
        .await
    }

    /// Sends a prompt submission and updates the thread's live view from the
    /// reply. Retrying the same [`PromptSubmission`] never duplicates the turn.
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn send(&self, submission: PromptSubmission) -> Result<SendOutcome> {
        let live = self.live_connection().ok_or(Error::NotConnected)?;
        let thread_id = submission.thread_id.clone();
        let subscription_id = self
            .snapshot()
            .workspace
            .thread(&thread_id)
            .map(|view| view.subscription_id().clone());
        let request = methods::ThreadSend {
            id: submission.thread_id,
            text: submission.text,
            attachments: submission.attachments,
            turn_id: Some(submission.turn_id),
        };
        let outcome = live.client.call(request).await?;
        let turn = match &outcome {
            SendOutcome::Started(turn) => Some(turn.clone()),
            SendOutcome::Steering { .. } => None,
        };
        let _applied = self
            .send_command(|reply| Command::ApplySend {
                generation: live.generation,
                thread_id,
                subscription_id,
                turn,
                reply,
            })
            .await;
        Ok(outcome)
    }

    /// Stops the running turn in a thread.
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn stop(&self, id: ThreadId) -> Result<()> {
        self.call(methods::ThreadStop { id }).await
    }

    fn live_client(&self) -> Option<Client> {
        self.live_connection().map(|live| live.client)
    }

    fn live_connection(&self) -> Option<LiveConnection> {
        self.inner.live.borrow().clone()
    }

    /// Lists files under `root` matching the directory prefix of `query`.
    /// Server-side browse errors (such as a missing directory) contribute an
    /// empty list.
    ///
    /// # Errors
    /// Returns [`Error::NotConnected`] or transport errors.
    pub async fn browse_files(&self, root: &str, query: &str) -> Result<Vec<FileEntry>> {
        let path = query
            .rsplit_once('/')
            .and_then(|(directory, _)| (!directory.is_empty()).then(|| directory.to_owned()));
        let request = methods::FileBrowse {
            root: root.to_owned(),
            path,
        };
        match self.call(request).await {
            Ok(entries) => Ok(entries),
            Err(Error::Rpc(viz_rpc::Error::Rpc(_))) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    async fn send_command<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner
            .commands
            .send(command(reply_tx))
            .map_err(|_closed| Error::NotConnected)?;
        reply_rx.await.map_err(|_closed| Error::NotConnected)?
    }
}
