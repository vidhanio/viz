//! Delivers runs to child threads and caches their outcomes on the origin.
//!
//! Each delivery has an idempotency key. The child identity exists before
//! dispatch, and the origin follows the acknowledged run after reconnect.

use std::{collections::HashSet, sync::Arc, time::Duration};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time,
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AnswerChild, AnswerRequest, AnsweredBy, AnsweredRequest, CancelChild, CancelDelivery,
    ChildQuestion, ChildThread, ChildThreads, DelegateThread, IdempotencyKey, LaunchThread,
    Launched, LegacyTaskId, ListChildren, ListRequests, Prompt, PromptAttachment, ReadChild,
    ReadChildQuestion, RequestState, RunId, RunRequest, RunState, RunStatus, SendInput, StopScope,
    StopThread, ThreadId, WaitResult, WaitThread,
};

use crate::{
    environments::{LinkState, Peers},
    error::Error,
    rpc::{CallCtx, Principal},
    workspace::{DelegatedRun, Delegation, Dispatch, Outcome, Workspace, decisions::titles},
};

/// How often owed delegations are looked over without being woken.
const SCAN: Duration = Duration::from_secs(30);
/// How long one wait for a child lasts before it is repeated.
const WAIT: Duration = Duration::from_secs(25);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

pub(crate) struct DispatchRequest {
    parent: ThreadId,
    environment: String,
    request_id: Option<String>,
    title: String,
    delegation: Delegation,
    reply: oneshot::Sender<Result<ChildThread, Error>>,
}

pub(crate) struct Delegations {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    shutdown: CancellationToken,
    dispatch: mpsc::UnboundedSender<DispatchRequest>,
    /// Wakes drivers waiting on a child, so a cancelled task stops its child
    /// now instead of after the current wait.
    cancelled: watch::Sender<()>,
}

impl std::fmt::Debug for Delegations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delegations").finish_non_exhaustive()
    }
}

impl Delegations {
    pub(crate) fn new(
        workspace: Arc<Workspace>,
        peers: Arc<Peers>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DispatchRequest>) {
        let (dispatch, inbox) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                workspace,
                peers,
                shutdown: CancellationToken::new(),
                dispatch,
                cancelled: watch::Sender::new(()),
            }),
            inbox,
        )
    }

    pub(crate) fn resume(
        self: &Arc<Self>,
        inbox: mpsc::UnboundedReceiver<DispatchRequest>,
    ) -> JoinHandle<()> {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let mut links = JoinSet::new();
            for (environment, link) in service.peers.links() {
                links.spawn(Arc::clone(&service).follow_link(environment.to_owned(), link));
            }
            service.supervise(inbox).await;
            while let Some(result) = links.join_next().await {
                result.expect("delegation link task panicked");
            }
        })
    }

    /// Republishes an environment's delegations whenever its link comes up or
    /// goes down, so the `reachable` clients gate links on is current rather
    /// than sampled at the task's last change.
    async fn follow_link(
        self: Arc<Self>,
        environment: String,
        mut link: watch::Receiver<LinkState>,
    ) {
        let mut reachable = link.borrow_and_update().is_connected();
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => return,
                changed = link.changed() => if changed.is_err() { return },
            }
            let now = link.borrow_and_update().is_connected();
            if now == reachable {
                continue;
            }
            reachable = now;
            if let Err(error) = self.workspace.link_changed(environment.clone(), now).await {
                tracing::warn!(%environment, error = &error as &dyn std::error::Error, "republishing delegations after a link change");
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) fn wire(&self, task: &DelegatedRun) -> ChildThread {
        task.wire(task.environment == self.peers.local || self.peers.reachable(&task.environment))
    }

    pub(crate) async fn list(&self, parent: Option<ThreadId>) -> Result<Vec<ChildThread>, Error> {
        Ok(self
            .workspace
            .children(parent)
            .await?
            .iter()
            .map(|task| self.wire(task))
            .collect())
    }

    /// Delegates a task from `parent`. The first launch happens here, so a
    /// task its environment refuses outright fails this call and is not
    /// recorded; one that cannot reach its environment yet is retried.
    pub(crate) async fn delegate(
        self: &Arc<Self>,
        input: DelegateThread,
    ) -> Result<ChildThread, Error> {
        let parent = input.parent;
        let environment = input
            .environment
            .unwrap_or_else(|| self.peers.local.clone());
        if environment != self.peers.local && self.peers.get(&environment).is_none() {
            return Err(Error::invalid(format!("unknown environment {environment}")));
        }
        if input.text.trim().is_empty() {
            return Err(Error::invalid("a task needs text"));
        }
        let title = match input.title.as_deref().map(str::trim) {
            Some(title) if (1..=200).contains(&title.chars().count()) => title.to_owned(),
            Some(_) => return Err(Error::invalid("a task title must have 1 to 200 characters")),
            None => titles::from_prompt(&input.text),
        };
        let delegation = Delegation {
            text: input.text,
            placement: input.placement,
            thread: input.thread,
            attachments: input.attachments,
        };
        let request_id = input.request_id.map(|key| key.as_str().to_owned());
        let (reply, result) = oneshot::channel();
        self.dispatch
            .send(DispatchRequest {
                parent,
                environment,
                request_id,
                title,
                delegation,
                reply,
            })
            .map_err(|_| Error::unavailable("delegation supervisor stopped"))?;
        result
            .await
            .map_err(|_| Error::unavailable("delegation supervisor stopped"))?
    }

    async fn begin(self: &Arc<Self>, delivery: DelegatedRun) -> Result<ChildThread, Error> {
        let id = delivery.id;
        let started = match self.launch(&delivery).await {
            Ok(Some(launched)) => self.workspace.delegation_started(id, launched).await,
            Ok(None) => Ok(()),
            Err(error) if error.rejected() => {
                self.workspace.forget_delegation(id).await?;
                return Err(error);
            }
            Err(error) => {
                tracing::info!(child = %delivery.child, error = &error as &dyn std::error::Error, "deferring delegated run");
                Ok(())
            }
        };
        started?;
        let saved = self
            .workspace
            .delegation(id)
            .await?
            .ok_or(Error::NoChild(delivery.child))?;
        Ok(self.wire(&saved))
    }

    /// Cancels a task; `parent`, when given, must have delegated it.
    pub(crate) async fn cancel(
        self: &Arc<Self>,
        id: ThreadId,
        parent: Option<ThreadId>,
    ) -> Result<ChildThread, Error> {
        let task = self.workspace.cancel_child(id, parent).await?;
        self.cancelled.send_replace(());
        Ok(self.wire(&task))
    }

    async fn supervise(self: Arc<Self>, mut inbox: mpsc::UnboundedReceiver<DispatchRequest>) {
        let mut active = HashSet::new();
        let mut drivers = JoinSet::new();
        let mut scan = time::interval(SCAN);
        scan.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                Some(request) = inbox.recv() => {
                    let DispatchRequest { parent, environment, request_id, title, delegation, reply } = request;
                    match self.workspace.record_delegation(parent, environment, request_id, title, delegation).await {
                        Ok((task, true)) => {
                            let id = task.id;
                            active.insert(id);
                            let service = Arc::clone(&self);
                            drivers.spawn(async move {
                                let started = service.begin(task).await;
                                let _ = reply.send(started);
                                service.drive(id).await;
                                id
                            });
                        }
                        Ok((task, false)) => { let _ = reply.send(Ok(self.wire(&task))); }
                        Err(error) => { let _ = reply.send(Err(error)); }
                    }
                }
                Some(done) = drivers.join_next() => {
                    active.remove(&done.expect("delegation driver panicked"));
                }
                () = self.workspace.delegations.notified() => self.resume_drivers(&mut active, &mut drivers).await,
                _ = scan.tick() => self.resume_drivers(&mut active, &mut drivers).await,
            }
        }
        drivers.shutdown().await;
    }

    async fn resume_drivers(
        self: &Arc<Self>,
        active: &mut HashSet<RunId>,
        drivers: &mut JoinSet<RunId>,
    ) {
        match self.workspace.unfinished_delegations().await {
            Ok(delegations) => {
                for task in delegations {
                    if active.insert(task.id) {
                        let service = Arc::clone(self);
                        drivers.spawn(async move {
                            service.drive(task.id).await;
                            task.id
                        });
                    }
                }
            }
            Err(error) => tracing::warn!(
                error = %viz_rpc::Report(&error),
                "reading unfinished delegations"
            ),
        }
    }

    /// Steps a task until its parent has its outcome, retrying failed steps
    /// with backoff.
    async fn drive(&self, id: RunId) {
        let mut retry = RETRY_MIN;
        loop {
            let step = tokio::select! {
                () = self.shutdown.cancelled() => return,
                step = self.step(id) => step,
            };
            match step {
                Ok(true) => return,
                Ok(false) => retry = RETRY_MIN,
                Err(error) => {
                    tracing::debug!(task = %id, error = &error as &dyn std::error::Error, "retrying a delegated task");
                    tokio::select! {
                        () = self.shutdown.cancelled() => return,
                        () = time::sleep(retry) => {},
                    }
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// Takes the task's next step, returning whether it is done.
    async fn step(&self, id: RunId) -> Result<bool, Error> {
        // Subscribed before the read, so a cancel after it still interrupts
        // the wait below.
        let mut cancelled = self.cancelled.subscribe();
        let Some(task) = self.workspace.delegation(id).await? else {
            return Ok(true);
        };
        if task.status.is_settled() {
            return Ok(true);
        }
        if task.environment != self.peers.local && self.peers.get(&task.environment).is_none() {
            if task.stop
                && (task.dispatch == Dispatch::PossiblyReceived
                    || task.status == RunStatus::Running)
            {
                return Err(Error::unavailable(format!(
                    "cannot confirm cancellation: environment {} is no longer configured",
                    task.environment
                )));
            }
            let outcome = if task.stop {
                Outcome::of(RunStatus::Cancelled)
            } else {
                Outcome::failed(format!(
                    "environment {} is no longer configured",
                    task.environment
                ))
            };
            self.settle(id, outcome).await?;
            return Ok(false);
        }
        if task.status == RunStatus::Queued {
            if task.stop {
                let committed = if task.dispatch == Dispatch::PossiblyReceived {
                    self.cancel_delivery(&task).await?
                } else {
                    None
                };
                if let Some(launched) = committed {
                    self.workspace.delegation_started(id, launched).await?;
                } else {
                    self.settle(id, Outcome::of(RunStatus::Cancelled)).await?;
                }
                return Ok(false);
            }
            match self.launch(&task).await {
                Ok(Some(child)) => self.workspace.delegation_started(id, child).await?,
                Ok(None) => {}
                Err(error) if error.rejected() => {
                    self.settle(id, Outcome::failed(viz_rpc::report(&error)))
                        .await?;
                }
                Err(error) => return Err(error),
            }
            return Ok(false);
        }
        let child = task.child;
        // A stop is re-sent on every step until the child is seen to end, so
        // it survives a partition and a restart.
        if task.stop {
            self.stop_child(&task).await?;
        }
        // A task is its child's work, not one run: input sent to a busy child
        // steers its turn and carries the work on in a run of its own.
        let waited = tokio::select! {
            waited = self.wait(&task.environment, child) => waited,
            _ = cancelled.changed(), if !task.stop => return Ok(false),
        };
        match waited {
            Ok(waited) if waited.timed_out => {}
            Ok(waited) => {
                let outcome = Outcome::from_run(task.stop, waited.run.map(|run| run.state));
                self.settle(id, outcome).await?;
            }
            Err(error) if error.rejected() => {
                self.settle(
                    id,
                    Outcome::failed(format!(
                        "its child thread is gone: {}",
                        viz_rpc::report(&error)
                    )),
                )
                .await?;
            }
            Err(error) => return Err(error),
        }
        Ok(false)
    }

    async fn settle(&self, id: RunId, outcome: Outcome) -> Result<(), Error> {
        self.workspace.delegation_finished(id, outcome).await
    }

    /// Launches the task's child, or gives the task to its earlier child.
    async fn launch(&self, task: &DelegatedRun) -> Result<Option<Launched>, Error> {
        let input = task
            .input
            .clone()
            .ok_or_else(|| Error::corrupt("an unlaunched task lost its request"))?;
        let local = task.environment == self.peers.local;
        let mut prompt = Prompt::new(input.text);
        for info in self
            .workspace
            .attachment_infos(task.parent, input.attachments)
            .await?
        {
            if !local {
                let bytes = self
                    .workspace
                    .read_blob(info.reference.blob.as_str(), info.size)
                    .await?;
                self.peers
                    .push_blob(&task.environment, info.reference.blob.as_str(), bytes)
                    .await?;
            }
            prompt.append_attachment(PromptAttachment {
                id: info.reference.blob.to_string(),
                name: info.reference.name,
                mime: info.reference.mime,
            });
        }
        let key = delivery_key(task)?;
        let prepare = || self.workspace.begin_delivery(task.id);
        if let Some(child) = input.thread {
            let send = SendInput {
                thread: child,
                prompt: Some(prompt),
                request_id: Some(key),
            };
            let delivery = if local {
                if !prepare().await? {
                    return Ok(None);
                }
                self.workspace.require_child(task.parent, child).await?;
                Some(
                    self.workspace
                        .send(&CallCtx::operator(Principal::Local), send)
                        .await?,
                )
            } else {
                self.peers
                    .call_prepared(&task.environment, &send, Duration::ZERO, prepare())
                    .await?
            };
            return Ok(delivery.map(|delivery| Launched {
                thread: child,
                run: Some(delivery.run),
            }));
        }
        let launch = LaunchThread {
            child: Some(task.child),
            title: Some(task.title.clone()),
            prompt: Some(prompt),
            request_id: Some(key),
            placement: input.placement,
            options: std::collections::BTreeMap::new(),
            parent: Some(task.parent),
        };
        if local {
            if !prepare().await? {
                return Ok(None);
            }
            self.workspace
                .launch(CallCtx::operator(Principal::Local), launch)
                .await
                .map(Some)
        } else {
            self.peers
                .call_prepared(&task.environment, &launch, Duration::ZERO, prepare())
                .await
        }
    }

    async fn cancel_delivery(&self, task: &DelegatedRun) -> Result<Option<Launched>, Error> {
        let cancel = CancelDelivery {
            thread: task.child,
            parent: task.parent,
            request_id: delivery_key(task)?,
        };
        let reply = if task.environment == self.peers.local {
            self.workspace
                .cancel_delivery(CallCtx::operator(Principal::Local), cancel)
                .await?
        } else {
            self.peers
                .call(&task.environment, &cancel, Duration::ZERO)
                .await?
        };
        Ok(reply.launched)
    }

    /// Waits for the child to go idle; the result is its latest run.
    async fn wait(&self, environment: &str, thread: ThreadId) -> Result<WaitResult, Error> {
        if environment == self.peers.local {
            self.workspace.wait_run(thread, None, WAIT).await
        } else {
            let wait = WaitThread {
                thread,
                run: None,
                timeout_ms: Some(u64::try_from(WAIT.as_millis()).unwrap_or(u64::MAX)),
            };
            self.peers.call(environment, &wait, WAIT).await
        }
    }

    pub(crate) async fn read(
        &self,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<ChildThread, Error> {
        let delivery = self
            .workspace
            .child(id, run)
            .await?
            .ok_or(Error::NoChild(id))?;
        Ok(self.wire(&delivery))
    }

    /// The child's owner, validated against the delegation record.
    async fn child(
        &self,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<(DelegatedRun, ThreadId), Error> {
        let task = self
            .workspace
            .child(id, run)
            .await?
            .ok_or(Error::NoChild(id))?;
        if !task.started {
            return Err(Error::invalid(format!("child thread {id} has not started")));
        }
        Ok((task, id))
    }

    /// The question the task's child is waiting on, read from wherever it
    /// runs.
    pub(crate) async fn question(
        &self,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<Option<RunRequest>, Error> {
        let (task, thread) = self.child(id, run).await?;
        let mut after = None;
        loop {
            let page = if task.environment == self.peers.local {
                self.workspace.requests(thread, after, 50).await?
            } else {
                self.peers
                    .call(
                        &task.environment,
                        &ListRequests {
                            thread,
                            after,
                            limit: Some(50),
                        },
                        Duration::ZERO,
                    )
                    .await?
            };
            if let Some(question) = page.requests.into_iter().find(|request| {
                matches!(request.state, RequestState::Pending)
                    && task.run.is_none_or(|run| request.run == run)
            }) {
                return Ok(Some(question));
            }
            let Some(next) = page.next else {
                return Ok(None);
            };
            after = Some(next);
        }
    }

    /// Answers the task's child as the thread that delegated it.
    pub(crate) async fn answer(&self, input: AnswerChild) -> Result<AnsweredRequest, Error> {
        let (task, thread) = self.child(input.thread, None).await?;
        let answer = AnswerRequest {
            thread,
            request: input.request,
            answer: input.answer,
            on_behalf_of: Some(task.parent),
        };
        if task.environment == self.peers.local {
            self.workspace
                .answer(answer, AnsweredBy::Agent(task.parent), None)
                .await
        } else {
            self.peers
                .call(&task.environment, &answer, Duration::ZERO)
                .await
        }
    }

    /// Tells a cancelled task's child to stop its turn and drop its queue.
    /// The task's typed delivery key identifies the stop too, so every retry
    /// after a partition reuses the child's receipt instead of minting one.
    async fn stop_child(&self, task: &DelegatedRun) -> Result<(), Error> {
        let stop = StopThread {
            thread: task.child,
            scope: StopScope::All,
            request_id: Some(delivery_key(task)?),
        };
        let result = if task.environment == self.peers.local {
            self.workspace
                .stop(&CallCtx::operator(Principal::Local), stop)
                .await
        } else {
            self.peers
                .call(&task.environment, &stop, Duration::ZERO)
                .await
        };
        match result {
            // The child is gone; the wait reports how it ended.
            Err(error) if error.rejected() => Ok(()),
            result => result.map(drop),
        }
    }
}

crate::rpc::handlers! {
    Arc<Delegations> {
        CancelChild, |delegations, CancelChild { thread, parent }| { delegations.cancel(thread, parent).await }
        DelegateThread, |delegations, input| { delegations.delegate(input).await }
        ListChildren, |delegations, ListChildren { parent }| {
            Ok(ChildThreads { children: delegations.list(parent).await? })
        }
        ReadChild, |delegations, ReadChild { thread, run }| { delegations.read(thread, run).await }
        ReadChildQuestion, |delegations, ReadChildQuestion { thread, run }| {
            Ok(ChildQuestion { question: delegations.question(thread, run).await? })
        }
        AnswerChild, |delegations, input| { delegations.answer(input).await }
    }
}

fn delivery_key(task: &DelegatedRun) -> Result<IdempotencyKey, Error> {
    let key = if task.legacy {
        LegacyTaskId::from_u128(task.id.as_uuid().as_u128()).to_string()
    } else {
        task.id.to_string()
    };
    IdempotencyKey::try_from(key).map_err(|error| Error::corrupt(error.to_string()))
}

impl Outcome {
    const fn of(status: RunStatus) -> Self {
        Self {
            status,
            result: None,
            error: None,
        }
    }

    const fn failed(error: String) -> Self {
        Self {
            status: RunStatus::Failed,
            result: None,
            error: Some(error),
        }
    }

    /// A task's outcome from its idle child's latest run. A run a stop ended
    /// counts as cancelled; one that finished first keeps its answer.
    fn from_run(stopped: bool, last: Option<RunState>) -> Self {
        match last {
            Some(RunState::Completed { answer }) => Self {
                status: RunStatus::Completed,
                result: answer,
                error: None,
            },
            Some(RunState::Cancelled | RunState::Interrupted { .. }) if stopped => {
                Self::of(RunStatus::Cancelled)
            }
            Some(RunState::Cancelled) => Self::of(RunStatus::Cancelled),
            Some(RunState::Failed { error }) => {
                Self::failed(error.unwrap_or_else(|| "its child's run failed".to_owned()))
            }
            Some(RunState::Interrupted { error }) => Self {
                status: RunStatus::Interrupted,
                result: None,
                error,
            },
            Some(RunState::Queued | RunState::Running) | None => {
                Self::failed("its child ran nothing".to_owned())
            }
        }
    }
}
