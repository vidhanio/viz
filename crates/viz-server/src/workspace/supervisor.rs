//! The supervisor routes commands. Each thread task owns its session and
//! interprets committed run controls and answers while driving ACP.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
    time::Duration,
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use viz_acp::{ClientRequest, TerminalAccess};
use viz_protocol::{
    HarnessRequestId, OptionChange, RunId, RunStatus, SessionNotice, ThreadId, WorkItem,
};

use super::{
    Change, Work, Workspace,
    requests::Replies,
    runs::{self, BoundAttempt, Configuration, ConfigurationRun, ControlRun, Pending, SwitchRun},
    sessions::{self, PresenceUpdate, SessionSlot},
    threads,
};
use crate::{
    acp::Housekeeping,
    error::Error,
    workspace::{runs::Settlement, runtime::FinishFailure},
};

pub(super) enum ThreadMsg {
    /// Durable work for the thread may be ready: reread it.
    Wake,
    Rebind {
        before: Box<threads::Binding>,
        after: threads::Checkout,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    CancelWork {
        item: WorkItem,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Housekeep(Box<threads::Binding>, Housekeeping),
    Close(oneshot::Sender<()>),
}

type RunReply = oneshot::Sender<Result<(), Error>>;

/// A cancelled caller or failed write must release its reply channel even
/// when there will be no run outcome.
struct RunWaiter<'a> {
    workspace: &'a Workspace,
    run: RunId,
}

impl Drop for RunWaiter<'_> {
    fn drop(&mut self) {
        drop(
            self.workspace
                .supervisor
                .send(SupervisorMsg::ForgetRun(self.run)),
        );
    }
}

type Inbox = mpsc::UnboundedReceiver<ThreadMsg>;
type Sender = mpsc::UnboundedSender<ThreadMsg>;

/// A thread held quiescent: its task and session are closed, and no task
/// starts for it until every hold on it drops. Dropping the hold rescans, so
/// work still queued for the thread (as when a deletion is refused) resumes.
pub(super) struct ThreadHold {
    supervisor: mpsc::UnboundedSender<SupervisorMsg>,
    thread: ThreadId,
}

impl Drop for ThreadHold {
    fn drop(&mut self) {
        drop(self.supervisor.send(SupervisorMsg::Release(self.thread)));
    }
}

pub(super) enum SupervisorMsg {
    AwaitRun(RunId, RunReply),
    ForgetRun(RunId),
    Settled(RunId, Result<(), Error>),
    Forward(ThreadId, ThreadMsg),
    /// Closes the thread's task and holds it quiescent; replies once closed.
    Quiesce(ThreadId, oneshot::Sender<()>),
    /// Drops one [`ThreadHold`] on the thread.
    Release(ThreadId),
    Exited(ThreadId, Inbox, Option<oneshot::Sender<()>>),
    Shutdown,
}

/// The supervisor task's state: each live thread task's mailbox, the
/// threads held quiescent with how many holds each has, and the callers
/// waiting for a control run's outcome.
struct Supervisor {
    tasks: HashMap<ThreadId, Sender>,
    held: HashMap<ThreadId, usize>,
    callers: HashMap<RunId, RunReply>,
}

/// What the supervisor loop does after one message.
enum Next {
    Continue,
    /// Rescan every thread with durable work.
    Rescan,
    Stop,
}

impl Supervisor {
    /// Delivers `message` to the thread's task, starting one if none runs.
    /// Nothing starts once the workspace is closing.
    fn forward(&mut self, ws: &Arc<Workspace>, thread: ThreadId, message: ThreadMsg) {
        if ws.closing.is_cancelled() {
            return;
        }
        if self.held.contains_key(&thread) && !matches!(message, ThreadMsg::Close(_)) {
            Self::refuse_held(message);
            return;
        }
        let message = match self.tasks.get(&thread) {
            Some(sender) => match sender.send(message) {
                Ok(()) => return,
                Err(error) => error.0,
            },
            None => message,
        };
        if let ThreadMsg::Close(reply) = message {
            if reply.send(()).is_err() {
                tracing::debug!("thread close caller stopped waiting");
            }
            return;
        }
        if let ThreadMsg::CancelWork { reply, .. } = message {
            drop(reply.send(Err(Error::unavailable("thread has no active session"))));
            return;
        }
        let (send, inbox) = mpsc::unbounded_channel();
        send.send(message).expect("new thread mailbox");
        self.tasks.insert(thread, send);
        ws.spawn_thread(thread, inbox);
    }

    /// Wakes every live task and every thread with durable work. Returns
    /// when to scan again if the read failed.
    async fn scan(&mut self, ws: &Arc<Workspace>) -> Option<Instant> {
        match ws.db.read(async |db| threads::with_work(db).await).await {
            Ok(threads) => {
                let live: Vec<_> = self.tasks.keys().copied().collect();
                for thread in live.into_iter().chain(threads) {
                    self.forward(ws, thread, ThreadMsg::Wake);
                }
                None
            }
            Err(error) => {
                tracing::error!(error = %viz_rpc::Report(&error), "scanning threads for work");
                Some(Instant::now() + Duration::from_secs(1))
            }
        }
    }

    /// The supervisor alone can send to a task's mailbox, so the returned
    /// mailbox holds every message sent between the idle decision and exit.
    fn exited(
        &mut self,
        ws: &Arc<Workspace>,
        thread: ThreadId,
        mut inbox: Inbox,
        closed: Option<oneshot::Sender<()>>,
    ) {
        if self.held.contains_key(&thread) {
            self.tasks.remove(&thread);
            while let Ok(message) = inbox.try_recv() {
                Self::refuse_held(message);
            }
        } else if inbox.is_empty() || ws.closing.is_cancelled() {
            self.tasks.remove(&thread);
        } else {
            ws.spawn_thread(thread, inbox);
        }
        if let Some(reply) = closed
            && reply.send(()).is_err()
        {
            tracing::debug!("thread exit caller stopped waiting");
        }
    }
}

impl Supervisor {
    fn handle(&mut self, ws: &Arc<Workspace>, message: SupervisorMsg) -> Next {
        match message {
            SupervisorMsg::Shutdown => return Next::Stop,
            SupervisorMsg::AwaitRun(run, reply) => {
                self.callers.insert(run, reply);
            }
            SupervisorMsg::ForgetRun(run) => {
                self.callers.remove(&run);
            }
            SupervisorMsg::Settled(run, result) => {
                if let Some(reply) = self.callers.remove(&run) {
                    drop(reply.send(result));
                } else if let Err(error) = result {
                    tracing::warn!(%run, error = %viz_rpc::Report(&error), "applying a configuration");
                }
            }
            SupervisorMsg::Forward(thread, message) => self.forward(ws, thread, message),
            SupervisorMsg::Quiesce(thread, closed) => self.quiesce(ws, thread, closed),
            // A close may have cut short work the thread still has queued;
            // the scan restarts its task.
            SupervisorMsg::Release(thread) if self.release(thread) => return Next::Rescan,
            SupervisorMsg::Release(_) => {}
            SupervisorMsg::Exited(thread, inbox, closed) => self.exited(ws, thread, inbox, closed),
        }
        Next::Continue
    }

    /// Answers a message for a held thread without starting its task: a
    /// close is already done, and anything else finds no session.
    fn refuse_held(message: ThreadMsg) {
        match message {
            ThreadMsg::Close(reply) => drop(reply.send(())),
            ThreadMsg::CancelWork { reply, .. } => {
                drop(reply.send(Err(Error::unavailable("thread has no active session"))));
            }
            ThreadMsg::Rebind { reply, .. } => {
                drop(reply.send(Err(Error::unavailable("the thread is being deleted"))));
            }
            ThreadMsg::Wake | ThreadMsg::Housekeep(..) => {}
        }
    }

    /// Holds `thread` quiescent and closes its task, replying on `closed`
    /// once it has stopped.
    fn quiesce(&mut self, ws: &Arc<Workspace>, thread: ThreadId, closed: oneshot::Sender<()>) {
        *self.held.entry(thread).or_default() += 1;
        self.forward(ws, thread, ThreadMsg::Close(closed));
    }

    /// Drops one hold on `thread`. Returns whether it is no longer held, so
    /// work it still has must be rescanned.
    fn release(&mut self, thread: ThreadId) -> bool {
        let Some(holds) = self.held.get_mut(&thread) else {
            return false;
        };
        *holds -= 1;
        if *holds > 0 {
            return false;
        }
        self.held.remove(&thread);
        true
    }
}

pub(super) struct ThreadInbox {
    inbox: Inbox,
    events: mpsc::Receiver<ClientRequest>,
    notices: mpsc::Receiver<SessionNotice>,
    control: watch::Receiver<Option<viz_acp::SessionControl>>,
    deferred: VecDeque<ThreadMsg>,
    closed: Option<oneshot::Sender<()>>,
    lifetime: CancellationToken,
}

pub(super) struct Turn {
    pub(super) run: RunId,
    /// The bound attempt this turn was claimed under: set once, before the
    /// turn drives any output or settlement.
    attempt: Option<BoundAttempt>,
    pub(super) cancel: CancellationToken,
    pub(super) steer: CancellationToken,
    pub(super) unresolved: Vec<HarnessRequestId>,
}

impl Turn {
    pub(super) fn new(run: RunId, lifetime: &CancellationToken) -> Self {
        Self {
            run,
            attempt: None,
            cancel: lifetime.child_token(),
            steer: CancellationToken::new(),
            unresolved: Vec::new(),
        }
    }

    /// Binds this turn to the attempt its run was claimed as.
    pub(super) fn bind(&mut self, attempt: BoundAttempt) {
        assert_eq!(attempt.run, self.run, "a turn binds its own run's attempt");
        let unbound = self.attempt.replace(attempt);
        assert!(unbound.is_none(), "a turn binds its attempt once");
    }

    /// The attempt the turn's output and settlement commit to.
    pub(super) const fn attempt(&self) -> BoundAttempt {
        self.attempt
            .expect("a turn is bound before it drives output or settlement")
    }
}

impl ThreadInbox {
    fn close(&mut self, reply: oneshot::Sender<()>) {
        self.lifetime.cancel();
        self.closed = Some(reply);
    }

    /// Drive the ACP effect in the same task that owns its reply channels.
    /// Read once before starting the effect and again for every committed wake.
    pub(super) async fn drive<T>(
        &mut self,
        ws: &Workspace,
        thread: ThreadId,
        turn: Option<&Turn>,
        effect: impl Future<Output = T>,
    ) -> (T, Vec<HarnessRequestId>) {
        let mut replies = Replies::default();
        let mut wake = turn.is_some();
        tokio::pin!(effect);
        loop {
            if let Some(turn) = turn
                && std::mem::take(&mut wake)
                && let Err(error) = Self::apply_controls(ws, thread, turn, &mut replies).await
            {
                tracing::error!(%thread, error = %viz_rpc::Report(&error), "applying thread effects");
                turn.cancel.cancel();
            }
            let retry = replies.next_retry();
            tokio::select! {
                biased;
                message = self.inbox.recv(), if !self.lifetime.is_cancelled() => {
                    self.handle_drive_message(ws, message, &mut wake);
                }
                result = &mut effect => {
                    // A wake during an idle effect may supersede its snapshot.
                    if wake {
                        self.deferred.push_back(ThreadMsg::Wake);
                    }
                    return (result, replies.into_ids());
                }
                Some(request) = self.events.recv() => {
                    if let Some(turn) = turn
                        && !turn.cancel.is_cancelled() && !turn.steer.is_cancelled()
                        && !request.reply.is_closed()
                    {
                        match ws.admit_request(thread, turn.run, request.body).await {
                            Ok(Some(id)) => replies.insert(id, request.reply),
                            Ok(None) => {}
                            Err(error) => tracing::error!(%thread, error = %viz_rpc::Report(&error), "recording a harness request"),
                        }
                    }
                }
                Some(notice) = self.notices.recv() => {
                    ws.db.publish_notice(thread, notice);
                }
                id = replies.closed() => replies.withdraw(ws, thread, id).await,
                () = sleep_until(retry.map_or_else(Instant::now, |(_, at)| at)), if retry.is_some() => {
                    if let Some((id, _)) = retry {
                        replies.withdraw(ws, thread, id).await;
                    }
                }
            }
        }
    }

    fn handle_drive_message(
        &mut self,
        ws: &Workspace,
        message: Option<ThreadMsg>,
        wake: &mut bool,
    ) {
        match message {
            Some(ThreadMsg::Wake) => *wake = true,
            Some(ThreadMsg::Close(reply)) => self.close(reply),
            Some(ThreadMsg::CancelWork { item, reply }) => {
                let control = self.control.borrow().clone();
                ws.jobs.spawn(async move {
                    let result = cancel_work_with_control(control, &item).await;
                    drop(reply.send(result));
                });
            }
            Some(message) => self.deferred.push_back(message),
            None => self.lifetime.cancel(),
        }
    }

    async fn apply_controls(
        ws: &Workspace,
        thread: ThreadId,
        turn: &Turn,
        replies: &mut Replies,
    ) -> Result<(), Error> {
        let run = turn.run;
        let (stop, steer) = ws
            .db
            .read(async move |db| {
                let running = runs::status(db, thread, run).await? == Some(RunStatus::Running);
                Ok((
                    !running || runs::stop_requested(db, run).await?,
                    running && runs::steer_requested(db, run).await?,
                ))
            })
            .await?;
        replies.deliver(ws, thread).await?;
        if stop {
            turn.cancel.cancel();
        } else if steer {
            turn.steer.cancel();
        }
        Ok(())
    }

    pub(super) const fn lifetime(&self) -> &CancellationToken {
        &self.lifetime
    }
}

pub(super) fn supervisor_closed() -> Error {
    Error::unavailable("thread supervisor stopped")
}

/// Cancels `item` on the live session, if the harness currently lets the
/// user cancel it.
async fn cancel_work_with_control(
    control: Option<viz_acp::SessionControl>,
    item: &WorkItem,
) -> Result<(), Error> {
    let Some(control) = control.filter(|ctrl| !ctrl.is_closed()) else {
        return Err(Error::unavailable("thread has no active session"));
    };
    let Ok(snapshot) = control.snapshot().await else {
        return Err(Error::unavailable("thread has no active session"));
    };
    let cancellable = match item {
        WorkItem::Subagent { session_id } => {
            let Some(subagent) = snapshot
                .subagents
                .iter()
                .find(|subagent| subagent.session_id == *session_id)
            else {
                return Err(Error::invalid(format!(
                    "unknown subagent session {session_id}"
                )));
            };
            subagent.can_cancel
        }
        WorkItem::Terminal { .. } | WorkItem::ToolCall { .. } => {
            snapshot.work.cancellable.contains(item)
        }
    };
    if !cancellable {
        return Err(Error::invalid(format!("{item:?} cannot be cancelled")));
    }
    control.cancel_work(&snapshot.session_id, item).await?;
    Ok(())
}

impl Workspace {
    /// Closes `thread`'s task and session and keeps them closed until the
    /// returned hold drops, so nothing restarts its harness meanwhile.
    pub(super) async fn quiesce(&self, thread: ThreadId) -> Result<ThreadHold, Error> {
        let (reply, closed) = oneshot::channel();
        self.supervisor
            .send(SupervisorMsg::Quiesce(thread, reply))
            .map_err(|error| {
                tracing::debug!(%error, "the thread supervisor stopped before closing a thread");
                supervisor_closed()
            })?;
        let hold = ThreadHold {
            supervisor: self.supervisor.clone(),
            thread,
        };
        closed.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before closing a thread");
            supervisor_closed()
        })?;
        Ok(hold)
    }

    pub(super) fn post(&self, thread: ThreadId, message: ThreadMsg) {
        drop(
            self.supervisor
                .send(SupervisorMsg::Forward(thread, message)),
        );
    }

    /// Routes messages to thread tasks, and wakes each thread a commit names
    /// work for. It subscribes before it scans, and scans again after
    /// missing changes, so no committed work waits on a lost notification.
    pub(super) async fn supervise(
        workspace: Weak<Self>,
        mut inbox: mpsc::UnboundedReceiver<SupervisorMsg>,
        mut changes: broadcast::Receiver<Change>,
    ) {
        let mut supervisor = Supervisor {
            tasks: HashMap::new(),
            held: HashMap::new(),
            callers: HashMap::new(),
        };
        let mut scan = Some(Instant::now());
        loop {
            tokio::select! {
                biased;
                message = inbox.recv() => {
                    let (Some(message), Some(ws)) = (message, workspace.upgrade()) else { break };
                    match supervisor.handle(&ws, message) {
                        Next::Continue => {}
                        Next::Rescan => scan = Some(Instant::now()),
                        Next::Stop => break,
                    }
                }
                change = changes.recv() => {
                    let Some(ws) = workspace.upgrade() else { break };
                    match change {
                        Ok(Change::Committed(batch)) => {
                            for work in batch.work.iter() {
                                if let Work::Thread(thread) = *work {
                                    supervisor.forward(&ws, thread, ThreadMsg::Wake);
                                }
                            }
                        }
                        Ok(Change::Harnesses) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => scan = Some(Instant::now()),
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                () = sleep_until(scan.unwrap_or_else(Instant::now)), if scan.is_some() => {
                    let Some(ws) = workspace.upgrade() else { break };
                    scan = supervisor.scan(&ws).await;
                }
            }
        }
    }

    fn spawn_thread(self: &Arc<Self>, thread: ThreadId, inbox: Inbox) {
        let ws = Arc::clone(self);
        self.jobs.spawn(async move {
            let (requests, events) = mpsc::channel(32);
            let (notices_tx, notices) = mpsc::channel(32);
            let (slot, control) = SessionSlot::new(viz_acp::ClientEvents {
                requests: Some(requests),
                notices: Some(notices_tx),
                terminals: TerminalAccess::Local,
                tools: Some(ws.tools.host()),
            });
            let mailbox = ThreadInbox {
                inbox,
                events,
                notices,
                control,
                deferred: VecDeque::new(),
                closed: None,
                lifetime: ws.closing.child_token(),
            };
            let mailbox = ws.thread_task(thread, slot, mailbox).await;
            drop(
                ws.supervisor
                    .send(SupervisorMsg::Exited(thread, mailbox.inbox, mailbox.closed)),
            );
        });
    }

    pub(crate) async fn shutdown(&self) {
        self.closing.cancel();
        drop(self.supervisor.send(SupervisorMsg::Shutdown));
        self.jobs.close();
        self.harness_processes.shutdown().await;
        self.jobs.wait().await;
        self.db.shutdown().await;
    }

    /// Accepts a configuration change as an ordered run in the thread's FIFO.
    /// An idle caller waits for it to apply; a busy caller acknowledges at
    /// commit.
    pub(crate) async fn configure(
        self: &Arc<Self>,
        thread: ThreadId,
        harness: Option<String>,
        changes: Vec<OptionChange>,
    ) -> Result<(), Error> {
        match &harness {
            Some(harness) => {
                self.harness(Some(harness))?;
            }
            None if changes.is_empty() => {
                return Err(Error::invalid("configuration requires at least one change"));
            }
            None => {}
        }
        let configuration = Configuration { harness, changes };
        let id = RunId::new();
        let (reply, result) = oneshot::channel();
        // Register before staging so even an already awake actor can reply.
        self.supervisor
            .send(SupervisorMsg::AwaitRun(id, reply))
            .map_err(|error| {
                tracing::debug!(%error, "the thread supervisor stopped before configuration");
                supervisor_closed()
            })?;
        let _waiter = RunWaiter {
            workspace: self,
            run: id,
        };
        // Subscribe before the commit so no deletion of the thread is missed.
        let changes = self.subscribe();
        let (run, turns) = self
            .db
            .write(move |mut tx| async move {
                let record = threads::StoredThread::require(&mut tx, thread).await?;
                configuration.validate(&mut tx, &record).await?;
                let turns = Pending::Turns.exists(&mut tx, thread).await?;
                let run = configuration.enqueue(&mut tx, thread, id).await?;
                record.saved_session().relabel(&mut tx, thread).await?;
                tx.commit((run, turns))
            })
            .await?;
        if turns {
            return Ok(());
        }
        self.await_control(run, result, changes).await
    }

    /// Waits for the thread's task to report `run`'s committed outcome.
    /// Deleting the thread deletes the run with it, and no outcome will come:
    /// the caller then learns the thread is gone rather than waiting forever.
    async fn await_control(
        &self,
        run: ControlRun,
        mut result: oneshot::Receiver<Result<(), Error>>,
        mut changes: broadcast::Receiver<Change>,
    ) -> Result<(), Error> {
        let watched = [Work::Thread(run.thread())];
        loop {
            tokio::select! {
                outcome = &mut result => {
                    return outcome.map_err(|error| {
                        tracing::debug!(%error, "the thread supervisor stopped before acknowledging configuration");
                        supervisor_closed()
                    })?;
                }
                () = Change::next_touching(&mut changes, &watched) => {
                    if !self.db.read(async move |db| run.exists(db).await).await? {
                        return Err(Error::NoThread(run.thread()));
                    }
                }
            }
        }
    }

    /// Cancels one cancellable piece of `thread`'s live work on its ACP
    /// connection, leaving the rest of the turn running.
    pub(crate) async fn cancel_work(&self, thread: ThreadId, item: WorkItem) -> Result<(), Error> {
        let empty = match &item {
            WorkItem::Terminal { id } | WorkItem::ToolCall { id } => id.trim().is_empty(),
            WorkItem::Subagent { session_id } => session_id.trim().is_empty(),
        };
        if empty {
            return Err(Error::invalid("the work to cancel must name an id"));
        }
        self.db
            .read(async move |db| threads::require_thread(db, thread).await)
            .await?;
        let (reply, result) = oneshot::channel();
        self.post(thread, ThreadMsg::CancelWork { item, reply });
        result.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before cancelling work");
            supervisor_closed()
        })?
    }

    async fn thread_task(
        self: &Arc<Self>,
        thread: ThreadId,
        mut slot: SessionSlot,
        mut mailbox: ThreadInbox,
    ) -> ThreadInbox {
        let mut ready = false;
        let mut retry = Retry::default();
        loop {
            let message = tokio::select! {
                biased;
                () = mailbox.lifetime.cancelled() => break,
                message = async { mailbox.deferred.pop_front() },
                    if !mailbox.deferred.is_empty() => message,
                message = mailbox.inbox.recv() => message,
                Some(_) = mailbox.events.recv() => continue,
                Some(notice) = mailbox.notices.recv() => {
                    self.db.publish_notice(thread, notice);
                    continue;
                }
                changed = slot.changed() => {
                    if changed {
                        self.save_session_update(thread, &slot).await;
                        ready = true;
                    }
                    continue;
                }
                () = std::future::ready(()), if ready => {
                    let stepped = self.step(thread, &mut mailbox, &mut slot).await;
                    ready = matches!(retry.after_step(thread, stepped), Progress::MoreWork);
                    continue;
                }
                () = retry.due() => {
                    ready = true;
                    continue;
                }
                () = std::future::ready(()), if slot.bound.is_none() && retry.at.is_none() => break,
            };
            match message {
                Some(ThreadMsg::Wake) => {
                    ready = true;
                }
                Some(ThreadMsg::Close(reply)) => mailbox.close(reply),
                Some(message) => {
                    self.close_dead_session(thread, &mut mailbox, &mut slot)
                        .await;
                    if !mailbox.lifetime.is_cancelled() {
                        self.handle_thread_message(thread, &mut mailbox, &mut slot, message)
                            .await;
                        ready = true;
                    }
                }
                None => break,
            }
        }
        self.close_session(thread, &mut slot).await;
        mailbox
    }

    async fn save_session_update(self: &Arc<Self>, thread: ThreadId, slot: &SessionSlot) {
        if let Err(error) = self.refresh_session(thread, slot).await {
            tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving ACP session update");
        }
    }

    /// Saves what a session that died while idle last reported, then closes
    /// it, so the next message runs against a fresh session.
    async fn close_dead_session(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
    ) {
        let Some(bound) = &slot.bound else {
            return;
        };
        if bound.session.is_alive() {
            return;
        }
        bound.session.disconnect().await;
        self.clear_presence(thread).await;
        match self
            .continue_idle(thread, mailbox, &bound.session, bound.segment)
            .await
        {
            Ok(()) => self.close_session(thread, slot).await,
            Err(error) => {
                tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving idle ACP output");
            }
        }
    }

    async fn handle_thread_message(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        message: ThreadMsg,
    ) {
        match message {
            ThreadMsg::Rebind {
                before,
                after,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = self.apply_checkout(thread, &before, &after).await;
                    if result.is_ok() {
                        self.close_session(thread, slot).await;
                    }
                    drop(reply.send(result));
                }
            }
            ThreadMsg::CancelWork { item, reply } => {
                let control = slot.bound.as_ref().map(|bound| bound.session.control());
                let result = cancel_work_with_control(control, &item).await;
                drop(reply.send(result));
            }
            ThreadMsg::Housekeep(binding, command) => {
                if let Some(bound) = &slot.bound
                    && let Err(error) = self
                        .continue_idle(thread, mailbox, &bound.session, bound.segment)
                        .await
                {
                    tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving idle ACP output");
                }
                self.close_session(thread, slot).await;
                self.housekeep_now(&binding, command).await;
            }
            ThreadMsg::Wake | ThreadMsg::Close(_) => {
                tracing::warn!(%thread, "the session handler received a loop-owned message");
            }
        }
    }

    /// Applies a configure run at the head of the queue and settles it with
    /// the session it leaves, then answers a waiting caller. A failed write
    /// leaves the run queued for the scheduler to retry with backoff.
    async fn apply_configure(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        head: ConfigurationRun,
    ) -> Result<bool, Error> {
        let ConfigurationRun { run, configuration } = head;
        let lifetime = mailbox.lifetime.clone();
        let configured = mailbox
            .drive(
                self,
                thread,
                None,
                Box::pin(self.configure_session(thread, slot, &lifetime, configuration)),
            )
            .await
            .0?;
        if mailbox.lifetime.is_cancelled() {
            return Ok(false);
        }
        let sessions::Configured { outcome, session } = configured;
        let error = outcome.as_ref().err().map(|error| viz_rpc::report(error));
        let ws = Arc::clone(self);
        let settled = self
            .db
            .write(move |mut tx| async move {
                let value = session
                    .settle(&mut tx, run, error.as_deref(), &ws.catalog)
                    .await?;
                tx.commit(value)
            })
            .await?;
        if settled {
            drop(
                self.supervisor
                    .send(SupervisorMsg::Settled(run.id(), outcome)),
            );
        }
        Ok(true)
    }

    /// Applies a switch at the head of the queue. Its outcome reaches a
    /// waiting caller only once it commits; a failed write leaves the switch
    /// queued for the scheduler to retry with backoff.
    async fn apply_switch(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        head: SwitchRun,
    ) -> Result<bool, Error> {
        let run = head.run;
        if self.switch_harness(thread, slot, head).await? {
            drop(
                self.supervisor
                    .send(SupervisorMsg::Settled(run.id(), Ok(()))),
            );
        }
        Ok(true)
    }

    /// Opens the session with no prompt to run and settles the `open` run
    /// with how that went.
    async fn apply_open(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        run: ControlRun,
    ) -> Result<bool, Error> {
        let lifetime = mailbox.lifetime.clone();
        let opened = mailbox
            .drive(
                self,
                thread,
                None,
                Box::pin(self.session(thread, slot, &lifetime)),
            )
            .await
            .0;
        if mailbox.lifetime.is_cancelled() {
            return Ok(false);
        }
        let error = opened.err().map(|error| viz_rpc::report(&error));
        self.db
            .write(move |mut tx| async move {
                match error {
                    None => run.complete(&mut tx).await?,
                    Some(error) => run.fail(&mut tx, &error).await?,
                };
                tx.commit(())
            })
            .await?;
        Ok(true)
    }

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "one idle step recovers a running claim, drains idle output, and dispatches the queued head"
    )]
    async fn step(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
    ) -> Result<bool, Error> {
        if let Some(claim) = self
            .db
            .read(async move |db| runs::running_claim(db, thread).await)
            .await?
        {
            return match claim {
                runs::RunningClaim::RecoverRepo(repo) => {
                    self.execute_and_settle_repo(repo, viz_git::RevertMode::RecoverInterrupted)
                        .await
                }
                runs::RunningClaim::OrphanTurn(run) => {
                    self.db
                        .write(move |mut tx| async move {
                            if runs::status(&mut tx, thread, run).await? == Some(RunStatus::Running)
                            {
                                BoundAttempt::settle_running(
                                    &mut tx,
                                    thread,
                                    run,
                                    Settlement::orphaned(),
                                    runs::Watched::Unwatched,
                                )
                                .await?;
                            }
                            tx.commit(())
                        })
                        .await?;
                    Ok(true)
                }
            };
        }
        if let Some(bound) = slot.bound.as_mut() {
            if !bound.session.is_alive() {
                bound.session.disconnect().await;
                self.clear_presence(thread).await;
            }
            let result = self
                .continue_idle(thread, mailbox, &bound.session, bound.segment)
                .await;
            let dead = !bound.session.is_alive();
            if dead {
                bound.session.disconnect().await;
                self.clear_presence(thread).await;
            }
            result?;
            if dead {
                self.close_session(thread, slot).await;
            }
        }
        if mailbox.lifetime.is_cancelled() {
            return Ok(false);
        }
        mailbox
            .drive(self, thread, None, self.title_session(thread, slot))
            .await
            .0?;
        let Some(head) = self
            .db
            .read(async move |db| runs::next_queued(db, thread).await)
            .await?
        else {
            return Ok(false);
        };
        match head {
            runs::Head::Prompt(head) => self.run_head(thread, mailbox, slot, head).await,
            runs::Head::Configure(run) => self.apply_configure(thread, mailbox, slot, run).await,
            runs::Head::Switch(run) => self.apply_switch(thread, slot, run).await,
            runs::Head::Open(run) => self.apply_open(thread, mailbox, slot, run).await,
            runs::Head::Repo(run) => self.apply_repo(thread, run).await,
        }
    }

    /// Fails a queued head cleanly when closing its session or preparing its
    /// delivery failed before any run transaction claimed it.
    async fn fail_head(
        &self,
        thread: ThreadId,
        head: runs::PromptHead<runs::StagedStart>,
        error: &Error,
        lifetime: &CancellationToken,
    ) -> Result<bool, Error> {
        if lifetime.is_cancelled() {
            return Ok(false);
        }
        let failure = runs::RunError::of(error).settlement();
        let _ = self
            .db
            .write(move |mut tx| async move {
                let watched = runs::Watched::of(tx.is_watched(thread));
                let value = head
                    .fail_unstarted(&mut tx, thread, failure, watched)
                    .await?;
                tx.commit(value)
            })
            .await?;
        Ok(true)
    }

    /// Claims the queued head and drives its turn until it settles. Returns
    /// Claims the queued head and drives its turn until it settles. Returns
    /// whether a turn ran.
    async fn run_head(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        head: runs::PromptHead,
    ) -> Result<bool, Error> {
        let head = head.stage(&self.blobs).await?;
        let lifetime = mailbox.lifetime().clone();
        let bound = match mailbox
            .drive(
                self,
                thread,
                None,
                Box::pin(self.session(thread, slot, &lifetime)),
            )
            .await
            .0
        {
            Ok(bound) => bound,
            Err(error) => {
                return self.fail_head(thread, head, &error, &lifetime).await;
            }
        };
        let preparation = match self.prepare_prompt(thread, &bound, &head).await {
            Ok(preparation) => preparation,
            Err(error) => {
                return self.fail_head(thread, head, &error, &lifetime).await;
            }
        };
        let Some(started) = self
            .claim_prompt(thread, bound.segment, head, preparation, &lifetime)
            .await?
        else {
            return Ok(true);
        };
        let attempt = started.attempt;
        let mut turn = Turn::new(attempt.run, &mailbox.lifetime);
        turn.bind(attempt);
        let sessions::Bound { session, saved, .. } = bound;
        let control = session.control();
        let (result, unresolved) = mailbox
            .drive(
                self,
                thread,
                Some(&turn),
                Box::pin(self.run_prompt(thread, session, saved, started, &turn, &control)),
            )
            .await;
        turn.unresolved = unresolved;
        let presence = PresenceUpdate::of_control(&control);
        if let Err(failure) = self.finish(thread, &turn, result, presence).await {
            let FinishFailure { error, checkpoint } = failure;
            self.abandon(thread, turn.attempt(), &error, checkpoint)
                .await;
            return Err(error);
        }
        Ok(true)
    }
}

#[derive(Default)]
struct Retry {
    at: Option<Instant>,
    delay: Duration,
}

/// What the scheduler should do after one step.
enum Progress {
    /// No more work is ready right now.
    Idle,
    /// Run another step immediately.
    MoreWork,
    /// The step failed; wait for the backoff timer.
    Retry,
}

impl Retry {
    /// Resets the backoff after a successful step; after a failed one, logs
    /// it and schedules a retry.
    fn after_step(&mut self, thread: ThreadId, stepped: Result<bool, Error>) -> Progress {
        match stepped {
            Ok(true) => {
                *self = Self::default();
                Progress::MoreWork
            }
            Ok(false) => {
                *self = Self::default();
                Progress::Idle
            }
            Err(error) => {
                tracing::error!(%thread, error = %viz_rpc::Report(&error), "ACP scheduler failed");
                self.schedule();
                Progress::Retry
            }
        }
    }

    fn schedule(&mut self) {
        self.delay = (self.delay * 2).clamp(Duration::from_secs(1), Duration::from_mins(1));
        self.at = Some(Instant::now() + self.delay);
    }

    async fn due(&mut self) {
        match self.at {
            Some(at) => sleep_until(at).await,
            None => std::future::pending().await,
        }
        self.at = None;
    }
}
