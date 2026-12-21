//! Per-connection event task: owns the workspace mirror and applies link,
//! push-event, and RPC-driven state changes serially.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    EntryPage, ErrorCode, Event, Method, NoticeLevel, SubscriptionId, ThreadBaseline, ThreadEvent,
    ThreadId, TurnSummary, methods,
};
use viz_rpc::Client;

use crate::{
    client::{ClientState, ConnectionStatus, Notice},
    error::{Error, Result},
    link::{Link, LinkEvent},
    workspace::{ThreadSync, ThreadView, Workspace},
};

pub type Reply<T> = oneshot::Sender<Result<T>>;

pub enum Command {
    OpenThread(ThreadId, Reply<()>),
    CloseThread {
        id: ThreadId,
        reply: Reply<()>,
    },
    ApplySend {
        turn: Option<TurnSummary>,
        reply: Reply<()>,
    },
    PrependPage {
        id: ThreadId,
        page: EntryPage,
        reply: Reply<()>,
    },
}

#[derive(Debug)]
struct Live {
    client: Client,
    events: broadcast::Receiver<Event>,
}

struct BufferedThreadEvent {
    subscription: SubscriptionId,
    revision: u64,
    change: ThreadEvent,
}

struct PendingSubscribe {
    generation: u64,
    waiters: Vec<Reply<()>>,
    buffer: Vec<BufferedThreadEvent>,
    notify_failure: bool,
}

enum RpcEvent {
    Subscribed {
        generation: u64,
        id: ThreadId,
        result: std::result::Result<ThreadBaseline, viz_rpc::Error>,
    },
}

enum Wake {
    Cancelled,
    Link(Option<LinkEvent>),
    Command(Option<Command>),
    Rpc(Option<RpcEvent>),
    Event(std::result::Result<Event, broadcast::error::RecvError>),
}

pub struct ConnectionTask {
    commands: mpsc::UnboundedReceiver<Command>,
    links: mpsc::UnboundedReceiver<LinkEvent>,
    rpc_tx: mpsc::UnboundedSender<RpcEvent>,
    rpc_events: mpsc::UnboundedReceiver<RpcEvent>,
    state_tx: watch::Sender<Arc<ClientState>>,
    live_tx: watch::Sender<Option<Client>>,
    notices: broadcast::Sender<Notice>,
    cancel: CancellationToken,
    workspace: Workspace,
    connection: ConnectionStatus,
    /// Instance id of the daemon last connected to, kept across reconnects
    /// so a changed id reveals a daemon restart.
    server_instance_id: Option<String>,
    live: Option<Live>,
    generation: u64,
    pending: BTreeMap<ThreadId, PendingSubscribe>,
}

impl ConnectionTask {
    #[expect(
        clippy::too_many_arguments,
        reason = "the connection task wires its channels and options together once"
    )]
    pub fn new(
        commands: mpsc::UnboundedReceiver<Command>,
        links: mpsc::UnboundedReceiver<LinkEvent>,
        state_tx: watch::Sender<Arc<ClientState>>,
        live_tx: watch::Sender<Option<Client>>,
        notices: broadcast::Sender<Notice>,
        cancel: CancellationToken,
    ) -> Self {
        let (rpc_tx, rpc_events) = mpsc::unbounded_channel();
        Self {
            commands,
            links,
            rpc_tx,
            rpc_events,
            state_tx,
            live_tx,
            notices,
            cancel,
            workspace: Workspace::default(),
            connection: ConnectionStatus::Connecting,
            server_instance_id: None,
            live: None,
            generation: 0,
            pending: BTreeMap::new(),
        }
    }

    pub(crate) async fn run(mut self) {
        while !self.cancel.is_cancelled() {
            let wake = tokio::select! {
                () = self.cancel.cancelled() => Wake::Cancelled,
                link = self.links.recv() => Wake::Link(link),
                command = self.commands.recv() => Wake::Command(command),
                rpc = self.rpc_events.recv() => Wake::Rpc(rpc),
                event = next_event(&mut self.live) => Wake::Event(event),
            };
            match wake {
                Wake::Link(Some(link)) => self.handle_link(link),
                Wake::Cancelled | Wake::Link(None) | Wake::Command(None) | Wake::Rpc(None) => {
                    break;
                }
                Wake::Command(Some(command)) => self.handle_command(command),
                Wake::Rpc(Some(rpc)) => self.handle_rpc(rpc),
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
        self.generation = self.generation.wrapping_add(1);
        if let Some(live) = self.live.take() {
            live.client.close();
        }
        let _previous = self.live_tx.send_replace(None);
        self.workspace.clear_overlays();
        let pending = std::mem::take(&mut self.pending);
        for subscribe in pending.into_values() {
            for waiter in subscribe.waiters {
                let _sent = waiter.send(Err(Error::NotConnected));
            }
        }
    }

    fn reconnecting(&mut self, error: String, retry_in: Option<Duration>) {
        self.drop_live();
        self.connection = ConnectionStatus::Reconnecting { error, retry_in };
        self.publish();
    }

    fn handle_link(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Retrying { error, retry_in } => self.reconnecting(error, Some(retry_in)),
            LinkEvent::Disconnected { reason } => self.reconnecting(reason, None),
            LinkEvent::Connected(link) => self.install_connected(link),
        }
    }

    fn install_connected(&mut self, link: Link) {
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
        if let Some(live) = &self.live {
            let _previous = self.live_tx.send_replace(Some(live.client.clone()));
        }
        self.connection = ConnectionStatus::Connected { hello };
        self.publish();
        for id in ids {
            self.start_resubscribe(id);
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::OpenThread(id, reply) => self.open_thread(id, reply),
            Command::CloseThread { id, reply } => {
                self.close_thread(&id);
                let _sent = reply.send(Ok(()));
            }
            Command::ApplySend { turn, reply } => {
                if let Some(turn) = turn
                    && self.workspace.apply_turn(&turn)
                {
                    self.publish();
                }
                let _sent = reply.send(Ok(()));
            }
            Command::PrependPage { id, page, reply } => {
                if self.workspace.thread(&id).is_none() {
                    let _sent = reply.send(Err(Error::ThreadNotOpen(id)));
                    return;
                }
                self.workspace.prepend_page(&id, page);
                self.publish();
                let _sent = reply.send(Ok(()));
            }
        }
    }

    fn open_thread(&mut self, id: ThreadId, reply: Reply<()>) {
        if self.live.is_none() {
            let _sent = reply.send(Err(Error::NotConnected));
            return;
        }
        if self.workspace.thread(&id).is_some() {
            let _sent = reply.send(Ok(()));
            return;
        }
        if let Some(pending) = self.pending.get_mut(&id) {
            pending.waiters.push(reply);
            return;
        }
        self.pending.insert(
            id.clone(),
            PendingSubscribe {
                generation: self.generation,
                waiters: vec![reply],
                buffer: Vec::new(),
                notify_failure: false,
            },
        );
        self.spawn_subscribe(id);
    }

    fn close_thread(&mut self, id: &ThreadId) {
        if let Some(pending) = self.pending.remove(id) {
            for waiter in pending.waiters {
                let _sent = waiter.send(Err(Error::ThreadNotOpen(id.clone())));
            }
        }
        self.workspace.unload_thread(id);
        self.publish();
    }

    fn start_resubscribe(&mut self, id: ThreadId) {
        if self.live.is_none() || self.pending.contains_key(&id) {
            return;
        }
        self.pending.insert(
            id.clone(),
            PendingSubscribe {
                generation: self.generation,
                waiters: Vec::new(),
                buffer: Vec::new(),
                notify_failure: true,
            },
        );
        self.spawn_subscribe(id);
    }

    fn spawn_subscribe(&self, id: ThreadId) {
        let Some(live) = &self.live else {
            return;
        };
        let client = live.client.clone();
        let rpc_tx = self.rpc_tx.clone();
        let generation = self.generation;
        tokio::spawn(async move {
            let result = client
                .call(methods::ThreadSubscribe { id: id.clone() })
                .await;
            let _sent = rpc_tx.send(RpcEvent::Subscribed {
                generation,
                id,
                result,
            });
        });
    }

    #[expect(
        clippy::too_many_lines,
        reason = "subscription installation, buffered event replay, and failure notices form one state transition"
    )]
    fn handle_rpc(&mut self, event: RpcEvent) {
        let RpcEvent::Subscribed {
            generation,
            id,
            result,
        } = event;
        let Some(current) = self.pending.get(&id) else {
            return;
        };
        if current.generation != generation {
            return;
        }
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        if generation != self.generation || self.live.is_none() {
            for waiter in pending.waiters {
                let _sent = waiter.send(Err(Error::NotConnected));
            }
            return;
        }
        match result {
            Ok(baseline) => {
                let view = ThreadView::from_baseline(baseline);
                self.workspace.insert_thread(id.clone(), view);
                let mut resubscribe = false;
                for buffered in pending.buffer {
                    if self.apply_thread_change(
                        &id,
                        &buffered.subscription,
                        buffered.revision,
                        buffered.change,
                    ) == ThreadSync::Gap
                    {
                        resubscribe = true;
                    }
                }
                self.publish();
                for waiter in pending.waiters {
                    let _sent = waiter.send(Ok(()));
                }
                if resubscribe {
                    self.start_resubscribe(id);
                }
            }
            Err(error) => {
                self.workspace.unload_thread(&id);
                self.publish();
                let not_found = matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                );
                if pending.notify_failure && !not_found {
                    let _sent = self.notices.send(Notice {
                        level: NoticeLevel::Warning,
                        message: format!("resubscribing thread {id} failed: {error}"),
                        thread_id: Some(id),
                    });
                }
                let mut error = Some(Error::from(error));
                for waiter in pending.waiters {
                    let error = error.take().unwrap_or_else(|| {
                        Error::Rpc(viz_rpc::Error::Closed("subscribe failed".into()))
                    });
                    let _sent = waiter.send(Err(error));
                }
            }
        }
    }

    fn apply_thread_change(
        &mut self,
        thread_id: &ThreadId,
        subscription: &SubscriptionId,
        revision: u64,
        change: ThreadEvent,
    ) -> ThreadSync {
        let notice = if let ThreadEvent::Notice { level, message } = &change {
            Some(Notice {
                level: *level,
                message: message.clone(),
                thread_id: Some(thread_id.clone()),
            })
        } else {
            None
        };
        let outcome = self
            .workspace
            .apply_thread_event(thread_id, subscription, revision, change);
        if outcome == ThreadSync::Applied
            && let Some(notice) = notice
        {
            let _sent = self.notices.send(notice);
        }
        outcome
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
            Event::ThreadRemoved { id } => {
                if let Some(pending) = self.pending.remove(&id) {
                    for waiter in pending.waiters {
                        let _sent = waiter.send(Err(Error::ThreadNotOpen(id.clone())));
                    }
                }
                self.workspace.remove_thread(&id);
            }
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
                if let Some(pending) = self.pending.get_mut(&thread_id) {
                    pending.buffer.push(BufferedThreadEvent {
                        subscription: subscription_id,
                        revision,
                        change,
                    });
                    return;
                }
                match self.apply_thread_change(&thread_id, &subscription_id, revision, change) {
                    ThreadSync::Applied => {}
                    ThreadSync::Ignored => return,
                    ThreadSync::Gap => {
                        self.start_resubscribe(thread_id);
                        return;
                    }
                }
            }
        }
        self.publish();
    }

    async fn live_call<M: Method>(&self, params: M) -> Result<M::Output> {
        let Some(live) = &self.live else {
            return Err(Error::NotConnected);
        };
        Ok(live.client.call(params).await?)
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
