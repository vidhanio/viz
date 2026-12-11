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
use uuid::Uuid;
use viz_acp::{ClientRequest, TerminalAccess};
use viz_protocol::{
    HarnessRequestId, OptionChange, RunId, RunStatus, SessionNotice, ThreadId, WorkItem,
};

use super::{
    Change, Work, Workspace,
    requests::Replies,
    runs,
    sessions::{self, SessionSlot},
    threads,
    threads::Configuration,
    transcript::PreparedEntry,
};
use crate::{
    acp::Housekeeping,
    error::Error,
    workspace::runs::{Claim, Settlement},
};

pub(super) enum ThreadMsg {
    /// Durable work for the thread may be ready: reread it.
    Wake,
    /// Batch `id` was accepted with no input to wait for: apply it now.
    Configure(Requested),
    Rebind {
        before: Box<threads::Binding>,
        after: threads::Checkout,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Title(String),
    CancelWork {
        item: WorkItem,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Housekeep(Box<threads::Binding>, Housekeeping),
    Close(oneshot::Sender<()>),
}

/// A configuration batch whose acceptance asked for it to apply now.
pub(super) struct Requested {
    pub(super) id: Uuid,
    /// The caller awaiting its outcome; none for a batch a restart found.
    pub(super) reply: Option<oneshot::Sender<Result<(), Error>>>,
}

type Inbox = mpsc::UnboundedReceiver<ThreadMsg>;
type Sender = mpsc::UnboundedSender<ThreadMsg>;

pub(super) enum SupervisorMsg {
    Forward(ThreadId, ThreadMsg),
    Exited(ThreadId, Inbox, Option<oneshot::Sender<()>>),
    Shutdown,
}

/// The supervisor task's state: each live thread task's mailbox.
struct Supervisor {
    tasks: HashMap<ThreadId, Sender>,
}

impl Supervisor {
    /// Delivers `message` to the thread's task, starting one if none runs.
    /// Nothing starts once the workspace is closing.
    fn forward(&mut self, ws: &Arc<Workspace>, thread: ThreadId, message: ThreadMsg) {
        if ws.closing.is_cancelled() {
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
        inbox: Inbox,
        closed: Option<oneshot::Sender<()>>,
    ) {
        if inbox.is_empty() || ws.closing.is_cancelled() {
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
    pub(super) cancel: CancellationToken,
    pub(super) steer: CancellationToken,
    pub(super) unresolved: Vec<HarnessRequestId>,
}

impl Turn {
    pub(super) fn new(run: RunId, lifetime: &CancellationToken) -> Self {
        Self {
            run,
            cancel: lifetime.child_token(),
            steer: CancellationToken::new(),
            unresolved: Vec::new(),
        }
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
            if std::mem::take(&mut wake)
                && let Some(turn) = turn
                && let Err(error) = Self::apply_controls(ws, thread, turn, &mut replies).await
            {
                tracing::error!(%thread, error = %viz_rpc::Report(&error), "applying thread effects");
                turn.cancel.cancel();
            }
            let retry = replies.next_retry();
            tokio::select! {
                biased;
                message = self.inbox.recv(), if !self.lifetime.is_cancelled() => {
                    self.handle_drive_message(ws, turn.is_some(), message, &mut wake);
                }
                result = &mut effect => {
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
        in_turn: bool,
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
            Some(mut message) => {
                // The claim may have won the race with an idle
                // configuration. Its intent is already durable.
                if in_turn
                    && let ThreadMsg::Configure(Requested { reply, .. }) = &mut message
                    && let Some(reply) = reply.take()
                {
                    drop(reply.send(Ok(())));
                }
                self.deferred.push_back(message);
            }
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
        };
        let mut scan = Some(Instant::now());
        loop {
            tokio::select! {
                biased;
                message = inbox.recv() => {
                    let (Some(message), Some(ws)) = (message, workspace.upgrade()) else { break };
                    match message {
                        SupervisorMsg::Shutdown => break,
                        SupervisorMsg::Forward(thread, message) => supervisor.forward(&ws, thread, message),
                        SupervisorMsg::Exited(thread, inbox, closed) => {
                            supervisor.exited(&ws, thread, inbox, closed);
                        }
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
                tools: Some(ws.tools.host(thread)),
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

    /// Accepts a configuration batch in one commit. During a turn the
    /// receipt acknowledges that commit; an idle caller waits for it to
    /// apply.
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
        let ws = Arc::clone(self);
        let id = Uuid::new_v4();
        let (reply, result) = oneshot::channel();
        self.db
            .write(async move |tx| {
                // Earlier input runs first: a batch accepted behind it is
                // acknowledged now and applied once that input ends.
                let after = runs::newest_pending(tx, thread).await?;
                let batch = Configuration {
                    id,
                    harness,
                    changes,
                    after,
                };
                sessions::stage_configuration(tx, thread, batch).await?;
                tx.after(move || {
                    if after.is_some() {
                        drop(reply.send(Ok(())));
                    } else {
                        let requested = Requested {
                            id,
                            reply: Some(reply),
                        };
                        ws.post(thread, ThreadMsg::Configure(requested));
                    }
                });
                Ok(())
            })
            .await?;
        result.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before acknowledging configuration");
            supervisor_closed()
        })?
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
        // A rebind closes the session; the next step opens it in the new
        // checkout.
        let mut reopen = false;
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
                    let stepped = self.step(thread, &mut mailbox, &mut slot, reopen).await;
                    ready = matches!(retry.after_step(thread, stepped), Progress::MoreWork);
                    reopen = false;
                    continue;
                }
                () = retry.due() => {
                    ready = true;
                    continue;
                }
                () = std::future::ready(()), if slot.current.is_none() && retry.at.is_none() => break,
            };
            match message {
                Some(ThreadMsg::Wake) => ready = true,
                Some(ThreadMsg::Close(reply)) => mailbox.close(reply),
                Some(message) => {
                    self.close_dead_session(thread, &mut mailbox, &mut slot)
                        .await;
                    if !mailbox.lifetime.is_cancelled() {
                        reopen |= self
                            .handle_thread_message(thread, &mut mailbox, &mut slot, message)
                            .await;
                        ready = true;
                    }
                }
                None => break,
            }
        }
        slot.close().await;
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
        let Some(session) = &slot.current else {
            return;
        };
        if session.is_alive() {
            return;
        }
        session.disconnect().await;
        match self.continue_idle(thread, mailbox, session).await {
            Ok(()) => slot.close().await,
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
    ) -> bool {
        match message {
            ThreadMsg::Configure(requested) => {
                let applied = self
                    .apply_configurations(thread, mailbox, slot, Some(requested))
                    .await;
                if let Err(error) = applied {
                    tracing::error!(%thread, error = %viz_rpc::Report(&error), "reading thread configuration");
                }
            }
            ThreadMsg::Rebind {
                before,
                after,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = self.apply_checkout(thread, &before, &after).await;
                    let changed = result.is_ok();
                    if changed {
                        slot.close().await;
                    }
                    drop(reply.send(result));
                    return changed;
                }
            }
            ThreadMsg::Title(title) => {
                mailbox
                    .drive(self, thread, None, self.title_session(thread, slot, &title))
                    .await;
            }
            ThreadMsg::CancelWork { item, reply } => {
                let control = slot.current.as_ref().map(viz_acp::Session::control);
                let result = cancel_work_with_control(control, &item).await;
                drop(reply.send(result));
            }
            ThreadMsg::Housekeep(binding, command) => {
                if let Some(session) = &slot.current
                    && let Err(error) = self.continue_idle(thread, mailbox, session).await
                {
                    tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving idle ACP output");
                }
                slot.close().await;
                self.housekeep_now(&binding, command).await;
            }
            ThreadMsg::Wake | ThreadMsg::Close(_) => {
                tracing::warn!(%thread, "the session handler received a loop-owned message");
            }
        }
        false
    }

    async fn apply_configuration(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        id: Uuid,
    ) -> Result<(), Error> {
        let Some(batch) = self
            .db
            .read(async move |db| sessions::configuration(db, thread, id).await)
            .await?
        else {
            return Err(Error::unavailable("thread configuration was removed"));
        };
        if let Some(harness) = batch.harness.clone() {
            return self.switch_harness(thread, slot, batch, harness).await;
        }
        let lifetime = mailbox.lifetime.clone();
        let (result, _) = mailbox
            .drive(
                self,
                thread,
                None,
                Box::pin(self.configure_session(thread, slot, &lifetime, batch)),
            )
            .await;
        result
    }

    /// Applies `thread`'s configuration batches in acceptance order, each
    /// once it is ready: it waited for input that has since ended, or it is
    /// `requested`. This is the only place batches apply. Returns whether it
    /// applied any.
    async fn apply_configurations(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        mut requested: Option<Requested>,
    ) -> Result<bool, Error> {
        let mut applied = false;
        while !mailbox.lifetime.is_cancelled() {
            let requested_id = requested.as_ref().map(|requested| requested.id);
            let Some(id) = self
                .db
                .read(async move |db| sessions::ready_configuration(db, thread, requested_id).await)
                .await?
            else {
                break;
            };
            let result = self.apply_configuration(thread, mailbox, slot, id).await;
            applied = true;
            match requested.take_if(|requested| requested.id == id) {
                Some(Requested {
                    reply: Some(reply), ..
                }) => drop(reply.send(result)),
                Some(Requested { reply: None, .. }) | None => {
                    if let Err(error) = result {
                        tracing::warn!(%thread, error = %viz_rpc::Report(&error), "applying a configuration");
                    }
                }
            }
        }
        Ok(applied)
    }

    async fn step(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        reopen: bool,
    ) -> Result<bool, Error> {
        if let Some(session) = &slot.current {
            if !session.is_alive() {
                session.disconnect().await;
            }
            self.continue_idle(thread, mailbox, session).await?;
            if !session.is_alive() {
                slot.close().await;
            }
        }
        if mailbox.lifetime.is_cancelled() {
            return Ok(false);
        }
        if self
            .apply_configurations(thread, mailbox, slot, None)
            .await?
        {
            return Ok(true);
        }
        let (claim, head) = self
            .db
            .read(async move |db| runs::next(db, thread).await)
            .await?;
        if let Claim::Orphan(run) = claim {
            self.db
                .write(async move |tx| {
                    if runs::status(tx, thread, run).await? == Some(RunStatus::Running) {
                        runs::settle_simple(tx, thread, run, Settlement::orphaned(), false).await?;
                    }
                    Ok(())
                })
                .await?;
            return Ok(true);
        }
        if let Some(head) = head {
            return self.run_head(thread, mailbox, slot, head).await;
        }
        self.prepare(thread, mailbox, slot, reopen).await
    }

    /// Opens the session with no prompt to run, when the thread asked for it
    /// or a rebind closed it. Returns whether it opened one.
    async fn prepare(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        reopen: bool,
    ) -> Result<bool, Error> {
        let (exists, requested) = self
            .db
            .read(async move |db| {
                Ok((
                    threads::thread_exists(db, thread).await?,
                    threads::preparation_requested(db, thread).await?,
                ))
            })
            .await?;
        if !exists || !(reopen || requested.is_some()) {
            return Ok(false);
        }
        let lifetime = mailbox.lifetime.clone();
        drop(
            mailbox
                .drive(
                    self,
                    thread,
                    None,
                    Box::pin(self.session(thread, slot, &lifetime)),
                )
                .await,
        );
        // The open succeeded or recorded its failure, unless shutdown cut it
        // short; a crash or shutdown before this commit opens it again.
        if let Some(request) = requested.filter(|_| !lifetime.is_cancelled()) {
            self.db
                .write(async move |tx| threads::clear_preparation(tx, thread, request).await)
                .await?;
        }
        Ok(true)
    }

    /// Claims the queued head and drives its turn until it settles. Returns
    /// whether a turn ran.
    async fn run_head(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        head: runs::Head,
    ) -> Result<bool, Error> {
        let Some(claim) = self.claim_head(thread, head, &mailbox.lifetime).await? else {
            return Ok(true);
        };
        let mut turn = Turn::new(claim.id, &mailbox.lifetime);
        let (result, unresolved) = mailbox
            .drive(
                self,
                thread,
                Some(&turn),
                Box::pin(self.prompt(thread, slot, claim, &turn)),
            )
            .await;
        turn.unresolved = unresolved;
        if let Err(error) = self.finish(thread, &turn, result).await {
            self.abandon(thread, turn.run, &error).await;
            return Err(error);
        }
        Ok(true)
    }

    async fn claim_head(
        self: &Arc<Self>,
        thread: ThreadId,
        head: runs::Head,
        lifetime: &CancellationToken,
    ) -> Result<Option<runs::Claimed>, Error> {
        let staged = match head.start_entry() {
            Some(data) => Some(PreparedEntry::stage(&self.blobs, data).await?),
            None => None,
        };
        let lifetime = lifetime.clone();
        self.db
            .write(async move |tx| {
                if lifetime.is_cancelled() {
                    return Ok(None);
                }
                head.start(tx, thread, staged.as_ref()).await
            })
            .await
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
