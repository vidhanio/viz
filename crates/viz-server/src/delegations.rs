//! Delivers runs to child threads and caches their outcomes on the origin.
//!
//! Each delivery has an idempotency key. The child identity exists before
//! dispatch, and the origin follows the acknowledged run after reconnect. A
//! stopped task whose delivery may have arrived cancels that key on the
//! child's environment, which either fences it, so it is never accepted, or
//! returns the delivery accepted first; the stop then addresses exactly the
//! run that delivery queued.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time,
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AnswerChild, AnswerRequest, AnsweredBy, AnsweredRequest, CancelDelivery, ChildThread,
    ChildWaited, DeliveryCancelled, IdempotencyKey, LaunchIdentity, LaunchThread, Launched,
    ListRequests, Prompt, ReadRequestBody, RequestBody, RequestBodyView, RequestState, RunId,
    RunRequest, RunState, RunStatus, SendChild, SendInput, SpawnChild, StopScope, StopThread,
    ThreadId, ThreadWait, ThreadWaitEnd, ThreadWaited, ThreadsWaited, WaitEnd, WaitResult,
    WaitThread, WaitThreads, WaitUntil, limits,
};

use crate::{
    environments::{LinkState, Peers},
    error::Error,
    rpc::{AgentAuthority, CallCtx, Principal},
    workspace::{
        Change, DelegatedRun, Delegation, Dispatch, Outcome, Target, TaskState, Work, Workspace,
        threads,
    },
};

/// How often owed delegations are looked over without being woken.
const SCAN: Duration = Duration::from_secs(30);
/// How long one wait for a child lasts before it is repeated.
const WAIT: Duration = Duration::from_secs(25);
/// How long one wait for all of a peer's children lasts. A child newly
/// followed joins the next, so this bounds how late its end can be seen.
const ROUND: Duration = Duration::from_secs(2);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

pub(crate) struct DispatchRequest {
    parent: ThreadId,
    request_id: Option<String>,
    title: String,
    delegation: Delegation,
    authority: Option<AgentAuthority>,
    reply: oneshot::Sender<Result<ChildThread, Error>>,
}

/// A wait for a remote child, answered by its peer's waiter once it ends.
struct Registration {
    wait: ThreadWait,
    reply: oneshot::Sender<Result<WaitResult, Error>>,
}

/// The waits a peer's waiter owes answers to, in the order they take turns.
#[derive(Default)]
struct Waiting(Vec<Registration>);

/// One `threads.wait` call's share of a peer's waits.
struct Round {
    /// The distinct waits the call carries.
    waits: Vec<ThreadWait>,
    /// How many registrations, from the front, those waits cover.
    covered: usize,
}

impl Waiting {
    const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn push(&mut self, registration: Registration) {
        self.0.push(registration);
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    /// Drops waits whose follower gave up and takes the next call's share,
    /// or `None` when no wait is left.
    fn round(&mut self) -> Option<Round> {
        self.0
            .retain(|registration| !registration.reply.is_closed());
        let mut waits: Vec<ThreadWait> = Vec::new();
        let mut covered = 0;
        for registration in &self.0 {
            let new = !waits.contains(&registration.wait);
            if new && waits.len() == limits::MAX_THREAD_WAITS {
                break;
            }
            if new {
                waits.push(registration.wait);
            }
            covered += 1;
        }
        (!waits.is_empty()).then_some(Round { waits, covered })
    }

    /// Answers the registrations whose waits `ended`, then moves the rest of
    /// `round` behind the waits it left out, so those take the next turn.
    fn answer(&mut self, ended: Vec<ThreadWaited>, round: &Round) {
        let mut covered = round.covered;
        for ThreadWaited { wait, end } in ended {
            let (done, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.0)
                .into_iter()
                .enumerate()
                .partition(|(_, registration)| registration.wait == wait);
            covered -= done.iter().filter(|(index, _)| *index < covered).count();
            self.0 = rest
                .into_iter()
                .map(|(_, registration)| registration)
                .collect();
            for (_, registration) in done {
                registration.answer(&end);
            }
        }
        let left = self.0.len();
        self.0.rotate_left(covered.min(left));
    }
}

/// The receiving ends of the owners [`Delegations::resume`] starts.
pub(crate) struct Inboxes {
    dispatch: mpsc::UnboundedReceiver<DispatchRequest>,
    waits: Vec<(String, mpsc::UnboundedReceiver<Registration>)>,
}

pub(crate) struct Delegations {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    shutdown: CancellationToken,
    dispatch: mpsc::UnboundedSender<DispatchRequest>,
    /// Each remote environment's waiter, which follows all of its children
    /// with one request.
    waiters: BTreeMap<String, mpsc::UnboundedSender<Registration>>,
}

impl std::fmt::Debug for Delegations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delegations").finish_non_exhaustive()
    }
}

impl Delegations {
    pub(crate) fn new(workspace: Arc<Workspace>, peers: Arc<Peers>) -> (Arc<Self>, Inboxes) {
        let (dispatch, inbox) = mpsc::unbounded_channel();
        let mut waiters = BTreeMap::new();
        let mut waits = Vec::new();
        for (environment, _) in peers.links() {
            let (waiter, inbox) = mpsc::unbounded_channel();
            waiters.insert(environment.to_owned(), waiter);
            waits.push((environment.to_owned(), inbox));
        }
        (
            Arc::new(Self {
                workspace,
                peers,
                shutdown: CancellationToken::new(),
                dispatch,
                waiters,
            }),
            Inboxes {
                dispatch: inbox,
                waits,
            },
        )
    }

    pub(crate) fn resume(self: &Arc<Self>, inboxes: Inboxes) -> JoinHandle<()> {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let Inboxes { dispatch, waits } = inboxes;
            let mut links = JoinSet::new();
            for (environment, link) in service.peers.links() {
                links.spawn(Arc::clone(&service).follow_link(environment.to_owned(), link));
            }
            for (environment, inbox) in waits {
                links.spawn(Arc::clone(&service).follow_peer(environment, inbox));
            }
            service.supervise(dispatch).await;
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

    /// Follows every child on `environment` with one `threads.wait` at a
    /// time, answering each registration once its wait ends. A registration
    /// whose follower gave up is dropped at the next round.
    async fn follow_peer(
        self: Arc<Self>,
        environment: String,
        mut inbox: mpsc::UnboundedReceiver<Registration>,
    ) {
        let mut waiting = Waiting::default();
        loop {
            if waiting.is_empty() {
                tokio::select! {
                    () = self.shutdown.cancelled() => return,
                    registration = inbox.recv() => match registration {
                        Some(registration) => waiting.push(registration),
                        None => return,
                    },
                }
            }
            while let Ok(registration) = inbox.try_recv() {
                waiting.push(registration);
            }
            let Some(round) = waiting.round() else {
                continue;
            };
            let call = WaitThreads {
                waits: round.waits.clone(),
                timeout_ms: millis(ROUND),
            };
            let waited = tokio::select! {
                () = self.shutdown.cancelled() => return,
                waited = self.peers.call(&environment, &call, ROUND) => waited,
            };
            match waited {
                Ok(ThreadsWaited { ended }) => waiting.answer(ended, &round),
                Err(error) => {
                    // Each follower retries on its own backoff.
                    tracing::debug!(%environment, error = %viz_rpc::Report(&error), "following children failed");
                    waiting.clear();
                }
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

    /// Starts a subagent of `parent` on a task.
    pub(crate) async fn spawn(
        self: &Arc<Self>,
        parent: ThreadId,
        input: SpawnChild,
        authority: Option<AgentAuthority>,
    ) -> Result<ChildThread, Error> {
        let environment = input
            .environment
            .unwrap_or_else(|| self.peers.local.clone());
        if environment != self.peers.local && self.peers.get(&environment).is_none() {
            return Err(Error::invalid(format!("unknown environment {environment}")));
        }
        let delegation = Delegation {
            text: input.text,
            target: Target::Spawn {
                environment,
                placement: input.placement,
                worktree: input.worktree,
                harness: input.harness,
                model: input.model,
                thinking: input.thinking,
            },
        };
        self.delegate(parent, delegation, input.title, input.request_id, authority)
            .await
    }

    /// Gives `parent`'s subagent another task.
    pub(crate) async fn send(
        self: &Arc<Self>,
        parent: ThreadId,
        input: SendChild,
        authority: Option<AgentAuthority>,
    ) -> Result<ChildThread, Error> {
        let delegation = Delegation {
            text: input.text,
            target: Target::FollowUp(input.thread),
        };
        self.delegate(parent, delegation, input.title, input.request_id, authority)
            .await
    }

    /// Delegates a task from `parent`. The first delivery happens here, so a
    /// task its environment refuses outright fails this call and is not
    /// recorded; one that cannot reach its environment yet is retried.
    #[expect(
        clippy::too_many_arguments,
        reason = "a dispatch carries its route, label, idempotency, and agent authority"
    )]
    async fn delegate(
        self: &Arc<Self>,
        parent: ThreadId,
        delegation: Delegation,
        title: Option<String>,
        request_id: Option<IdempotencyKey>,
        authority: Option<AgentAuthority>,
    ) -> Result<ChildThread, Error> {
        if delegation.text.trim().is_empty() {
            return Err(Error::invalid("a task needs text"));
        }
        let title = match title.as_deref().map(str::trim) {
            Some(title) if (1..=200).contains(&title.chars().count()) => title.to_owned(),
            Some(_) => return Err(Error::invalid("a task title must have 1 to 200 characters")),
            None => threads::from_prompt(&delegation.text),
        };
        let (reply, result) = oneshot::channel();
        let request = DispatchRequest {
            parent,
            request_id: request_id.map(|key| key.as_str().to_owned()),
            title,
            delegation,
            authority,
            reply,
        };
        if self.dispatch.send(request).is_err() {
            return Err(Error::unavailable("delegation supervisor stopped"));
        }
        result.await.map_err(|error| {
            Error::unavailable(format!("delegation supervisor stopped: {error}"))
        })?
    }

    async fn begin(
        self: &Arc<Self>,
        delivery: DelegatedRun,
        input: Delegation,
        authority: Option<AgentAuthority>,
    ) -> Result<ChildThread, Error> {
        let id = delivery.id;
        let started = match self.launch(&delivery, &input, authority).await {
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
        authority: Option<AgentAuthority>,
    ) -> Result<ChildThread, Error> {
        let task = self.workspace.cancel_child(id, parent, authority).await?;
        Ok(self.wire(&task))
    }

    /// Records and drives tasks. It subscribes before its first scan, and a
    /// commit naming a task without a driver, or missed changes, scan again.
    #[expect(
        clippy::too_many_lines,
        reason = "one supervisor loop reads dispatch, driver, settle, and close transitions together"
    )]
    async fn supervise(self: Arc<Self>, mut inbox: mpsc::UnboundedReceiver<DispatchRequest>) {
        let mut changes = self.workspace.subscribe();
        let mut active = HashSet::new();
        let mut drivers = JoinSet::new();
        let mut scan = time::interval(SCAN);
        scan.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                Some(request) = inbox.recv() => {
                    let DispatchRequest {
                        parent,
                        request_id,
                        title,
                        delegation,
                        authority,
                        reply,
                    } = request;
                    match self
                        .workspace
                        .record_delegation(parent, request_id, title, delegation, authority)
                        .await
                    {
                        Ok(crate::workspace::RecordedDelegation::New { task, input }) => {
                            let id = task.id;
                            active.insert(id);
                            let service = Arc::clone(&self);
                            drivers.spawn(async move {
                                let started = service.begin(task, input, authority).await;
                                drop(reply.send(started));
                                service.drive(id).await;
                                id
                            });
                        }
                        Ok(crate::workspace::RecordedDelegation::Existing(task)) => {
                            drop(reply.send(Ok(self.wire(&task))));
                        }
                        Err(error) => drop(reply.send(Err(error))),
                    }
                }
                Some(done) = drivers.join_next() => {
                    active.remove(&done.expect("delegation driver panicked"));
                }
                change = changes.recv() => {
                    let undriven = match change {
                        Ok(Change::Committed(batch)) => batch.work.iter().any(|work| {
                            matches!(work, Work::Delegation(id) if !active.contains(id))
                        }),
                        Ok(Change::Harnesses) => false,
                        Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Err(broadcast::error::RecvError::Closed) => break,
                    };
                    if undriven {
                        self.resume_drivers(&mut active, &mut drivers).await;
                    }
                }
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
                    if !active.insert(task.id) {
                        continue;
                    }
                    let service = Arc::clone(self);
                    drivers.spawn(async move {
                        service.drive(task.id).await;
                        task.id
                    });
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
        // Subscribed before the read, so a stop committed after it still
        // interrupts the wait in `follow`.
        let mut changes = self.workspace.subscribe();
        let Some(task) = self.workspace.delegation(id).await? else {
            return Ok(true);
        };
        let configured =
            task.environment == self.peers.local || self.peers.get(&task.environment).is_some();
        match &task.state {
            TaskState::Ended(_) => return Ok(true),
            _ if !configured => self.abandon(&task).await?,
            TaskState::Pending { input, dispatch } => {
                self.dispatch(&task, input, *dispatch).await?;
            }
            TaskState::Running => self.follow(&task, &mut changes).await?,
        }
        Ok(false)
    }

    /// Settles a task whose environment is no longer configured.
    async fn abandon(&self, task: &DelegatedRun) -> Result<(), Error> {
        let may_have_arrived = matches!(
            task.state,
            TaskState::Running
                | TaskState::Pending {
                    dispatch: Dispatch::PossiblyReceived,
                    ..
                }
        );
        if task.stop && may_have_arrived {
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
        self.settle(task.id, outcome).await
    }

    /// Delivers a task not yet acknowledged, or, once it is stopped, decides
    /// its delivery: one never sent is cancelled here, and one that may have
    /// arrived is fenced on its environment, or followed as the delivery
    /// accepted there first.
    async fn dispatch(
        &self,
        task: &DelegatedRun,
        input: &Delegation,
        dispatch: Dispatch,
    ) -> Result<(), Error> {
        if task.stop {
            return match dispatch {
                Dispatch::Unsent => {
                    self.settle(task.id, Outcome::of(RunStatus::Cancelled))
                        .await
                }
                Dispatch::PossiblyReceived => match self.cancel_delivery(task).await? {
                    DeliveryCancelled::Fenced => {
                        self.settle(task.id, Outcome::of(RunStatus::Cancelled))
                            .await
                    }
                    DeliveryCancelled::Accepted { launched } => {
                        self.workspace.delegation_started(task.id, launched).await
                    }
                },
            };
        }
        match self.launch(task, input, None).await {
            Ok(Some(child)) => self.workspace.delegation_started(task.id, child).await,
            Ok(None) => Ok(()),
            Err(error) if error.rejected() => {
                self.settle(task.id, Outcome::failed(viz_rpc::report(&error)))
                    .await
            }
            Err(error) => Err(error),
        }
    }

    /// Follows a delivered task's child until it is idle, or, once the task
    /// is stopped, until the run its delivery queued ends.
    async fn follow(
        &self,
        task: &DelegatedRun,
        changes: &mut broadcast::Receiver<Change>,
    ) -> Result<(), Error> {
        // A stop is re-sent on every step until the run is seen to end, so it
        // survives a partition and a restart.
        if task.stop {
            self.stop_child(task).await?;
        }
        // A task is its child's work, not one run: input sent to a busy child
        // steers its turn and carries the work on in a run of its own.
        let run = task.run.filter(|_| task.stop);
        let this_task = [Work::Delegation(task.id)];
        let waited = tokio::select! {
            waited = self.wait(&task.environment, task.child, run) => waited,
            () = Change::next_touching(changes, &this_task), if !task.stop => return Ok(()),
        };
        match waited {
            // A question does not settle the task; follow it again.
            Ok(WaitResult {
                end: WaitEnd::TimedOut | WaitEnd::Question(_),
                ..
            }) => Ok(()),
            Ok(waited) => {
                let outcome = Outcome::from_run(task.stop, waited.run.map(|run| run.state));
                self.settle(task.id, outcome).await
            }
            Err(error) if error.rejected() => {
                self.settle(
                    task.id,
                    Outcome::failed(format!(
                        "its child thread is gone: {}",
                        viz_rpc::report(&error)
                    )),
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    async fn settle(&self, id: RunId, outcome: Outcome) -> Result<(), Error> {
        self.workspace.delegation_finished(id, outcome).await
    }

    /// Launches the task's child, or gives the task to its earlier child.
    async fn launch(
        &self,
        task: &DelegatedRun,
        input: &Delegation,
        authority: Option<AgentAuthority>,
    ) -> Result<Option<Launched>, Error> {
        let prompt = Prompt::new(input.text.clone());
        let key = task.delivery_key()?;
        match &input.target {
            Target::FollowUp(child) => self.follow_up(task, *child, prompt, key, authority).await,
            Target::Spawn {
                placement,
                worktree,
                harness,
                model,
                thinking,
                ..
            } => {
                let launch = LaunchThread {
                    identity: LaunchIdentity::Preallocated {
                        child: task.child,
                        parent: task.parent,
                        request_id: key,
                    },
                    title: Some(task.title.clone()),
                    prompt: Some(prompt),
                    placement: placement.clone(),
                    worktree: worktree.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    thinking: thinking.clone(),
                    ..LaunchThread::default()
                };
                self.launch_spawn(task, launch, authority).await
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a follow-up carries its task, target, frozen prompt, key, and authority"
    )]
    async fn follow_up(
        &self,
        task: &DelegatedRun,
        child: ThreadId,
        prompt: Prompt,
        key: IdempotencyKey,
        authority: Option<AgentAuthority>,
    ) -> Result<Option<Launched>, Error> {
        let send = SendInput {
            thread: child,
            prompt: Some(prompt),
            request_id: Some(key),
        };
        let prepare = || self.workspace.begin_delivery(task.id);
        let delivery = if task.environment == self.peers.local {
            if !prepare().await? {
                return Ok(None);
            }
            self.workspace.require_child(task.parent, child).await?;
            let ctx = authority.map_or_else(
                || CallCtx::operator(Principal::Local),
                |authority| CallCtx::operator(Principal::Local).carrying(authority),
            );
            Some(self.workspace.send(&ctx, send).await?)
        } else {
            self.peers
                .call_prepared(&task.environment, &send, Duration::ZERO, prepare())
                .await?
        };
        Ok(delivery.map(|delivery| Launched {
            thread: child,
            run: Some(delivery.run),
        }))
    }

    async fn launch_spawn(
        &self,
        task: &DelegatedRun,
        launch: LaunchThread,
        authority: Option<AgentAuthority>,
    ) -> Result<Option<Launched>, Error> {
        let prepare = || self.workspace.begin_delivery(task.id);
        if task.environment == self.peers.local {
            if !prepare().await? {
                return Ok(None);
            }
            let ctx = authority.map_or_else(
                || CallCtx::operator(Principal::Local),
                |authority| CallCtx::operator(Principal::Local).carrying(authority),
            );
            self.workspace.launch(ctx, launch).await.map(Some)
        } else {
            self.peers
                .call_prepared(&task.environment, &launch, Duration::ZERO, prepare())
                .await
        }
    }

    /// Waits for `run` to end, or without one for the child to go idle; the
    /// result is that run, or the child's latest.
    async fn wait(
        &self,
        environment: &str,
        thread: ThreadId,
        run: Option<RunId>,
    ) -> Result<WaitResult, Error> {
        if environment == self.peers.local {
            self.workspace
                .wait_run(thread, run, WaitUntil::Done, WAIT)
                .await
        } else {
            let waiter = self
                .waiters
                .get(environment)
                .ok_or_else(|| Error::unavailable(format!("unknown environment {environment}")))?;
            let (reply, ended) = oneshot::channel();
            let wait = ThreadWait { thread, run };
            waiter
                .send(Registration { wait, reply })
                .map_err(|_closed| Error::unavailable("delegations are shutting down"))?;
            ended.await.map_err(|_dropped| {
                Error::unavailable(format!("following children on {environment} failed"))
            })?
        }
    }

    /// Task `run` of child `id`, else its latest. A thread `caller` sees only
    /// the tasks it delegated; the operator sees every task.
    async fn task(
        &self,
        caller: Option<ThreadId>,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<DelegatedRun, Error> {
        self.workspace
            .child(id, run)
            .await?
            .filter(|task| caller.is_none_or(|caller| caller == task.parent))
            .ok_or(Error::NoChild(id))
    }

    pub(crate) async fn read(
        &self,
        caller: Option<ThreadId>,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<ChildThread, Error> {
        Ok(self.wire(&self.task(caller, id, run).await?))
    }

    /// A task whose child has started.
    async fn child(
        &self,
        caller: Option<ThreadId>,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<(DelegatedRun, ThreadId), Error> {
        let task = self.task(caller, id, run).await?;
        if !task.started {
            return Err(Error::invalid(format!("child thread {id} has not started")));
        }
        Ok((task, id))
    }

    /// The question the task's child is waiting on, read from wherever it
    /// runs, its body inline.
    pub(crate) async fn question(
        &self,
        caller: Option<ThreadId>,
        id: ThreadId,
        run: Option<RunId>,
    ) -> Result<Option<RunRequest<RequestBody>>, Error> {
        let (task, thread) = self.child(caller, id, run).await?;
        if task.environment == self.peers.local {
            return self.workspace.delegated_question(thread, task.run).await;
        }
        let Some(question) = self.open_question(&task, thread).await? else {
            return Ok(None);
        };
        let RunRequest {
            id,
            thread,
            run,
            created_at,
            state,
            body,
        } = question;
        let body = match body {
            RequestBodyView::Inline(body) => body,
            RequestBodyView::Deferred { .. } => {
                let read = ReadRequestBody {
                    thread,
                    request: id,
                    max_bytes: limits::REQUEST_BODY_BYTES as u64,
                };
                self.peers
                    .call(&task.environment, &read, Duration::ZERO)
                    .await?
            }
        };
        Ok(Some(RunRequest {
            id,
            thread,
            run,
            created_at,
            state,
            body,
        }))
    }

    /// Waits for subagent `thread`'s task to end, following it from `run`
    /// across steering, or for its child to ask a question.
    pub(crate) async fn wait_child(
        &self,
        caller: Option<ThreadId>,
        thread: ThreadId,
        mut run: Option<RunId>,
        timeout: Duration,
    ) -> Result<ChildWaited, Error> {
        self.task(caller, thread, run).await?;
        let deadline = time::Instant::now() + timeout;
        let mut changes = self.workspace.subscribe();
        // A local child's questions arrive as its own changes. A remote
        // child's are read after its environment reports one, and once it
        // reports the work done, the task's settlement arrives here.
        let mut ask = true;
        let mut following = true;
        loop {
            let delegation = self
                .workspace
                .child(thread, run)
                .await?
                .ok_or(Error::NoChild(thread))?;
            let task = self.wire(&delegation);
            run = task.run;
            if task.status.is_settled() {
                return Ok(ChildWaited {
                    task,
                    end: WaitEnd::Done,
                });
            }
            let live = task.started && task.reachable;
            if ask
                && live
                && let Some(request) = self.open_question(&delegation, thread).await?
            {
                return Ok(ChildWaited {
                    task,
                    end: WaitEnd::Question(request),
                });
            }
            if time::Instant::now() >= deadline || self.shutdown.is_cancelled() {
                return Ok(ChildWaited {
                    task,
                    end: WaitEnd::TimedOut,
                });
            }
            let remote = live && task.environment != self.peers.local;
            ask = !remote;
            let watched = [Work::Thread(thread), Work::Delegation(delegation.id)];
            tokio::select! {
                () = time::sleep_until(deadline) => {}
                () = self.shutdown.cancelled() => {}
                () = Change::next_touching(&mut changes, &watched) => {}
                waited = self.remote_asked(&task, deadline), if remote && following => {
                    ask = matches!(waited, Ok(WaitEnd::Question(_)));
                    following = matches!(waited, Ok(WaitEnd::Question(_) | WaitEnd::TimedOut));
                }
            }
        }
    }

    /// Waits on a remote child's environment until its work ends or asks a
    /// question, at most until `deadline`.
    async fn remote_asked(
        &self,
        task: &ChildThread,
        deadline: time::Instant,
    ) -> Result<WaitEnd, Error> {
        let timeout = deadline
            .saturating_duration_since(time::Instant::now())
            .min(WAIT);
        let wait = WaitThread {
            thread: task.id,
            run: task.run,
            until: WaitUntil::DoneOrQuestion,
            timeout_ms: Some(millis(timeout)),
        };
        Ok(self
            .peers
            .call(&task.environment, &wait, timeout)
            .await?
            .end)
    }

    /// The oldest question open on the task's run, its body as a page
    /// carries it.
    async fn open_question(
        &self,
        task: &DelegatedRun,
        thread: ThreadId,
    ) -> Result<Option<RunRequest>, Error> {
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

    /// Answers the task's child as `parent`, which must have delegated it.
    pub(crate) async fn answer(
        &self,
        parent: ThreadId,
        input: AnswerChild,
        authority: Option<AgentAuthority>,
    ) -> Result<AnsweredRequest, Error> {
        let (task, thread) = self.child(Some(parent), input.thread, None).await?;
        let answer = AnswerRequest {
            thread,
            request: input.request,
            answer: input.answer,
            on_behalf_of: Some(task.parent),
        };
        if task.environment == self.peers.local {
            self.workspace
                .answer(answer, AnsweredBy::Agent(task.parent), None, authority)
                .await
        } else {
            if let Some(authority) = authority {
                self.workspace
                    .db
                    .read(async move |db| authority.authorize(db).await)
                    .await?;
            }
            self.peers
                .call(&task.environment, &answer, Duration::ZERO)
                .await
        }
    }

    /// Tells a cancelled task's child to stop the run its delivery queued,
    /// leaving work delivered by others alone. A child or run that is gone
    /// has nothing left to stop; the wait that follows reports it.
    async fn stop_child(&self, task: &DelegatedRun) -> Result<(), Error> {
        let scope = task
            .run
            .map_or(StopScope::All, |run| StopScope::Run { run });
        let stop = StopThread {
            thread: task.child,
            scope,
        };
        let result = if task.environment == self.peers.local {
            self.workspace.stop(stop).await
        } else {
            self.peers
                .call(&task.environment, &stop, Duration::ZERO)
                .await
        };
        match result {
            Err(error) if error.rejected() => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Ok(()),
        }
    }

    /// Decides a delivery that may have reached the task's environment: it is
    /// fenced there unless it was accepted first. Repeating it after a lost
    /// reply repeats the same decision.
    async fn cancel_delivery(&self, task: &DelegatedRun) -> Result<DeliveryCancelled, Error> {
        let cancel = CancelDelivery {
            thread: task.child,
            request_id: task.delivery_key()?,
        };
        if task.environment == self.peers.local {
            self.workspace
                .cancel_delivery(&CallCtx::operator(Principal::Local), cancel)
                .await
        } else {
            self.peers
                .call(&task.environment, &cancel, Duration::ZERO)
                .await
        }
    }
}

impl DelegatedRun {
    fn delivery_key(&self) -> Result<IdempotencyKey, Error> {
        IdempotencyKey::try_from(self.id.to_string())
            .map_err(|error| Error::corrupt(error.to_string()))
    }
}

impl Registration {
    /// Answers the follower with how its wait ended on the peer.
    fn answer(self, end: &ThreadWaitEnd) {
        let result = match end {
            ThreadWaitEnd::Done(run) => Ok(WaitResult {
                run: run.clone(),
                end: WaitEnd::Done,
            }),
            ThreadWaitEnd::Failed(error) => {
                Err(crate::wire::peer_error(error.code, &error.message))
            }
        };
        // A follower that stopped waiting no longer needs the answer.
        drop(self.reply.send(result));
    }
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

/// A duration as the milliseconds a wait request carries.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
