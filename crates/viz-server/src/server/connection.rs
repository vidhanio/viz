//! Per-connection request owner, thread subscriptions, and event forwarding.

use std::{collections::BTreeMap, ops::ControlFlow, pin::Pin, sync::Arc, time::Duration};

use futures_util::{
    StreamExt as _,
    stream::{Stream, unfold},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{broadcast, mpsc},
    task::JoinSet,
};
use tokio_stream::{
    StreamMap,
    wrappers::{BroadcastStream, errors::BroadcastStreamRecvError},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{
    Event, NoticeLevel, Request, Response, RpcError, SubscriptionId, ThreadBaseline, ThreadEvent,
    ThreadId, methods,
};
use viz_rpc::{Connection, EventSender, IncomingRequest, Responder};

use super::{MAX_IN_FLIGHT_REQUESTS, MAX_IN_FLIGHT_WAITS};
use crate::{
    api::Rpc,
    threads::{Revisioned, Subscription},
};

const CONNECTION_FLUSH_GRACE: Duration = Duration::from_secs(3);

pub(super) async fn serve_connection<S>(
    stream: S,
    rpc: Arc<Rpc>,
    cancel: CancellationToken,
    tasks: TaskTracker,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (connection, driver) = Connection::split(stream);
    let (requests, responder, events) = connection.into_parts();
    let (subscription_done_tx, subscription_done) = mpsc::unbounded_channel();
    let owner = ConnectionOwner {
        requests,
        responder,
        events,
        workspace: rpc.workspace_events(),
        threads: ThreadFeeds::default(),
        inflight: JoinSet::new(),
        waits: JoinSet::new(),
        subscription_done_tx,
        subscription_done,
        subscribe_tasks: JoinSet::new(),
        mutations: tasks,
    };
    let owner_cancel = cancel.child_token();
    tokio::pin!(driver);
    tokio::select! {
        () = cancel.cancelled() => {}
        () = &mut driver => {}
        exit = owner.run(rpc, owner_cancel) => {
            if matches!(exit, OwnerExit::Drained) {
                let _flushed =
                    tokio::time::timeout(CONNECTION_FLUSH_GRACE, &mut driver).await;
            }
        }
    }
}

enum OwnerExit {
    Drained,
    Closed,
}

enum Admission {
    Ordinary,
    Wait,
}

/// One subscription's actor events, each paired with the subscription id it
/// is forwarded under. The id lives and dies with its stream.
enum ThreadFeedItem {
    Revision(Box<Revisioned>),
    Closed,
}

type Feed = Pin<Box<dyn Stream<Item = (SubscriptionId, ThreadFeedItem)> + Send>>;

fn thread_feed(subscription_id: SubscriptionId, events: broadcast::Receiver<Revisioned>) -> Feed {
    let stream = unfold(
        Some((subscription_id, BroadcastStream::new(events))),
        |state| async move {
            let (subscription_id, mut stream) = state?;
            loop {
                match stream.next().await {
                    Some(Ok(revision)) => {
                        return Some((
                            (
                                subscription_id.clone(),
                                ThreadFeedItem::Revision(Box::new(revision)),
                            ),
                            Some((subscription_id, stream)),
                        ));
                    }
                    Some(Err(BroadcastStreamRecvError::Lagged(skipped))) => {
                        tracing::debug!(skipped, "thread subscriber lagged");
                    }
                    None => {
                        return Some(((subscription_id.clone(), ThreadFeedItem::Closed), None));
                    }
                }
            }
        },
    );
    Box::pin(stream)
}

enum ThreadFeedWake {
    Event(Box<Event>),
    Closed {
        thread_id: ThreadId,
        subscription_id: SubscriptionId,
    },
}

/// This connection's thread subscriptions, at most one per thread.
#[derive(Default)]
struct ThreadFeeds {
    streams: StreamMap<ThreadId, Feed>,
    epochs: BTreeMap<ThreadId, u64>,
}

impl ThreadFeeds {
    fn begin_subscribe(&mut self, thread_id: ThreadId) -> (ThreadId, u64) {
        self.streams.remove(&thread_id);
        let epoch = self.epochs.entry(thread_id.clone()).or_insert(0);
        *epoch = epoch.saturating_add(1);
        (thread_id, *epoch)
    }

    fn cancel_subscribe(&mut self, thread_id: &ThreadId) {
        self.streams.remove(thread_id);
        let epoch = self.epochs.entry(thread_id.clone()).or_insert(0);
        *epoch = epoch.saturating_add(1);
    }

    /// Installs a completed subscription unless a newer subscribe or
    /// unsubscribe request superseded it while it was pending.
    fn insert_if_current(
        &mut self,
        thread_id: ThreadId,
        epoch: u64,
        id: SubscriptionId,
        events: broadcast::Receiver<Revisioned>,
    ) {
        if self.epochs.get(&thread_id).copied() == Some(epoch) {
            self.streams.insert(thread_id, thread_feed(id, events));
        }
    }

    fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// The next subscribed thread event tagged with its subscription. A lagged
    /// receiver resumes at the oldest event still buffered, so the very next
    /// event carries the revision gap and the client resubscribes that thread.
    async fn next(&mut self) -> Option<ThreadFeedWake> {
        let (thread_id, (subscription_id, item)) = self.streams.next().await?;
        match item {
            ThreadFeedItem::Revision(revision) => {
                let Revisioned { revision, change } = *revision;
                Some(ThreadFeedWake::Event(Box::new(Event::Thread {
                    subscription_id,
                    revision,
                    thread_id,
                    change,
                })))
            }
            ThreadFeedItem::Closed => Some(ThreadFeedWake::Closed {
                thread_id,
                subscription_id,
            }),
        }
    }
}

struct ConnectionOwner {
    requests: mpsc::Receiver<IncomingRequest>,
    responder: Responder,
    events: EventSender,
    workspace: broadcast::Receiver<Event>,
    threads: ThreadFeeds,
    inflight: JoinSet<()>,
    waits: JoinSet<()>,
    subscription_done_tx: mpsc::UnboundedSender<SubscriptionDone>,
    subscription_done: mpsc::UnboundedReceiver<SubscriptionDone>,
    subscribe_tasks: JoinSet<()>,
    mutations: TaskTracker,
}

struct SubscriptionDone {
    request_id: u64,
    thread_id: ThreadId,
    epoch: u64,
    result: Result<Subscription, RpcError>,
}

impl ConnectionOwner {
    #[expect(
        clippy::too_many_lines,
        reason = "one connection loop multiplexes requests, workspace events, thread feeds, and waits"
    )]
    async fn run(mut self, rpc: Arc<Rpc>, cancel: CancellationToken) -> OwnerExit {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return OwnerExit::Closed,
                incoming = self.requests.recv() => {
                    let Some(incoming) = incoming else {
                        self.drain_after_eof(&cancel).await;
                        return OwnerExit::Drained;
                    };
                    if self.handle(incoming, Arc::clone(&rpc)).await.is_break() {
                        return OwnerExit::Closed;
                    }
                }
                Some(wake) = self.threads.next(), if !self.threads.is_empty() => {
                    match wake {
                        ThreadFeedWake::Event(event) => {
                            if self.events.send(*event).await.is_err() {
                                return OwnerExit::Closed;
                            }
                        }
                        ThreadFeedWake::Closed {
                            thread_id,
                            subscription_id,
                        } => {
                            let ControlFlow::Continue(handled) =
                                self.drain_workspace_for_closed(&thread_id).await
                            else {
                                return OwnerExit::Closed;
                            };
                            if !handled {
                                let gap = Event::Thread {
                                    subscription_id,
                                    revision: u64::MAX,
                                    thread_id,
                                    change: ThreadEvent::Notice {
                                        level: NoticeLevel::Warning,
                                        message: "thread subscription stream ended; resubscribing"
                                            .to_owned(),
                                    },
                                };
                                if self.events.send(Event::WorkspaceInvalidated).await.is_err()
                                    || self.events.send(gap).await.is_err()
                                {
                                    return OwnerExit::Closed;
                                }
                            }
                        }
                    }
                }
                received = self.workspace.recv() => {
                    let event = match received {
                        Ok(event) => event,
                        Err(broadcast::error::RecvError::Lagged(_)) => Event::WorkspaceInvalidated,
                        Err(broadcast::error::RecvError::Closed) => return OwnerExit::Closed,
                    };
                    if let Event::ThreadRemoved { id } = &event {
                        self.threads.cancel_subscribe(id);
                    }
                    if self.events.send(event).await.is_err() {
                        return OwnerExit::Closed;
                    }
                }
                Some(result) = self.inflight.join_next(), if !self.inflight.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("ordinary RPC task failed");
                    }
                }
                Some(result) = self.waits.join_next(), if !self.waits.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("wait RPC task failed");
                    }
                }
                Some(done) = self.subscription_done.recv() => {
                    if self.finish_subscribe(done).await.is_break() {
                        return OwnerExit::Closed;
                    }
                }
                Some(result) = self.subscribe_tasks.join_next(), if !self.subscribe_tasks.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("subscription task failed");
                    }
                }
            }
        }
    }

    /// Drains already-queued workspace events before reacting to a closed
    /// thread stream. When a thread is deleted, `Event::ThreadRemoved` is
    /// queued before the actor drops its broadcast sender, so draining avoids
    /// emitting a spurious `WorkspaceInvalidated` on normal deletion.
    async fn drain_workspace_for_closed(
        &mut self,
        closed_thread: &ThreadId,
    ) -> ControlFlow<(), bool> {
        let mut handled = false;
        loop {
            match self.workspace.try_recv() {
                Ok(event) => {
                    if let Event::ThreadRemoved { id } = &event {
                        self.threads.cancel_subscribe(id);
                        handled |= id == closed_thread;
                    }
                    if self.events.send(event).await.is_err() {
                        return ControlFlow::Break(());
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    if self.events.send(Event::WorkspaceInvalidated).await.is_err() {
                        return ControlFlow::Break(());
                    }
                    return ControlFlow::Continue(true);
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    return ControlFlow::Continue(handled);
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    return ControlFlow::Break(());
                }
            }
        }
    }

    async fn drain_after_eof(&mut self, cancel: &CancellationToken) {
        self.waits.abort_all();
        while self.waits.join_next().await.is_some() {}
        loop {
            if self.inflight.is_empty()
                && self.subscribe_tasks.is_empty()
                && self.subscription_done.is_empty()
            {
                break;
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                Some(result) = self.inflight.join_next(), if !self.inflight.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("ordinary RPC task failed");
                    }
                }
                Some(result) = self.subscribe_tasks.join_next(), if !self.subscribe_tasks.is_empty() => {
                    if result.is_err() {
                        tracing::warn!("subscription task failed");
                    }
                }
                Some(done) = self.subscription_done.recv() => {
                    if self.finish_subscribe(done).await.is_break() {
                        break;
                    }
                }
            }
        }
        while let Ok(done) = self.subscription_done.try_recv() {
            if self.finish_subscribe(done).await.is_break() {
                break;
            }
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "subscription requests are intercepted; every other request shares admission"
    )]
    async fn handle(&mut self, incoming: IncomingRequest, rpc: Arc<Rpc>) -> ControlFlow<()> {
        let IncomingRequest { id, request } = incoming;
        match request {
            Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread_id }) => {
                let (thread_id, epoch) = self.threads.begin_subscribe(thread_id);
                let done = self.subscription_done_tx.clone();
                self.subscribe_tasks.spawn(async move {
                    let result = rpc.subscription(thread_id.clone()).await;
                    let _sent = done.send(SubscriptionDone {
                        request_id: id,
                        thread_id,
                        epoch,
                        result,
                    });
                });
            }
            Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id: thread_id }) => {
                self.threads.cancel_subscribe(&thread_id);
                if self.responder.reply(id, Ok(Response::Ok)).await.is_err() {
                    return ControlFlow::Break(());
                }
            }
            request => {
                if matches!(
                    &request,
                    Request::ThreadLaunch(_)
                        | Request::ThreadFork(_)
                        | Request::ThreadDelete(_)
                        | Request::AgentSpawn(_)
                ) {
                    // Mutating RPCs outlive a dropped connection: spawning and
                    // deleting must not be aborted mid-flight, and server
                    // shutdown drains them through the shared tracker.
                    let responder = self.responder.clone();
                    self.mutations.spawn(async move {
                        rpc.handle(IncomingRequest { id, request }, &responder)
                            .await;
                    });
                    return ControlFlow::Continue(());
                }
                let budget = if matches!(
                    &request,
                    Request::ThreadWait(_) | Request::ThreadWaitTurn(_) | Request::AgentWait(_)
                ) {
                    Admission::Wait
                } else {
                    Admission::Ordinary
                };
                let responder = self.responder.clone();
                return self.admit(budget, id, request, rpc, responder).await;
            }
        }
        ControlFlow::Continue(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "admission carries the request identity, payload, handler, and response channel"
    )]
    async fn admit(
        &mut self,
        admission: Admission,
        id: u64,
        request: Request,
        rpc: Arc<Rpc>,
        responder: Responder,
    ) -> ControlFlow<()> {
        let (inflight, limit, message) = match admission {
            Admission::Ordinary => (
                &mut self.inflight,
                MAX_IN_FLIGHT_REQUESTS,
                "too many concurrent requests",
            ),
            Admission::Wait => (
                &mut self.waits,
                MAX_IN_FLIGHT_WAITS,
                "too many concurrent waits",
            ),
        };
        while inflight.try_join_next().is_some() {}
        if inflight.len() < limit {
            inflight.spawn(async move {
                rpc.handle(IncomingRequest { id, request }, &responder)
                    .await;
            });
            return ControlFlow::Continue(());
        }
        let error = RpcError::unavailable(message);
        if self.responder.reply(id, Err(error)).await.is_err() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    async fn finish_subscribe(&mut self, done: SubscriptionDone) -> ControlFlow<()> {
        let SubscriptionDone {
            request_id,
            thread_id,
            epoch,
            result,
        } = done;
        let subscription = match result {
            Ok(subscription) => subscription,
            Err(error) => {
                if self.responder.reply(request_id, Err(error)).await.is_err() {
                    return ControlFlow::Break(());
                }
                return ControlFlow::Continue(());
            }
        };
        let Subscription {
            detail,
            page,
            overlay,
            revision,
            events,
        } = subscription;
        let subscription_id = SubscriptionId::new();
        let baseline = Response::ThreadSubscribed(ThreadBaseline {
            subscription_id: subscription_id.clone(),
            revision,
            detail: Box::new(detail),
            entries: page.entries,
            turns: page.turns,
            overlay,
            has_more: page.has_more,
        });
        let sent = match self.responder.reply_checked(request_id, Ok(baseline)).await {
            Ok(sent) => sent,
            Err(_closed) => return ControlFlow::Break(()),
        };
        if sent {
            self.threads
                .insert_if_current(thread_id, epoch, subscription_id, events);
        }
        ControlFlow::Continue(())
    }
}
