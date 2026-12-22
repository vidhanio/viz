//! Per-connection event task: owns the workspace mirror and applies link,
//! push-event, and RPC-driven state changes serially.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    EntryCursor, EntryPage, ErrorCode, Event, HarnessInfo, NoticeLevel, SubscriptionId,
    SubscriptionUsage, ThreadBaseline, ThreadDetail, ThreadEvent, ThreadId, ThreadSummary,
    TurnSummary, WorkspaceSnapshot,
};
use viz_rpc::Client;

use crate::{
    client::{ClientState, ConnectionStatus, LiveConnection, Notice},
    error::{Error, Result},
    link::{Link, LinkEvent},
    workspace::{ThreadSync, ThreadView, Workspace},
};

mod refresh;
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
    latest_summary: Option<ThreadSummary>,
}

enum WorkspaceMutation {
    Summary(Box<ThreadSummary>),
    Removed(ThreadId),
    Harnesses(Vec<HarnessInfo>),
    Subscriptions(Vec<SubscriptionUsage>),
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
        start_loaded: Vec<(ThreadId, SubscriptionId)>,
        result: std::result::Result<WorkspaceSnapshot, viz_rpc::Error>,
    },
    ThreadDetail {
        generation: u64,
        id: ThreadId,
        subscription_id: SubscriptionId,
        start_thread_rev: u64,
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
    /// Threads explicitly requested open by a client; survives disconnects so
    /// offline tab opens subscribe as soon as a connection is installed.
    open_threads: BTreeSet<ThreadId>,
    refreshing_workspace: bool,
    workspace_refresh_dirty: bool,
    workspace_refresh_buffer: Vec<WorkspaceMutation>,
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
            open_threads: BTreeSet::new(),
            refreshing_workspace: false,
            workspace_refresh_dirty: false,
            workspace_refresh_buffer: Vec::new(),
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
        self.workspace.clear_ephemeral_live_state();
        self.refreshing_workspace = false;
        self.workspace_refresh_dirty = false;
        self.workspace_refresh_buffer.clear();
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
        let mut ids: BTreeSet<ThreadId> = self.open_threads.clone();
        ids.extend(self.workspace.loaded_thread_ids());
        self.drop_live();
        self.live = Some(Live { client, events });
        self.workspace.replace_snapshot(snapshot);
        self.workspace.invalidate_subscriptions();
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
            } => self.handle_unsubscribed(generation, &id, &result),
            RpcEvent::WorkspaceSnapshot {
                generation,
                start_loaded,
                result,
            } => {
                self.handle_workspace_snapshot(generation, &start_loaded, result);
            }
            RpcEvent::ThreadDetail {
                generation,
                id,
                subscription_id,
                start_thread_rev,
                result,
            } => self.handle_thread_detail(
                generation,
                &id,
                &subscription_id,
                start_thread_rev,
                result,
            ),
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
                let baseline_updated_at = baseline.detail.summary.updated_at;
                let view = ThreadView::from_baseline(baseline);
                self.workspace.insert_thread(id.clone(), view);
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
                let updated_status = self
                    .workspace
                    .thread(&id)
                    .map(|view| view.detail().summary.status);
                if let Some(mut summary) = pending.latest_summary
                    && summary.updated_at >= baseline_updated_at
                {
                    if summary.updated_at == baseline_updated_at
                        && let Some(status) = updated_status
                    {
                        summary.status = status;
                    }
                    self.workspace.upsert_summary(summary);
                } else if let Some(status) = updated_status {
                    self.workspace.set_summary_status(&id, status);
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
                let not_found = matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                );
                if not_found {
                    self.open_threads.remove(&id);
                }
                match pending.origin {
                    SubscribeOrigin::Open => {
                        self.unload_failed_thread(&id, not_found);
                        self.publish();
                        let error = Error::from(error);
                        for waiter in pending.waiters {
                            let _sent = waiter.send(Err(duplicate_error(&error)));
                        }
                        if active_before {
                            self.start_wire_unsubscribe(id.clone(), Vec::new());
                        } else {
                            self.prune_sub(&id);
                        }
                    }
                    SubscribeOrigin::Recovery => {
                        let closed = matches!(error, viz_rpc::Error::Closed(_));
                        if !closed {
                            self.unload_failed_thread(&id, not_found);
                            self.publish();
                            self.note_recovery_failure(&id, &error, not_found);
                        }
                        let error = Error::from(error);
                        for waiter in pending.waiters {
                            let _sent = waiter.send(Err(duplicate_error(&error)));
                        }
                        if !closed && active_before {
                            self.start_wire_unsubscribe(id.clone(), Vec::new());
                        } else {
                            self.cleanup_failed_subscription(&id, closed);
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

    fn unload_failed_thread(&mut self, id: &ThreadId, not_found: bool) {
        if not_found {
            self.workspace.remove_thread(id);
        } else {
            self.workspace.unload_thread(id);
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
                self.start_wire_unsubscribe(id.clone(), Vec::new());
            }
            Err(error) => {
                let not_found = matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                );
                if not_found {
                    self.open_threads.remove(&id);
                    self.workspace.remove_thread(&id);
                    self.publish();
                }
                let is_rpc = matches!(error, viz_rpc::Error::Rpc(_));
                if active_before && is_rpc {
                    self.start_wire_unsubscribe(id.clone(), Vec::new());
                } else if has_pending {
                    self.start_wire_subscribe(id);
                } else {
                    self.prune_sub(&id);
                }
            }
        }
    }

    fn handle_unsubscribed(
        &mut self,
        generation: u64,
        id: &ThreadId,
        result: &std::result::Result<(), viz_rpc::Error>,
    ) {
        if generation != self.generation {
            return;
        }
        let waiters = {
            let Some(state) = self.subs.get_mut(id) else {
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
            .get(id)
            .is_some_and(|state| state.pending.is_some())
        {
            self.start_wire_subscribe(id.clone());
        } else {
            self.prune_sub(id);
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
                if self.refreshing_workspace {
                    self.workspace_refresh_buffer
                        .push(WorkspaceMutation::Summary(Box::new(summary.clone())));
                }
                if let Some(pending) = self
                    .subs
                    .get_mut(&summary.id)
                    .and_then(|state| state.pending.as_mut())
                {
                    pending.latest_summary = Some(summary.clone());
                }
                self.workspace.upsert_summary(summary);
            }
            Event::ThreadRemoved { id } => {
                if self.refreshing_workspace {
                    self.workspace_refresh_buffer
                        .push(WorkspaceMutation::Removed(id.clone()));
                }
                self.open_threads.remove(&id);
                if let Some(pending) = self
                    .subs
                    .get_mut(&id)
                    .and_then(|state| state.pending.take())
                {
                    for waiter in pending.waiters {
                        let _sent = waiter.send(Err(Error::ThreadNotOpen(id.clone())));
                    }
                }
                self.workspace.remove_thread(&id);
                let cleanup = self.subs.get(&id).is_some_and(|state| state.wire.is_none());
                if cleanup {
                    let active = self.subs.get(&id).is_some_and(|state| state.active);
                    if active {
                        self.start_wire_unsubscribe(id.clone(), Vec::new());
                    } else {
                        self.prune_sub(&id);
                    }
                }
            }
            Event::HarnessesChanged { harnesses } => {
                if self.refreshing_workspace {
                    self.workspace_refresh_buffer
                        .push(WorkspaceMutation::Harnesses(harnesses.clone()));
                }
                self.workspace.apply_harnesses(harnesses);
            }
            Event::SubscriptionsChanged { subscriptions } => {
                if self.refreshing_workspace {
                    self.workspace_refresh_buffer
                        .push(WorkspaceMutation::Subscriptions(subscriptions.clone()));
                }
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

    fn prune_sub(&mut self, id: &ThreadId) {
        let removable = self
            .subs
            .get(id)
            .is_some_and(|state| state.wire.is_none() && state.pending.is_none() && !state.active);
        if removable {
            self.subs.remove(id);
        }
    }

    fn deactivate_sub(&mut self, id: &ThreadId) {
        if let Some(state) = self.subs.get_mut(id) {
            state.active = false;
        }
    }

    fn cleanup_failed_subscription(&mut self, id: &ThreadId, deactivate: bool) {
        if deactivate {
            self.deactivate_sub(id);
        }
        self.prune_sub(id);
    }

    pub(super) fn clear_removed_subscription(&mut self, id: &ThreadId, error: viz_rpc::Error) {
        self.open_threads.remove(id);
        let Some(state) = self.subs.remove(id) else {
            return;
        };
        let Some(pending) = state.pending else {
            return;
        };
        let failure = Error::from(error);
        for waiter in pending.waiters {
            let _sent = waiter.send(Err(duplicate_error(&failure)));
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
