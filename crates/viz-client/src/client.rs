//! Per-environment connection task and [`WorkspaceClient`] handle.

use std::{sync::Arc, time::Duration};

use backon::ExponentialBuilder;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AttachmentInput, DirectMethod, ErrorCode, Event, FileEntry, Hello, Method, NoticeLevel,
    SendOutcome, SubscriptionUsage, ThreadEvent, ThreadId, TurnId, methods,
};
use viz_rpc::{Client, Endpoint};

use crate::{
    completion::{MentionItem, MentionSources, rank_mentions},
    draft::{Drafts, DraftsError},
    error::{Error, Result},
    link::{Link, LinkEvent, run_connector},
    workspace::{ThreadSync, ThreadView, Workspace, older_cursor},
};

const NOTICE_CAPACITY: usize = 64;
const DEFAULT_PAGE_SIZE: u32 = 100;

/// Out-of-band server notice forwarded to interested frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub message: String,
}

/// Outcome of [`WorkspaceClient::send_draft`] once the server accepted the
/// prompt.
#[derive(Debug)]
pub struct SentDraft {
    pub outcome: SendOutcome,
    pub clear_error: Option<DraftsError>,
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

/// Cloneable handle to one environment's connection task.
#[derive(Debug, Clone)]
pub struct WorkspaceClient {
    inner: Arc<Handle>,
}

#[derive(Debug)]
struct Handle {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<Arc<ClientState>>,
    live: watch::Receiver<Option<Client>>,
    notices: broadcast::Sender<Notice>,
    cancel: CancellationToken,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

type Reply<T> = oneshot::Sender<Result<T>>;

enum Command {
    OpenThread(ThreadId, Reply<()>),
    CloseThread(ThreadId, Reply<()>),
    LoadOlder(ThreadId, Reply<bool>),
    Send(PromptSubmission, Reply<SendOutcome>),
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
        tokio::spawn(run_connector(
            endpoint,
            options.reconnect.without_max_times(),
            cancel.clone(),
            link_tx,
        ));
        let task = ConnectionTask {
            commands: command_rx,
            links: link_rx,
            state_tx,
            live_tx,
            notices: notice_tx.clone(),
            cancel: cancel.clone(),
            page_size: options.page_size.max(1),
            workspace: Workspace::default(),
            connection: ConnectionStatus::Connecting,
            server_instance_id: None,
            live: None,
        };
        tokio::spawn(task.run());
        Self {
            inner: Arc::new(Handle {
                commands: command_tx,
                state: state_rx,
                live: live_rx,
                notices: notice_tx,
                cancel,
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
    /// The server also pushes [`Event::SubscriptionsChanged`] to all
    /// connections, which updates [`Workspace::subscriptions`].
    ///
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn refresh_subscriptions(&self) -> Result<Vec<SubscriptionUsage>> {
        self.call(methods::SubscriptionsRefresh).await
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
        let client = { self.inner.live.borrow().clone() }.ok_or(Error::NotConnected)?;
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
        self.send_command(|reply| Command::CloseThread(id, reply))
            .await
    }

    /// Loads the next older page of entries for an open thread. Returns whether
    /// more older entries remain.
    ///
    /// # Errors
    /// Returns [`Error::ThreadNotOpen`] or transport/server errors.
    pub async fn load_older(&self, id: ThreadId) -> Result<bool> {
        self.send_command(|reply| Command::LoadOlder(id, reply))
            .await
    }

    /// Sends a prompt submission and updates the thread's live view from the
    /// reply. Retrying the same [`PromptSubmission`] never duplicates the turn.
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn send(&self, submission: PromptSubmission) -> Result<SendOutcome> {
        self.send_command(|reply| Command::Send(submission, reply))
            .await
    }

    /// Sends a submission of captured draft text (see [`Self::send`]); clears
    /// the matching draft file only after `thread.send` succeeds and only if
    /// the file still equals the submitted text.
    /// Clear failures are reported separately from send failures, so an
    /// accepted prompt is never retried as if it failed.
    ///
    /// # Errors
    /// Returns the send error when the prompt is not accepted; the draft
    /// remains on disk.
    pub async fn send_draft(
        &self,
        drafts: &Drafts,
        submission: PromptSubmission,
    ) -> Result<SentDraft> {
        let (id, submitted) = (submission.thread_id.clone(), submission.text.clone());
        let outcome = self.send(submission).await?;
        let clear_error = drafts.clear_if_matches(&id, &submitted).await.err();
        Ok(SentDraft {
            outcome,
            clear_error,
        })
    }

    /// Stops the running turn in a thread.
    /// # Errors
    /// Returns transport, server, or connection-state errors.
    pub async fn stop(&self, id: ThreadId) -> Result<()> {
        self.call(methods::ThreadStop { id }).await
    }

    /// Ranked unified `@` completions for `query`. Threads, bots, and models
    /// come from the current workspace snapshot; files are listed under `root`
    /// with `file.browse`. Server-side browse errors (such as a missing
    /// directory) simply contribute no file matches.
    ///
    /// # Errors
    /// Returns [`Error::NotConnected`] or transport errors.
    pub async fn complete_mention(
        &self,
        root: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MentionItem>> {
        let state = self.snapshot();
        let files = match root.filter(|root| !root.is_empty()) {
            Some(root) => self.browse_files(root, query).await?,
            None => Vec::new(),
        };
        let workspace = &state.workspace;
        let sources = MentionSources {
            files: &files,
            threads: workspace.threads(),
            bots: workspace.bots(),
            harnesses: workspace.harnesses(),
        };
        Ok(rank_mentions(query, &sources, limit))
    }

    async fn browse_files(&self, root: &str, query: &str) -> Result<Vec<FileEntry>> {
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

#[derive(Debug)]
struct Live {
    client: Client,
    events: broadcast::Receiver<Event>,
}

enum Wake {
    Cancelled,
    Link(Option<LinkEvent>),
    Command(Option<Command>),
    Event(std::result::Result<Event, broadcast::error::RecvError>),
}

struct ConnectionTask {
    commands: mpsc::UnboundedReceiver<Command>,
    links: mpsc::UnboundedReceiver<LinkEvent>,
    state_tx: watch::Sender<Arc<ClientState>>,
    live_tx: watch::Sender<Option<Client>>,
    notices: broadcast::Sender<Notice>,
    cancel: CancellationToken,
    page_size: u32,
    workspace: Workspace,
    connection: ConnectionStatus,
    /// Instance id of the daemon last connected to, kept across reconnects
    /// so a changed id reveals a daemon restart.
    server_instance_id: Option<String>,
    live: Option<Live>,
}

impl ConnectionTask {
    async fn run(mut self) {
        while !self.cancel.is_cancelled() {
            let wake = tokio::select! {
                () = self.cancel.cancelled() => Wake::Cancelled,
                link = self.links.recv() => Wake::Link(link),
                command = self.commands.recv() => Wake::Command(command),
                event = next_event(&mut self.live) => Wake::Event(event),
            };
            match wake {
                Wake::Cancelled | Wake::Link(None) | Wake::Command(None) => break,
                Wake::Link(Some(link)) => self.handle_link(link).await,
                Wake::Command(Some(command)) => self.handle_command(command).await,
                Wake::Event(event) => self.handle_event(event).await,
            }
        }
        self.drop_live();
    }

    fn publish(&self) {
        let state = Arc::new(ClientState {
            connection: self.connection.clone(),
            workspace: self.workspace.clone(),
        });
        let _previous = self.state_tx.send_replace(state);
    }

    fn drop_live(&mut self) {
        if let Some(live) = self.live.take() {
            live.client.close();
        }
        let _previous = self.live_tx.send_replace(None);
        self.workspace.clear_overlays();
    }

    fn reconnecting(&mut self, error: String, retry_in: Option<Duration>) {
        self.drop_live();
        self.connection = ConnectionStatus::Reconnecting { error, retry_in };
        self.publish();
    }

    async fn handle_link(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Retrying { error, retry_in } => self.reconnecting(error, Some(retry_in)),
            LinkEvent::Disconnected { reason } => self.reconnecting(reason, None),
            LinkEvent::Connected(link) => {
                if let Err(error) = self.install_connected(link).await {
                    tracing::debug!(%error, "installing connection failed");
                    self.reconnecting(error.to_string(), None);
                }
            }
        }
    }

    async fn install_connected(&mut self, link: Link) -> Result<()> {
        let Link {
            client,
            events,
            snapshot,
        } = link;
        let hello = client.hello().clone();
        let previous = self
            .server_instance_id
            .replace(hello.server_instance_id.clone());
        if previous.is_some_and(|previous| previous != hello.server_instance_id) {
            tracing::info!(environment = %hello.environment, "daemon restarted");
        }
        self.drop_live();
        self.live = Some(Live { client, events });
        self.workspace.replace_snapshot(snapshot);
        let ids = self.workspace.loaded_thread_ids();
        for id in ids {
            match self.subscribe_view(&id).await {
                Ok(view) => self.workspace.insert_thread(id, view),
                Err(error) => {
                    self.workspace.unload_thread(&id);
                    return Err(error);
                }
            }
        }
        if let Some(live) = &self.live {
            let _previous = self.live_tx.send_replace(Some(live.client.clone()));
        }
        self.connection = ConnectionStatus::Connected { hello };
        self.publish();
        Ok(())
    }

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::OpenThread(id, reply) => {
                let result = self.open_thread(id).await;
                let _sent = reply.send(result);
            }
            Command::CloseThread(id, reply) => {
                let result = self.close_thread(&id).await;
                let _sent = reply.send(result);
            }
            Command::LoadOlder(id, reply) => {
                let result = self.load_older(&id).await;
                let _sent = reply.send(result);
            }
            Command::Send(submission, reply) => {
                let result = self.send(submission).await;
                let _sent = reply.send(result);
            }
        }
    }

    async fn live_call<M: Method>(&self, params: M) -> Result<M::Output> {
        let Some(live) = &self.live else {
            return Err(Error::NotConnected);
        };
        Ok(live.client.call(params).await?)
    }

    async fn open_thread(&mut self, id: ThreadId) -> Result<()> {
        if self.live.is_none() {
            return Err(Error::NotConnected);
        }
        if self.workspace.thread(&id).is_some() {
            return Ok(());
        }
        match self.subscribe_view(&id).await {
            Ok(view) => {
                self.workspace.insert_thread(id, view);
                self.publish();
                Ok(())
            }
            Err(error) => {
                self.workspace.unload_thread(&id);
                self.publish();
                Err(error)
            }
        }
    }

    async fn close_thread(&mut self, id: &ThreadId) -> Result<()> {
        self.workspace.unload_thread(id);
        if self.live.is_some() {
            let request = methods::ThreadUnsubscribe { id: id.clone() };
            match self.live_call(request).await {
                Ok(()) => self.drain_buffered_events().await,
                Err(error) => {
                    tracing::debug!(%error, %id, "unsubscribing closed thread");
                }
            }
        }
        self.publish();
        Ok(())
    }

    async fn drain_buffered_events(&mut self) {
        loop {
            let next = match &mut self.live {
                Some(live) => live.events.try_recv(),
                None => return,
            };
            match next {
                Ok(event) => self.apply_event(event).await,
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return,
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "client event stream lagged; reconnecting");
                    self.reconnecting("event stream lagged".into(), None);
                    return;
                }
            }
        }
    }

    async fn load_older(&mut self, id: &ThreadId) -> Result<bool> {
        if self.live.is_none() {
            return Err(Error::NotConnected);
        }
        let cursor = {
            let Some(view) = self.workspace.thread(id) else {
                return Err(Error::ThreadNotOpen(id.clone()));
            };
            if !view.has_more_older() {
                return Ok(false);
            }
            let Some(cursor) = older_cursor(view.entries()) else {
                return Ok(false);
            };
            cursor
        };
        let page = self
            .live_call(methods::ThreadEntries {
                id: id.clone(),
                cursor,
                limit: Some(self.page_size),
            })
            .await?;
        let has_more = page.has_more;
        self.workspace.prepend_page(id, page);
        self.publish();
        Ok(has_more)
    }

    async fn send(&mut self, submission: PromptSubmission) -> Result<SendOutcome> {
        let request = methods::ThreadSend {
            id: submission.thread_id,
            text: submission.text,
            attachments: submission.attachments,
            turn_id: Some(submission.turn_id),
        };
        let outcome = self.live_call(request).await?;
        if let SendOutcome::Started(turn) = &outcome
            && self.workspace.apply_turn(turn)
        {
            self.publish();
        }
        Ok(outcome)
    }

    async fn subscribe_view(&self, id: &ThreadId) -> Result<ThreadView> {
        let baseline = self
            .live_call(methods::ThreadSubscribe { id: id.clone() })
            .await?;
        Ok(ThreadView::from_baseline(baseline))
    }

    /// Replaces one thread's view with a fresh subscription baseline after
    /// its event stream skipped revisions; other threads are untouched.
    async fn resubscribe(&mut self, id: ThreadId) {
        match self.subscribe_view(&id).await {
            Ok(view) => self.workspace.insert_thread(id, view),
            Err(error) => {
                tracing::debug!(%error, %id, "resubscribing thread failed");
                self.workspace.unload_thread(&id);
            }
        }
        self.publish();
    }

    async fn handle_event(
        &mut self,
        event: std::result::Result<Event, broadcast::error::RecvError>,
    ) {
        match event {
            Ok(event) => self.apply_event(event).await,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "client event stream lagged; reconnecting");
                self.reconnecting("event stream lagged".into(), None);
            }
            Err(broadcast::error::RecvError::Closed) => {
                self.reconnecting("connection closed".into(), None);
            }
        }
    }

    async fn apply_event(&mut self, event: Event) {
        match event {
            Event::ThreadSummaryUpserted(summary) => self.workspace.upsert_summary(summary),
            Event::ThreadRemoved { id } => self.workspace.remove_thread(&id),
            Event::HarnessesChanged { harnesses } => self.workspace.apply_harnesses(harnesses),
            Event::SubscriptionsChanged { subscriptions } => {
                self.workspace.apply_subscriptions(subscriptions);
            }
            Event::WorkspaceInvalidated => return self.refresh_workspace().await,
            Event::Thread {
                subscription_id,
                revision,
                thread_id,
                change,
            } => {
                let notice = if let ThreadEvent::Notice { level, message } = &change {
                    Some(Notice {
                        level: *level,
                        message: message.clone(),
                    })
                } else {
                    None
                };
                match self.workspace.apply_thread_event(
                    &thread_id,
                    &subscription_id,
                    revision,
                    change,
                ) {
                    ThreadSync::Applied => {
                        if let Some(notice) = notice {
                            let _sent = self.notices.send(notice);
                        }
                    }
                    ThreadSync::Ignored => return,
                    ThreadSync::Gap => return self.resubscribe(thread_id).await,
                }
            }
        }
        self.publish();
    }

    /// Fallback after lost workspace events: refetch the snapshot and the
    /// open threads' details. A failed refetch reconnects, which reinstalls
    /// everything, rather than staying connected with partial state.
    async fn refresh_workspace(&mut self) {
        if let Err(error) = self.refetch_workspace().await {
            tracing::debug!(%error, "refreshing invalidated workspace failed");
            self.reconnecting(format!("refreshing workspace: {error}"), None);
            return;
        }
        self.publish();
    }

    async fn refetch_workspace(&mut self) -> Result<()> {
        let snapshot = self.live_call(methods::WorkspaceSnapshot).await?;
        self.workspace.replace_snapshot(snapshot);
        for id in self.workspace.loaded_thread_ids() {
            match self.live_call(methods::ThreadGet { id: id.clone() }).await {
                Ok(detail) => self.workspace.update_detail(&id, detail),
                Err(error) if is_not_found(&error) => self.workspace.unload_thread(&id),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn is_not_found(error: &Error) -> bool {
    matches!(
        error,
        Error::Rpc(viz_rpc::Error::Rpc(rpc)) if rpc.code == ErrorCode::NotFound
    )
}

async fn next_event(
    live: &mut Option<Live>,
) -> std::result::Result<Event, broadcast::error::RecvError> {
    match live {
        Some(live) => live.events.recv().await,
        None => std::future::pending().await,
    }
}
