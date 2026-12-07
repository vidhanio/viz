//! The supervisor routes commands. Each thread task owns its session and
//! interprets committed run controls and answers while driving ACP.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
    time::Duration,
};

use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use viz_acp::{ClientRequest, TerminalAccess};
use viz_protocol::{HarnessRequestId, OptionChange, RunId, RunStatus, ThreadId};

use super::{
    Workspace, git,
    git::Placement,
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
    Wake,
    Prepare,
    Configure {
        id: Uuid,
        reply: Option<oneshot::Sender<Result<(), Error>>>,
    },
    Rebind {
        before: Box<threads::Binding>,
        after: Placement,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Title(String),
    Housekeep(Box<threads::Binding>, Housekeeping),
    Close(oneshot::Sender<()>),
}

type Inbox = mpsc::UnboundedReceiver<ThreadMsg>;
type Sender = mpsc::UnboundedSender<ThreadMsg>;

pub(super) enum SupervisorMsg {
    Forward(ThreadId, ThreadMsg),
    Exited(ThreadId, Inbox, Option<oneshot::Sender<()>>),
    Shutdown,
}

pub(super) struct ThreadInbox {
    inbox: Inbox,
    events: mpsc::Receiver<ClientRequest>,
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
            tokio::select! {
                biased;
                message = self.inbox.recv(), if !self.lifetime.is_cancelled() => {
                    match message {
                        Some(ThreadMsg::Wake) => wake = true,
                        Some(ThreadMsg::Close(reply)) => self.close(reply),
                        Some(mut message) => {
                            // The claim may have won the race with an idle
                            // configuration. Its intent is already durable.
                            if turn.is_some()
                                && let ThreadMsg::Configure { reply, .. } = &mut message
                                && let Some(reply) = reply.take()
                            {
                                drop(reply.send(Ok(())));
                            }
                            self.deferred.push_back(message);
                        }
                        None => self.lifetime.cancel(),
                    }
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
                id = replies.closed() => {
                    if let Err(error) = replies.withdraw(ws, thread, id).await {
                        tracing::error!(%thread, error = %viz_rpc::Report(&error), "withdrawing a harness request");
                    }
                }
            }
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

pub(super) fn wake(supervisor: &mpsc::UnboundedSender<SupervisorMsg>, thread: ThreadId) {
    drop(supervisor.send(SupervisorMsg::Forward(thread, ThreadMsg::Wake)));
}

pub(super) fn supervisor_closed() -> Error {
    Error::unavailable("thread supervisor stopped")
}

impl Workspace {
    pub(crate) fn wake(&self, thread: ThreadId) {
        wake(&self.supervisor, thread);
    }

    pub(super) fn prepare(&self, thread: ThreadId) {
        self.post(thread, ThreadMsg::Prepare);
    }

    pub(super) fn post(&self, thread: ThreadId, message: ThreadMsg) {
        drop(
            self.supervisor
                .send(SupervisorMsg::Forward(thread, message)),
        );
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "the supervisor dispatches loop-owned close messages after mailbox forwarding"
    )]
    pub(super) async fn supervise(
        workspace: Weak<Self>,
        mut inbox: mpsc::UnboundedReceiver<SupervisorMsg>,
    ) {
        let mut tasks = HashMap::<ThreadId, Sender>::new();
        while let Some(message) = inbox.recv().await {
            let Some(ws) = workspace.upgrade() else { break };
            match message {
                SupervisorMsg::Shutdown => break,
                SupervisorMsg::Forward(thread, message) if !ws.closing.is_cancelled() => {
                    let message = match tasks.get(&thread) {
                        Some(sender) => match sender.send(message) {
                            Ok(()) => continue,
                            Err(error) => error.0,
                        },
                        None => message,
                    };
                    if let ThreadMsg::Close(reply) = message {
                        if reply.send(()).is_err() {
                            tracing::debug!("thread close caller stopped waiting");
                        }
                    } else {
                        let (send, inbox) = mpsc::unbounded_channel();
                        send.send(message).expect("new thread mailbox");
                        tasks.insert(thread, send);
                        ws.spawn_thread(thread, inbox);
                    }
                }
                SupervisorMsg::Forward(..) => {}
                SupervisorMsg::Exited(thread, inbox, closed) => {
                    // The supervisor alone can send here. The returned mailbox
                    // preserves messages sent between the idle decision and
                    // exit.
                    if inbox.is_empty() || ws.closing.is_cancelled() {
                        tasks.remove(&thread);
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
        }
    }

    fn spawn_thread(self: &Arc<Self>, thread: ThreadId, inbox: Inbox) {
        let ws = Arc::clone(self);
        self.jobs.spawn(async move {
            let (requests, events) = mpsc::channel(32);
            let slot = SessionSlot::new(viz_acp::ClientEvents {
                requests: Some(requests),
                terminals: TerminalAccess::Local,
            });
            let mailbox = ThreadInbox {
                inbox,
                events,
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
    /// receipt acknowledges that commit; an idle caller waits for ACP.
    pub(crate) async fn configure(
        self: &Arc<Self>,
        thread: ThreadId,
        changes: Vec<OptionChange>,
    ) -> Result<(), Error> {
        if changes.is_empty() {
            return Err(Error::invalid("configuration requires at least one change"));
        }
        let ws = Arc::clone(self);
        let id = Uuid::new_v4();
        let (reply, result) = oneshot::channel();
        self.db
            .write(async move |tx| {
                let relist =
                    sessions::stage_configuration(tx, thread, Configuration { id, changes })
                        .await?;
                let active = runs::active_run_from(tx, thread).await?.is_some();
                tx.after(move || {
                    ws.session_changed(thread, relist);
                    let reply = if active {
                        drop(reply.send(Ok(())));
                        None
                    } else {
                        Some(reply)
                    };
                    ws.post(thread, ThreadMsg::Configure { id, reply });
                });
                Ok(())
            })
            .await?;
        result.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before acknowledging configuration");
            supervisor_closed()
        })?
    }

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "the thread loop owns session, mailbox, and shutdown ordering"
    )]
    async fn thread_task(
        self: &Arc<Self>,
        thread: ThreadId,
        mut slot: SessionSlot,
        mut mailbox: ThreadInbox,
    ) -> ThreadInbox {
        let mut ready = false;
        let mut prepare = false;
        let mut retry = Retry::default();
        loop {
            let message = tokio::select! {
                biased;
                () = mailbox.lifetime.cancelled() => break,
                message = async { mailbox.deferred.pop_front() },
                    if !mailbox.deferred.is_empty() => message,
                message = mailbox.inbox.recv() => message,
                Some(_) = mailbox.events.recv() => continue,
                changed = slot.changed() => {
                    if changed {
                        if let Err(error) = self.refresh_session(thread, &slot).await {
                            tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving ACP session update");
                        }
                        ready = true;
                    }
                    continue;
                }
                () = std::future::ready(()), if ready => {
                    match self.step(thread, &mut mailbox, &mut slot, prepare).await {
                        Ok(more) => {
                            retry = Retry::default();
                            ready = more;
                            prepare = false;
                        }
                        Err(error) => {
                            tracing::error!(%thread, error = %viz_rpc::Report(&error), "ACP scheduler failed");
                            retry.schedule();
                            ready = false;
                        }
                    }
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
                Some(ThreadMsg::Prepare) => {
                    ready = true;
                    prepare = true;
                }
                Some(ThreadMsg::Close(reply)) => mailbox.close(reply),
                Some(message) => {
                    if let Some(session) = &slot.current
                        && !session.is_alive()
                    {
                        session.disconnect().await;
                        if let Err(error) = self.continue_idle(thread, &mut mailbox, session).await
                        {
                            tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving idle ACP output");
                        } else {
                            slot.close().await;
                        }
                    }
                    if !mailbox.lifetime.is_cancelled() {
                        prepare |= self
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

    async fn handle_thread_message(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        message: ThreadMsg,
    ) -> bool {
        match message {
            ThreadMsg::Configure { id, reply } => {
                let result = self.apply_configuration(thread, mailbox, slot, id).await;
                if let Some(reply) = reply {
                    drop(reply.send(result));
                } else if let Err(error) = result {
                    tracing::warn!(%thread, error = %viz_rpc::Report(&error), "applying a deferred configuration");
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
            ThreadMsg::Housekeep(binding, command) => {
                if let Some(session) = &slot.current
                    && let Err(error) = self.continue_idle(thread, mailbox, session).await
                {
                    tracing::error!(%thread, error = %viz_rpc::Report(&error), "saving idle ACP output");
                }
                slot.close().await;
                self.housekeep_now(&binding, command).await;
            }
            ThreadMsg::Wake | ThreadMsg::Prepare | ThreadMsg::Close(_) => {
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

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "one settlement step commits outcomes and wakes waiters"
    )]
    async fn step(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        slot: &mut SessionSlot,
        prepare: bool,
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
        let (claim, head) = self
            .db
            .read(async move |db| runs::next(db, thread).await)
            .await?;
        if let Claim::Orphan(run) = claim {
            let ws = Arc::clone(self);
            self.db
                .write(async move |tx| {
                    if runs::status(tx, thread, run).await? == Some(RunStatus::Running) {
                        runs::settle_simple(tx, thread, run, Settlement::orphaned(), false).await?;
                        let waiters = runs::released(tx, run).await?;
                        tx.after(move || {
                            ws.settled(thread);
                            for waiter in waiters {
                                ws.wake(waiter);
                            }
                        });
                    }
                    Ok(())
                })
                .await?;
            return Ok(true);
        }
        if let Some(head) = head {
            let claim = self.claim_head(thread, head, &mailbox.lifetime).await?;
            if let Some(claim) = claim {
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
                return Ok(true);
            }
            return Ok(false);
        }
        if prepare
            && self
                .db
                .read(async move |db| {
                    Ok(threads::thread_exists(db, thread).await?
                        && !git::thread_checkout_removing(db, thread).await?)
                })
                .await?
        {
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
            return Ok(true);
        }
        Ok(false)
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
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if lifetime.is_cancelled() {
                    return Ok(None);
                }
                let previous_group = runs::waiting_group(tx, thread).await?;
                let started = head.start(tx, thread, staged.as_ref(), &ws).await?;
                if let Some(group) = previous_group
                    && runs::waiting_group(tx, thread).await?.as_ref() != Some(&group)
                {
                    ws.wake_quota(tx, &group).await?;
                }
                let Some((claim, grant)) = started else {
                    return Ok(None);
                };
                if let Some(group) = grant.group() {
                    ws.wake_quota(tx, group).await?;
                }
                tx.after(move || {
                    ws.changed(Some(thread));
                });
                Ok(Some(claim))
            })
            .await
    }
}

#[derive(Default)]
struct Retry {
    at: Option<Instant>,
    delay: Duration,
}

impl Retry {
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
