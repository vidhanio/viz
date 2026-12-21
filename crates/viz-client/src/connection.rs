//! Per-connection event task: owns the workspace mirror and applies link,
//! push-event, and RPC-driven state changes serially.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    EntryCursor, EntryPage, ErrorCode, Event, NoticeLevel, SubscriptionId, ThreadBaseline,
    ThreadDetail, ThreadEvent, ThreadId, ThreadSummary, TurnSummary, WorkspaceSnapshot, methods,
};
use viz_rpc::Client;

use crate::{
    client::{ClientState, ConnectionStatus, LiveConnection, Notice},
    error::{Error, Result},
    link::{Link, LinkEvent},
    workspace::{ThreadSync, ThreadView, Workspace},
};

mod subscriptions;

pub type Reply<T> = oneshot::Sender<Result<T>>;

pub enum Command {
    OpenThread(ThreadId, Reply<()>),
    CloseThread {
        id: ThreadId,
        reply: Reply<()>,
    },
    ApplySend {
        generation: u64,
        thread_id: ThreadId,
        subscription_id: Option<SubscriptionId>,
        turn: Option<TurnSummary>,
        reply: Reply<()>,
    },
    PrependPage {
        id: ThreadId,
        subscription_id: SubscriptionId,
        cursor: EntryCursor,
        page: EntryPage,
        reply: Reply<bool>,
    },
}

#[derive(Debug)]
struct Live {
    client: Client,
    events: broadcast::Receiver<Event>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubscribeOrigin {
    Open,
    Recovery,
}

struct BufferedThreadEvent {
    subscription: SubscriptionId,
    revision: u64,
    change: ThreadEvent,
}

struct PendingSubscribe {
    attempt_id: u64,
    generation: u64,
    origin: SubscribeOrigin,
    waiters: Vec<Reply<()>>,
    buffer: Vec<BufferedThreadEvent>,
}

enum WireOp {
    Subscribe {
        attempt_id: u64,
        generation: u64,
    },
    Unsubscribe {
        generation: u64,
        waiters: Vec<Reply<()>>,
    },
}

#[derive(Default)]
struct ThreadSubState {
    wire: Option<WireOp>,
    pending: Option<PendingSubscribe>,
    active: bool,
}

enum RpcEvent {
    Subscribed {
        generation: u64,
        attempt_id: u64,
        id: ThreadId,
        result: std::result::Result<ThreadBaseline, viz_rpc::Error>,
    },
    Unsubscribed {
        generation: u64,
        id: ThreadId,
        result: std::result::Result<(), viz_rpc::Error>,
    },
    WorkspaceSnapshot {
        generation: u64,
        result: std::result::Result<WorkspaceSnapshot, viz_rpc::Error>,
    },
    ThreadDetail {
        generation: u64,
        id: ThreadId,
        subscription_id: SubscriptionId,
        result: Box<std::result::Result<ThreadDetail, viz_rpc::Error>>,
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
    live_tx: watch::Sender<Option<LiveConnection>>,
    notices: broadcast::Sender<Notice>,
    cancel: CancellationToken,
    workspace: Workspace,
    connection: ConnectionStatus,
    /// Instance id of the daemon last connected to, kept across reconnects
    /// so a changed id reveals a daemon restart.
    server_instance_id: Option<String>,
    live: Option<Live>,
    generation: u64,
    next_attempt_id: u64,
    subs: BTreeMap<ThreadId, ThreadSubState>,
    pending_summaries: BTreeMap<ThreadId, ThreadSummary>,
    refreshing_workspace: bool,
    workspace_refresh_dirty: bool,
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
        live_tx: watch::Sender<Option<LiveConnection>>,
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
            next_attempt_id: 0,
            subs: BTreeMap::new(),
            pending_summaries: BTreeMap::new(),
            refreshing_workspace: false,
            workspace_refresh_dirty: false,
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
                Wake::Event(event) => self.handle_event(event),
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

    const fn next_attempt_id(&mut self) -> u64 {
        self.next_attempt_id = self.next_attempt_id.wrapping_add(1);
        self.next_attempt_id
    }

    fn drop_live(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(live) = self.live.take() {
            live.client.close();
        }
        let _previous = self.live_tx.send_replace(None);
        self.workspace.clear_overlays();
        self.refreshing_workspace = false;
        self.workspace_refresh_dirty = false;
        self.pending_summaries.clear();
        let subs = std::mem::take(&mut self.subs);
        for (_, state) in subs {
            if let Some(pending) = state.pending {
                for waiter in pending.waiters {
                    let _sent = waiter.send(Err(Error::NotConnected));
                }
            }
            if let Some(WireOp::Unsubscribe { waiters, .. }) = state.wire {
                for waiter in waiters {
                    let _sent = waiter.send(Ok(()));
                }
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
            let _previous = self.live_tx.send_replace(Some(LiveConnection {
                generation: self.generation,
                client: live.client.clone(),
            }));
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
            Command::CloseThread { id, reply } => self.close_thread(&id, reply),
            Command::ApplySend {
                generation,
                thread_id,
                subscription_id,
                turn,
                reply,
            } => {
                let matches = generation == self.generation
                    && subscription_id.as_ref().is_some_and(|subscription_id| {
                        self.workspace
                            .thread(&thread_id)
                            .is_some_and(|view| view.subscription_id() == subscription_id)
                    });
                if matches
                    && let Some(turn) = turn
                    && self.workspace.apply_turn(&turn)
                {
                    self.publish();
                }
                let _sent = reply.send(Ok(()));
            }
            Command::PrependPage {
                id,
                subscription_id,
                cursor,
                page,
                reply,
            } => self.prepend_page(id, &subscription_id, &cursor, page, reply),
        }
    }

    fn handle_rpc(&mut self, event: RpcEvent) {
        match event {
            RpcEvent::Subscribed {
                generation,
                attempt_id,
                id,
                result,
            } => self.handle_subscribed(generation, attempt_id, id, result),
            RpcEvent::Unsubscribed {
                generation,
                id,
                result,
            } => self.handle_unsubscribed(generation, id, &result),
            RpcEvent::WorkspaceSnapshot { generation, result } => {
                self.handle_workspace_snapshot(generation, result);
            }
            RpcEvent::ThreadDetail {
                generation,
                id,
                subscription_id,
                result,
            } => self.handle_thread_detail(generation, &id, &subscription_id, result),
        }
    }

    fn handle_subscribed(
        &mut self,
        generation: u64,
        attempt_id: u64,
        id: ThreadId,
        result: std::result::Result<ThreadBaseline, viz_rpc::Error>,
    ) {
        let matches = self.subs.get(&id).is_some_and(|state| {
            matches!(
                &state.wire,
                Some(WireOp::Subscribe {
                    attempt_id: current,
                    generation: current_generation,
                }) if *current == attempt_id && *current_generation == generation
            )
        });
        if !matches || generation != self.generation {
            return;
        }
        let (pending, active_before) = {
            let Some(state) = self.subs.get_mut(&id) else {
                return;
            };
            state.wire = None;
            let current = state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.attempt_id == attempt_id);
            let pending = if current { state.pending.take() } else { None };
            (pending, state.active)
        };
        match pending {
            Some(pending) => {
                self.finish_current_subscribe(id, pending, active_before, result);
            }
            None => self.finish_stale_subscribe(id, active_before, result),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "subscription installation and failure handling form one transition"
    )]
    fn finish_current_subscribe(
        &mut self,
        id: ThreadId,
        pending: PendingSubscribe,
        active_before: bool,
        result: std::result::Result<ThreadBaseline, viz_rpc::Error>,
    ) {
        match result {
            Ok(baseline) => {
                let view = ThreadView::from_baseline(baseline);
                self.workspace.insert_thread(id.clone(), view);
                if let Some(summary) = self.pending_summaries.remove(&id) {
                    self.workspace.upsert_summary(summary);
                }
                if let Some(state) = self.subs.get_mut(&id) {
                    state.active = true;
                }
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
                let is_rpc = matches!(error, viz_rpc::Error::Rpc(_));
                let not_found = matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                );
                match pending.origin {
                    SubscribeOrigin::Open => {
                        self.workspace.unload_thread(&id);
                        self.pending_summaries.remove(&id);
                        self.publish();
                        let error = Error::from(error);
                        for waiter in pending.waiters {
                            let _sent = waiter.send(Err(duplicate_error(&error)));
                        }
                        if active_before {
                            self.start_wire_unsubscribe(id, Vec::new());
                        }
                    }
                    SubscribeOrigin::Recovery => {
                        if is_rpc {
                            self.workspace.unload_thread(&id);
                            self.pending_summaries.remove(&id);
                            self.publish();
                            self.note_recovery_failure(&id, &error, not_found);
                        }
                        let error = Error::from(error);
                        for waiter in pending.waiters {
                            let _sent = waiter.send(Err(duplicate_error(&error)));
                        }
                        if is_rpc && active_before {
                            self.start_wire_unsubscribe(id, Vec::new());
                        }
                    }
                }
            }
        }
    }

    fn note_recovery_failure(&self, id: &ThreadId, error: &viz_rpc::Error, not_found: bool) {
        if !not_found {
            let _sent = self.notices.send(Notice {
                level: NoticeLevel::Warning,
                message: format!("resubscribing thread {id} failed: {error}"),
                thread_id: Some(id.clone()),
            });
        }
    }

    fn finish_stale_subscribe(
        &mut self,
        id: ThreadId,
        active_before: bool,
        result: std::result::Result<ThreadBaseline, viz_rpc::Error>,
    ) {
        let has_pending = self
            .subs
            .get(&id)
            .is_some_and(|state| state.pending.is_some());
        match result {
            Ok(_baseline) => {
                if let Some(state) = self.subs.get_mut(&id) {
                    state.active = true;
                }
                self.start_wire_unsubscribe(id, Vec::new());
            }
            Err(error) => {
                let is_rpc = matches!(error, viz_rpc::Error::Rpc(_));
                if active_before && is_rpc {
                    self.start_wire_unsubscribe(id, Vec::new());
                } else if has_pending {
                    self.start_wire_subscribe(id);
                }
            }
        }
    }

    fn handle_unsubscribed(
        &mut self,
        generation: u64,
        id: ThreadId,
        result: &std::result::Result<(), viz_rpc::Error>,
    ) {
        if generation != self.generation {
            return;
        }
        let waiters = {
            let Some(state) = self.subs.get_mut(&id) else {
                return;
            };
            let matches = matches!(
                &state.wire,
                Some(WireOp::Unsubscribe {
                    generation: current,
                    ..
                }) if *current == generation
            );
            if !matches {
                return;
            }
            state.active = false;
            match state.wire.take() {
                Some(WireOp::Unsubscribe { waiters, .. }) => waiters,
                _ => Vec::new(),
            }
        };
        if let Err(error) = result {
            tracing::debug!(%error, %id, "unsubscribing closed thread");
        }
        for waiter in waiters {
            let _sent = waiter.send(Ok(()));
        }
        if self
            .subs
            .get(&id)
            .is_some_and(|state| state.pending.is_some())
        {
            self.start_wire_subscribe(id);
        }
    }

    fn handle_event(&mut self, event: std::result::Result<Event, broadcast::error::RecvError>) {
        match event {
            Ok(event) => self.apply_event(event),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "client event stream lagged; reconnecting");
                self.reconnecting("event stream lagged".into(), None);
            }
            Err(broadcast::error::RecvError::Closed) => {
                self.reconnecting("connection closed".into(), None);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive push-event dispatch reads clearly as one match"
    )]
    fn apply_event(&mut self, event: Event) {
        match event {
            Event::ThreadSummaryUpserted(summary) => {
                let track = self.subs.get(&summary.id).is_some_and(|state| {
                    state.pending.is_some() || matches!(state.wire, Some(WireOp::Subscribe { .. }))
                });
                if track {
                    self.pending_summaries
                        .insert(summary.id.clone(), summary.clone());
                }
                self.workspace.upsert_summary(summary);
            }
            Event::ThreadRemoved { id } => {
                if let Some(pending) = self
                    .subs
                    .get_mut(&id)
                    .and_then(|state| state.pending.take())
                {
                    for waiter in pending.waiters {
                        let _sent = waiter.send(Err(Error::ThreadNotOpen(id.clone())));
                    }
                }
                self.pending_summaries.remove(&id);
                self.workspace.remove_thread(&id);
                let cleanup = self
                    .subs
                    .get(&id)
                    .is_some_and(|state| state.wire.is_none() && state.active);
                if cleanup {
                    self.start_wire_unsubscribe(id, Vec::new());
                }
            }
            Event::HarnessesChanged { harnesses } => self.workspace.apply_harnesses(harnesses),
            Event::SubscriptionsChanged { subscriptions } => {
                self.workspace.apply_subscriptions(subscriptions);
            }
            Event::WorkspaceInvalidated => {
                self.request_workspace_refresh();
                return;
            }
            Event::Thread {
                subscription_id,
                revision,
                thread_id,
                change,
            } => {
                if let Some(pending) = self
                    .subs
                    .get_mut(&thread_id)
                    .and_then(|state| state.pending.as_mut())
                {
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

    fn request_workspace_refresh(&mut self) {
        if self.live.is_none() {
            return;
        }
        if self.refreshing_workspace {
            self.workspace_refresh_dirty = true;
            return;
        }
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            return;
        };
        self.refreshing_workspace = true;
        let generation = self.generation;
        let rpc_tx = self.rpc_tx.clone();
        tokio::spawn(async move {
            let result = client.call(methods::WorkspaceSnapshot).await;
            let _sent = rpc_tx.send(RpcEvent::WorkspaceSnapshot { generation, result });
        });
    }

    fn handle_workspace_snapshot(
        &mut self,
        generation: u64,
        result: std::result::Result<WorkspaceSnapshot, viz_rpc::Error>,
    ) {
        if generation != self.generation {
            return;
        }
        if self.live.is_none() {
            self.refreshing_workspace = false;
            return;
        }
        self.refreshing_workspace = false;
        match result {
            Ok(snapshot) => {
                self.workspace.replace_snapshot(snapshot);
                self.publish();
                self.spawn_thread_detail_refreshes();
                if self.workspace_refresh_dirty {
                    self.workspace_refresh_dirty = false;
                    self.request_workspace_refresh();
                }
            }
            Err(error) => {
                tracing::debug!(%error, "refreshing invalidated workspace failed");
                self.reconnecting(format!("refreshing workspace: {error}"), None);
            }
        }
    }

    fn spawn_thread_detail_refreshes(&self) {
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            return;
        };
        let generation = self.generation;
        let rpc_tx = self.rpc_tx.clone();
        let mut targets = Vec::new();
        for id in self.workspace.loaded_thread_ids() {
            if let Some(view) = self.workspace.thread(&id) {
                targets.push((id, view.subscription_id().clone()));
            }
        }
        for (id, subscription_id) in targets {
            let client = client.clone();
            let rpc_tx = rpc_tx.clone();
            tokio::spawn(async move {
                let result = client.call(methods::ThreadGet { id: id.clone() }).await;
                let _sent = rpc_tx.send(RpcEvent::ThreadDetail {
                    generation,
                    id,
                    subscription_id,
                    result: Box::new(result),
                });
            });
        }
    }

    fn handle_thread_detail(
        &mut self,
        generation: u64,
        id: &ThreadId,
        subscription_id: &SubscriptionId,
        result: Box<std::result::Result<ThreadDetail, viz_rpc::Error>>,
    ) {
        if generation != self.generation {
            return;
        }
        let matches = self
            .workspace
            .thread(id)
            .is_some_and(|view| view.subscription_id() == subscription_id);
        if !matches {
            return;
        }
        match *result {
            Ok(detail) => {
                self.workspace.update_detail(id, detail);
                self.publish();
            }
            Err(error) => {
                if matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                ) {
                    self.workspace.unload_thread(id);
                    self.pending_summaries.remove(id);
                    self.publish();
                } else {
                    tracing::debug!(%error, %id, "refreshing thread detail failed");
                }
            }
        }
    }
}

fn duplicate_error(error: &Error) -> Error {
    match error {
        Error::Rpc(viz_rpc::Error::Rpc(rpc)) => Error::Rpc(viz_rpc::Error::Rpc(rpc.clone())),
        Error::Rpc(viz_rpc::Error::Closed(reason)) => {
            Error::Rpc(viz_rpc::Error::Closed(Arc::clone(reason)))
        }
        Error::Rpc(viz_rpc::Error::VersionMismatch { server }) => {
            Error::Rpc(viz_rpc::Error::VersionMismatch { server: *server })
        }
        Error::Rpc(viz_rpc::Error::Protocol(message)) => {
            Error::Rpc(viz_rpc::Error::Protocol(message.clone()))
        }
        Error::Rpc(viz_rpc::Error::Full(message)) => Error::Rpc(viz_rpc::Error::Full(message)),
        Error::Rpc(other) => Error::Rpc(viz_rpc::Error::Protocol(other.to_string())),
        Error::NotConnected => Error::NotConnected,
        Error::ThreadNotOpen(id) => Error::ThreadNotOpen(id.clone()),
        Error::UnknownEnv(env) => Error::UnknownEnv(env.clone()),
        Error::Config(error) => Error::Rpc(viz_rpc::Error::Protocol(error.to_string())),
        Error::Endpoint(error) => Error::Rpc(viz_rpc::Error::Protocol(error.to_string())),
    }
}

async fn next_event(
    live: &mut Option<Live>,
) -> std::result::Result<Event, broadcast::error::RecvError> {
    match live {
        Some(live) => live.events.recv().await,
        None => std::future::pending().await,
    }
}
