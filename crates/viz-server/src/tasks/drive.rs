//! Drive persisted tasks to delivery. Each job repeats until its durable
//! record is done, across restarts and partitions.

use std::{collections::HashMap, sync::Arc, time::Duration};

use tokio::{
    sync::{Semaphore, broadcast, watch},
    task::JoinSet,
    time,
};
use viz_protocol::{
    RunStatus, TaskId, ThreadId,
    peer::{ProgressRequest, ReceiveTask, Received, RetractTask},
};

use super::{Job, POLL, Tasks, store};
use crate::{
    environments::LinkState,
    error::Error,
    workspace::{
        Change, EntityChange,
        decisions::{
            runs::is_open,
            tasks::{self as decisions, Command, Step},
        },
    },
};

const MAX_CONCURRENT_JOBS: usize = 64;
/// Reserve capacity for stop and follow-up propagation even during a peer
/// outage.
const CONTROL_SLOTS: usize = 2;
/// Server-side long-poll window requested on remote `task.progress` calls.
const REMOTE_PROGRESS_WAIT_MS: u64 = 25_000;

impl Tasks {
    /// Tracks pending jobs across waits while limiting the concurrently due
    /// actions. Stop and follow-up work each have their own share of the limit.
    pub(super) async fn supervise(self: Arc<Self>) {
        let task_slots = Arc::new(Semaphore::new(MAX_CONCURRENT_JOBS - 2 * CONTROL_SLOTS));
        let stop_slots = Arc::new(Semaphore::new(CONTROL_SLOTS));
        let follow_up_slots = Arc::new(Semaphore::new(CONTROL_SLOTS));
        let mut jobs = HashMap::new();
        let mut workers = JoinSet::new();
        let mut events = self.workspace.subscribe();
        self.scan.notify_one();
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                () = self.scan.notified() => {},
                () = wait_supervise_event(&mut events) => {},
                Some(completed) = workers.join_next_with_id() => {
                    let id = match completed {
                        Ok((id, ())) => id,
                        Err(error) => {
                            tracing::error!(%error, "durable task worker exited");
                            error.id()
                        }
                    };
                    jobs.retain(|_, worker| *worker != id);
                }
            }
            match self.pending_jobs().await {
                Ok(pending) => {
                    for job in pending {
                        jobs.entry(job).or_insert_with_key(|job| {
                            let slots = match job {
                                Job::Task(_) => &task_slots,
                                Job::Stop { .. } => &stop_slots,
                                Job::FollowUp { .. } => &follow_up_slots,
                            };
                            let tasks = Arc::clone(&self);
                            let slots = Arc::clone(slots);
                            let job = job.clone();
                            workers
                                .spawn(async move {
                                    tokio::select! {
                                        () = tasks.shutdown.cancelled() => {},
                                        () = tasks.run_job(job, &slots) => {},
                                    }
                                })
                                .id()
                        });
                    }
                }
                Err(error) => tracing::error!(%error, "scanning durable tasks"),
            }
        }
        while workers.join_next().await.is_some() {}
    }

    async fn pending_jobs(&self) -> Result<Vec<Job>, Error> {
        self.workspace
            .db
            .orm_snapshot(move |tx| Box::pin(async move { store::pending_jobs(tx).await }))
            .await
    }

    async fn run_job(&self, job: Job, slots: &Semaphore) {
        match job {
            Job::Task(id) => self.drive_task(&id, slots).await,
            Job::FollowUp {
                environment,
                task,
                run,
            } => {
                self.drive_follow_up(&environment, &task, run, slots).await;
            }
            Job::Stop { thread, run } => self.drive_stop(thread, run, slots).await,
        }
    }

    async fn drive_follow_up(
        &self,
        environment: &str,
        task: &TaskId,
        run: viz_protocol::RunId,
        slots: &Semaphore,
    ) {
        let mut task_changes = self.changed.subscribe();
        loop {
            if !self.is_local(environment)
                && let Some(mut link) = self.peers.subscribe(environment)
                && !link.borrow_and_update().is_connected()
            {
                wait_peer_connected(&mut link).await;
                continue;
            }
            let result = {
                let _slot = slots.acquire().await.expect("task slots stay open");
                self.send_follow_up(environment, task, run).await
            };
            match result {
                Ok(true) => return,
                Ok(false) if self.is_local(environment) => {
                    wait_task_change(&mut task_changes).await;
                }
                Ok(false) => time::sleep(POLL).await,
                Err(error) => {
                    tracing::debug!(%task, %run, %error, "delivering task follow-up");
                    time::sleep(POLL).await;
                }
            }
        }
    }

    async fn drive_task(&self, id: &TaskId, slots: &Semaphore) {
        let mut last_reachable: Option<bool> = None;
        loop {
            let next = {
                let slot = slots.acquire().await.expect("task slots stay open");
                self.advance(id, &mut last_reachable, slot).await
            };
            match next {
                Ok(Advance::Done) => return,
                Ok(Advance::Immediate) => {}
                Ok(Advance::WaitTaskChange(mut changed)) => wait_task_change(&mut changed).await,
                Ok(Advance::Settling(settling)) => settling.wait().await,
                Ok(Advance::WaitPeer {
                    mut link,
                    mut tasks,
                }) => {
                    let disconnected = !link.borrow_and_update().is_connected();
                    if disconnected {
                        tokio::select! {
                            () = wait_peer_connected(&mut link) => {},
                            () = wait_task_change(&mut tasks) => {},
                        }
                    } else {
                        tokio::select! {
                            () = time::sleep(POLL) => {},
                            () = wait_task_change(&mut tasks) => {},
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(task = %id, %error, "advancing durable task");
                    time::sleep(POLL).await;
                }
            }
        }
    }

    /// Take the persisted task's next step, and record what came of it.
    async fn advance(
        &self,
        id: &TaskId,
        last_reachable: &mut Option<bool>,
        slot: tokio::sync::SemaphorePermit<'_>,
    ) -> Result<Advance, Error> {
        let task_changes = self.changed.subscribe();
        let id_owned = *id;
        let task = match self
            .workspace
            .db
            .orm_read(move |db| Box::pin(async move { store::read_task(db, id_owned, None).await }))
            .await
        {
            Ok(task) => task,
            Err(Error::NoTask(_)) => return Ok(Advance::Done),
            Err(error) => return Err(error),
        };
        let target = task.environment.as_str();
        let before = last_reachable.unwrap_or_else(|| self.peers.reachable(target));
        let now_reachable = self.peers.reachable(target);
        if before != now_reachable {
            self.signal_upsert(id, None);
        }
        *last_reachable = Some(now_reachable);
        let step = decisions::next(&task.state);
        if !self.is_local(target)
            && matches!(step, Step::Send | Step::Retract | Step::Poll { .. })
            && let Some(link) = self.peers.subscribe(target)
            && !link.borrow().is_connected()
        {
            return Ok(Advance::WaitPeer {
                link,
                tasks: task_changes,
            });
        }
        let _slot = if !self.is_local(target) && matches!(step, Step::Poll { .. }) {
            drop(slot);
            None
        } else {
            Some(slot)
        };
        let advance = match step {
            Step::Offer => {
                self.apply(id, Command::Offer).await?;
                Ok(Advance::Immediate)
            }
            Step::Send => self.offer(id, target, task_changes).await,
            Step::Retract => self.retract(id, target, task_changes).await,
            Step::Poll { receipt, cancel } => {
                self.poll(id, target, receipt, cancel, task_changes).await
            }
            Step::Deliver(_) if self.held(id) => Ok(Advance::WaitTaskChange(task_changes)),
            Step::Deliver(_) => {
                self.deliver(id).await?;
                Ok(Advance::Done)
            }
            Step::Done => Ok(Advance::Done),
        };
        let after = self.peers.reachable(target);
        if *last_reachable != Some(after) {
            *last_reachable = Some(after);
            self.signal_upsert(id, None);
        }
        advance
    }

    /// An answer that never arrives decides nothing: the offer is repeated
    /// until the receiver admits or refuses it, or it is retracted.
    async fn offer(
        &self,
        id: &TaskId,
        target: &str,
        tasks: broadcast::Receiver<()>,
    ) -> Result<Advance, Error> {
        let id_owned = *id;
        let payload = self
            .workspace
            .db
            .orm_read(move |db| Box::pin(async move { store::payload(db, id_owned).await }))
            .await?;
        let Some(payload) = payload else {
            return Ok(Advance::Immediate);
        };
        let request: ReceiveTask = serde_json::from_str(&payload).map_err(Error::corrupt)?;
        let result = if self.is_local(target) {
            self.workspace.receive(request, None).await
        } else {
            let mut upload_err = None;
            for attachment in &request.attachments {
                match self
                    .workspace
                    .read_blob(attachment.reference.blob.as_str(), attachment.size)
                    .await
                {
                    Ok(bytes) => {
                        if let Err(error) = self
                            .peers
                            .push_blob(target, attachment.reference.blob.as_str(), bytes)
                            .await
                        {
                            upload_err = Some(error);
                            break;
                        }
                    }
                    Err(error) => {
                        upload_err = Some(error);
                        break;
                    }
                }
            }
            match upload_err {
                Some(error) => Err(error),
                None => {
                    self.peers
                        .call_if_connected::<ReceiveTask>(target, &request, Duration::ZERO)
                        .await
                }
            }
        };
        match result {
            Ok(receipt) => self.apply(id, Command::Admitted(receipt)).await?,
            Err(error) if error.rejected() => {
                self.apply(id, Command::Refused(&error.to_string())).await?;
            }
            Err(_) => return Ok(self.pause_peer(target, tasks)),
        }
        Ok(Advance::Immediate)
    }

    async fn retract(
        &self,
        id: &TaskId,
        target: &str,
        tasks: broadcast::Receiver<()>,
    ) -> Result<Advance, Error> {
        let request = RetractTask {
            origin_environment: self.peers.local.clone(),
            task: *id,
        };
        let result = if self.is_local(target) {
            self.workspace.retract(request).await
        } else {
            self.peers
                .call_if_connected::<RetractTask>(target, &request, Duration::ZERO)
                .await
        };
        match result {
            Ok(Some(receipt)) => self.apply(id, Command::Admitted(receipt)).await?,
            Ok(None) => self.apply(id, Command::Retracted).await?,
            Err(_) => return Ok(self.pause_peer(target, tasks)),
        }
        Ok(Advance::Immediate)
    }

    async fn poll(
        &self,
        id: &TaskId,
        target: &str,
        receipt: Received,
        cancel: bool,
        mut task_changes: broadcast::Receiver<()>,
    ) -> Result<Advance, Error> {
        if self.is_local(target) {
            let runs = self.workspace.subscribe();
            let tasks = self.changed.subscribe();
            let run = self
                .local_progress(receipt.thread, receipt.run, cancel)
                .await?;
            match run {
                None => self.apply(id, Command::Vanished).await?,
                Some(run) => {
                    let status = run.state.status();
                    self.apply(id, Command::Progressed(&run)).await?;
                    if is_open(status) {
                        return Ok(Advance::Settling(Settling {
                            thread: receipt.thread,
                            queued: status == RunStatus::Queued,
                            runs,
                            tasks,
                        }));
                    }
                }
            }
            return Ok(Advance::Immediate);
        }
        let request = ProgressRequest {
            thread: receipt.thread,
            run: receipt.run,
            cancel,
            wait_ms: Some(REMOTE_PROGRESS_WAIT_MS),
        };
        let call = self.peers.call_long_poll::<ProgressRequest>(
            target,
            &request,
            Duration::from_millis(REMOTE_PROGRESS_WAIT_MS),
        );
        let reply = tokio::select! {
            reply = call => reply,
            () = self.wait_step_changed(*id, cancel, &mut task_changes) => {
                return Ok(Advance::Immediate);
            }
        };
        let Ok(reply) = reply else {
            return Ok(self.pause_peer(target, task_changes));
        };
        match reply.run {
            None => self.apply(id, Command::Vanished).await?,
            Some(run) if (run.thread, run.id) == (receipt.thread, receipt.run) => {
                self.apply(id, Command::Progressed(&run)).await?;
            }
            Some(_) => {
                self.peers.disconnect(target);
                return Ok(self.pause_peer(target, task_changes));
            }
        }
        Ok(Advance::Immediate)
    }

    /// Completes only when `id` itself changes out of its current poll step
    /// (for example, cancelled locally while long-polling), so updates to
    /// unrelated tasks do not abort an in-flight remote long-poll.
    async fn wait_step_changed(
        &self,
        id: TaskId,
        cancel: bool,
        events: &mut broadcast::Receiver<()>,
    ) {
        let mut workspace = self.workspace.subscribe();
        loop {
            let transitioned = match self
                .workspace
                .db
                .orm_read(move |db| Box::pin(async move { store::read_task(db, id, None).await }))
                .await
            {
                Ok(task) => !matches!(
                    decisions::next(&task.state),
                    Step::Poll { cancel: now, .. } if now == cancel
                ),
                Err(Error::NoTask(_)) => true,
                Err(_) => false,
            };
            if transitioned {
                return;
            }
            tokio::select! {
                () = wait_task_change(events) => {},
                () = wait_poll_event(&mut workspace, id) => {},
            }
        }
    }

    fn is_local(&self, target: &str) -> bool {
        target == self.peers.local
    }

    fn pause_peer(&self, target: &str, tasks: broadcast::Receiver<()>) -> Advance {
        if let Some(link) = self.peers.subscribe(target) {
            Advance::WaitPeer { link, tasks }
        } else {
            Advance::WaitTaskChange(tasks)
        }
    }

    /// Decide and store what `command` does to the task as it is now, which
    /// may differ from when the step was chosen.
    pub(super) async fn apply(&self, id: &TaskId, command: Command<'_>) -> Result<(), Error> {
        let id_owned = *id;
        let owned = OwnedCommand::from(command);
        let changed = self.changed.clone();
        self.workspace
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let task = store::read_task(tx, id_owned, None).await?;
                        let Some(next) = decisions::decide(&task.state, owned.as_command()) else {
                            return Ok(None);
                        };
                        store::save_task(tx, id_owned, next).await?;
                        Ok(Some(task.parent))
                    })
                },
                move |ws, &parent| {
                    if let Some(parent) = parent {
                        let _ = changed.send(());
                        ws.task_upserted(id_owned, Some(parent));
                    }
                },
            )
            .await?;
        Ok(())
    }
}

enum OwnedCommand {
    Offer,
    Admitted(Received),
    Refused(String),
    Seen,
    Cancel,
    Retracted,
    Progressed(viz_protocol::Run),
    Vanished,
    Suppress,
    Delivered(Option<viz_protocol::RunId>),
}

impl From<Command<'_>> for OwnedCommand {
    fn from(command: Command<'_>) -> Self {
        match command {
            Command::Offer => Self::Offer,
            Command::Admitted(receipt) => Self::Admitted(receipt),
            Command::Refused(reason) => Self::Refused(reason.to_owned()),
            Command::Seen => Self::Seen,
            Command::Cancel => Self::Cancel,
            Command::Retracted => Self::Retracted,
            Command::Progressed(run) => Self::Progressed(run.clone()),
            Command::Vanished => Self::Vanished,
            Command::Suppress => Self::Suppress,
            Command::Delivered(run) => Self::Delivered(run),
        }
    }
}

impl OwnedCommand {
    fn as_command(&self) -> Command<'_> {
        match self {
            Self::Offer => Command::Offer,
            Self::Admitted(receipt) => Command::Admitted(*receipt),
            Self::Refused(reason) => Command::Refused(reason),
            Self::Seen => Command::Seen,
            Self::Cancel => Command::Cancel,
            Self::Retracted => Command::Retracted,
            Self::Progressed(run) => Command::Progressed(run),
            Self::Vanished => Command::Vanished,
            Self::Suppress => Command::Suppress,
            Self::Delivered(run) => Command::Delivered(*run),
        }
    }
}

enum Advance {
    Done,
    Immediate,
    WaitTaskChange(broadcast::Receiver<()>),
    /// A remote peer link is disconnected, reconnecting, or stalled: wait on
    /// its watch channel instead of polling.
    WaitPeer {
        link: watch::Receiver<LinkState>,
        tasks: broadcast::Receiver<()>,
    },
    /// A local run is still open: wait event-driven until it advances or
    /// settles, or until a task change occurs.
    Settling(Settling),
}

/// Waits event-driven for a local delegated run to advance or settle, or for
/// any task change (such as cancellation or a descendant task settling). The
/// receivers are subscribed before progress is read, so transitions in between
/// are not missed.
struct Settling {
    thread: ThreadId,
    queued: bool,
    runs: broadcast::Receiver<Change>,
    tasks: broadcast::Receiver<()>,
}

impl Settling {
    async fn wait(mut self) {
        let thread = self.thread;
        let queued = self.queued;
        let settled = async {
            loop {
                match self.runs.recv().await {
                    Ok(
                        Change::Settled(settled)
                        | Change::Entity {
                            change: EntityChange::ThreadRemoved(settled),
                            ..
                        },
                    ) if settled == thread => return,
                    Ok(Change::Thread(changed)) if queued && changed == thread => return,
                    Ok(Change::Entity {
                        change:
                            EntityChange::TaskUpsert(_)
                            | EntityChange::TaskRemoved(_)
                            | EntityChange::Resync,
                        ..
                    })
                    | Err(broadcast::error::RecvError::Lagged(_)) => return,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        std::future::pending::<()>().await;
                    }
                }
            }
        };
        tokio::select! {
            () = settled => {},
            () = wait_task_change(&mut self.tasks) => {},
        }
    }
}

async fn wait_peer_connected(link: &mut watch::Receiver<LinkState>) {
    loop {
        if link.borrow_and_update().is_connected() {
            return;
        }
        if link.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn wait_task_change(tasks: &mut broadcast::Receiver<()>) {
    match tasks.recv().await {
        Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
        Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
    }
}

async fn wait_poll_event(events: &mut broadcast::Receiver<Change>, id: TaskId) {
    loop {
        match events.recv().await {
            Ok(Change::Entity {
                change: EntityChange::TaskUpsert(task) | EntityChange::TaskRemoved(task),
                ..
            }) if task == id => return,
            Ok(Change::Entity {
                change: EntityChange::ThreadRemoved(_) | EntityChange::Resync,
                ..
            })
            | Err(broadcast::error::RecvError::Lagged(_)) => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

async fn wait_supervise_event(events: &mut broadcast::Receiver<Change>) {
    loop {
        match events.recv().await {
            Ok(
                Change::Settled(_)
                | Change::Entity {
                    change:
                        EntityChange::TaskUpsert(_)
                        | EntityChange::ThreadRemoved(_)
                        | EntityChange::Resync,
                    ..
                },
            )
            | Err(broadcast::error::RecvError::Lagged(_)) => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}
