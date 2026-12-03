//! A worker owns one thread's ACP session. Its mailbox serializes configuration
//! and checkout changes with prompting. Run controls use a coalescing watch
//! channel so stop can interrupt an effect without waiting behind
//! configuration.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{OptionValue, RunId, ThreadId};

use super::{
    Workspace, runs,
    runtime::turn_end,
    sessions::{self, SessionSlot},
    store::{self, PreparedEntry},
    worktree::Placement,
};
use crate::{
    acp::Housekeeping,
    error::Error,
    wire::NewEntry,
    workspace::decisions::{
        lifecycle::on_run_end,
        runs::{Claim, Settlement},
    },
};

/// Restorable idle processes are released after ten minutes.
const IDLE_SESSION: Duration = Duration::from_mins(10);
const MAX_RETRY: Duration = Duration::from_mins(1);

#[derive(Default)]
pub(super) struct Workers(Mutex<HashMap<ThreadId, Arc<Driver>>>);

impl Workers {
    pub(super) fn get(&self, thread: ThreadId) -> Option<Arc<Driver>> {
        self.0
            .lock()
            .expect("workspace lock poisoned")
            .get(&thread)
            .cloned()
    }

    /// Asks every worker to look at its queue again.
    pub(super) fn wake_all(&self) {
        for driver in self.0.lock().expect("workspace lock poisoned").values() {
            driver.wake(false);
        }
    }

    pub(super) fn remove(&self, thread: ThreadId) -> Option<Arc<Driver>> {
        self.0
            .lock()
            .expect("workspace lock poisoned")
            .remove(&thread)
    }
}

pub(super) struct Driver {
    pub(super) lifetime: CancellationToken,
    pub(super) queued: Notify,
    prepare: AtomicBool,
    inbox: mpsc::UnboundedSender<Request>,
    active: watch::Sender<Option<Active>>,
    done: watch::Receiver<()>,
}

struct Worker {
    inbox: mpsc::UnboundedReceiver<Request>,
    slot: SessionSlot,
    /// Drops only after the slot, acknowledging that the process was released.
    _done: watch::Sender<()>,
}

/// When to repeat a step that failed: after one second, then twice as long
/// each time.
#[derive(Default)]
struct Retry {
    at: Option<Instant>,
    delay: Duration,
}

impl Retry {
    fn schedule(&mut self) {
        self.delay = (self.delay * 2).clamp(Duration::from_secs(1), MAX_RETRY);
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

enum Request {
    Configure {
        option: String,
        value: OptionValue,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Rebind {
        before: Box<store::Binding>,
        after: Placement,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Title(String),
    /// Archive or unarchive the saved session once the worker has released
    /// it, so only one process ever has the session open.
    Housekeep(Box<store::Binding>, Housekeeping),
}

#[derive(Clone, Copy)]
struct Active {
    run: RunId,
    intent: Intent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Intent {
    Continue,
    Steer,
    Stop,
}

pub(super) struct Turn {
    pub(super) run: RunId,
    pub(super) cancel: CancellationToken,
    pub(super) steer: CancellationToken,
}

impl Driver {
    fn new(lifetime: CancellationToken) -> (Self, Worker) {
        let (send, inbox) = mpsc::unbounded_channel();
        let (closed, done) = watch::channel(());
        (
            Self {
                lifetime,
                queued: Notify::new(),
                prepare: AtomicBool::new(false),
                inbox: send,
                active: watch::Sender::new(None),
                done,
            },
            Worker {
                inbox,
                slot: SessionSlot::default(),
                _done: closed,
            },
        )
    }

    fn wake(&self, prepare: bool) {
        if prepare {
            self.prepare.store(true, Ordering::Relaxed);
        }
        self.queued.notify_one();
    }

    /// The run under way, if any.
    pub(super) fn active_run(&self) -> Option<RunId> {
        self.active.borrow().map(|active| active.run)
    }

    pub(super) fn is_current(&self, run: RunId) -> bool {
        self.active.borrow().is_some_and(|active| active.run == run)
    }

    pub(super) fn signal(&self, run: RunId, intent: Intent) {
        self.active.send_if_modified(|active| {
            let Some(active) = active.as_mut().filter(|active| active.run == run) else {
                return false;
            };
            if active.intent == Intent::Stop || active.intent == intent {
                return false;
            }
            active.intent = intent;
            true
        });
    }

    pub(super) fn stopping(&self, run: RunId) -> bool {
        self.lifetime.is_cancelled()
            || self
                .active
                .borrow()
                .is_some_and(|active| active.run == run && active.intent == Intent::Stop)
    }

    /// Call under the write lease immediately after committing the claim.
    pub(super) fn begin(&self, run: RunId) -> Turn {
        self.active.send_replace(Some(Active {
            run,
            intent: Intent::Continue,
        }));
        Turn {
            run,
            cancel: self.lifetime.child_token(),
            steer: CancellationToken::new(),
        }
    }

    pub(super) fn end(&self) {
        self.active.send_replace(None);
    }

    /// Translate the worker intent into the ACP adapter's cancellation handles.
    pub(super) async fn interpret<T>(&self, turn: &Turn, effect: impl Future<Output = T>) -> T {
        let mut signals = self.active.subscribe();
        tokio::pin!(effect);
        loop {
            let active = *signals.borrow_and_update();
            if let Some(active) = active {
                match active.intent {
                    Intent::Continue => {}
                    Intent::Steer => turn.steer.cancel(),
                    Intent::Stop => turn.cancel.cancel(),
                }
            }
            tokio::select! {
                biased;
                _ = signals.changed() => {},
                result = &mut effect => return result,
            }
        }
    }

    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<(), Error>>) -> Request,
    ) -> Result<(), Error> {
        let (reply, result) = oneshot::channel();
        self.inbox.send(make(reply)).map_err(|_| worker_closed())?;
        result.await.map_err(|_| worker_closed())?
    }

    pub(super) async fn rebind(
        &self,
        before: store::Binding,
        after: Placement,
    ) -> Result<(), Error> {
        self.request(move |reply| Request::Rebind {
            before: Box::new(before),
            after,
            reply,
        })
        .await
    }

    /// Names the open session after the user's title once the worker is free.
    pub(super) fn title(&self, title: String) {
        let _ = self.inbox.send(Request::Title(title));
    }

    /// Applies `command` to the saved session once the worker is free.
    pub(super) fn housekeep(&self, binding: store::Binding, command: Housekeeping) {
        let _ = self
            .inbox
            .send(Request::Housekeep(Box::new(binding), command));
    }

    pub(super) async fn close(&self) {
        self.lifetime.cancel();
        let _ = self.done.clone().changed().await;
    }
}

fn worker_closed() -> Error {
    Error::unavailable("thread worker stopped")
}

impl Workspace {
    /// The caller holds the workspace write lease while resolving a thread so
    /// deletion cannot race insertion of its driver.
    pub(super) fn driver(self: &Arc<Self>, thread: ThreadId) -> Result<Arc<Driver>, Error> {
        let mut workers = self.workers.0.lock().expect("workspace lock poisoned");
        if self.closing.is_cancelled() {
            return Err(worker_closed());
        }
        Ok(Arc::clone(workers.entry(thread).or_insert_with(|| {
            let (driver, worker) = Driver::new(self.closing.child_token());
            let driver = Arc::new(driver);
            let workspace = Arc::clone(self);
            let handle = Arc::clone(&driver);
            self.jobs.spawn_on(
                async move { workspace.worker(thread, &handle, worker).await },
                &self.runtime,
            );
            driver
        })))
    }

    pub(super) fn kick(self: &Arc<Self>, thread: ThreadId, prepare: bool) {
        if let Ok(driver) = self.driver(thread) {
            driver.wake(prepare);
        }
    }

    pub(crate) async fn shutdown(&self) {
        {
            let _workers = self.workers.0.lock().expect("workspace lock poisoned");
            self.closing.cancel();
            self.jobs.close();
        }
        self.harness_processes.shutdown().await;
        self.jobs.wait().await;
        self.workers
            .0
            .lock()
            .expect("workspace lock poisoned")
            .clear();
        self.db.shutdown().await;
    }

    /// Applies an option at once when the worker is free. A turn under way
    /// holds the session, so a request made during a turn is saved before
    /// entering the worker's mailbox. A caller overtaken by a turn can return
    /// once the request is queued, which lets it answer that turn's requests.
    pub(super) async fn configure(
        self: &Arc<Self>,
        thread: ThreadId,
        option: String,
        value: OptionValue,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        let (reply, result) = oneshot::channel();
        let (driver, deferred) = self
            .db
            .write(move |tx| {
                let options = store::StoredThread::require(tx, thread)?
                    .saved_session()
                    .options;
                if !options.is_empty()
                    && !options
                        .iter()
                        .any(|known| known.id == option && known.accepts(&value))
                {
                    return Err(Error::invalid(format!("invalid value for option {option}")));
                }
                let driver = ws.driver(thread)?;
                let deferred = if driver.active_run().is_some() {
                    let relist = sessions::defer_option(tx, thread, &option, value.clone())?;
                    tx.after(move || ws.session_changed(thread, relist));
                    true
                } else {
                    false
                };
                driver
                    .inbox
                    .send(Request::Configure {
                        option,
                        value,
                        reply,
                    })
                    .map_err(|_| worker_closed())?;
                Ok((driver, deferred))
            })
            .await?;
        if deferred {
            return Ok(());
        }
        let mut active = driver.active.subscribe();
        tokio::select! {
            biased;
            result = result => result.map_err(|_| worker_closed())?,
            true = async { active.wait_for(Option::is_some).await.is_ok() } => Ok(()),
        }
    }

    async fn worker(self: &Arc<Self>, thread: ThreadId, driver: &Arc<Driver>, mut worker: Worker) {
        let mut ready = false;
        let mut retry = Retry::default();
        let mut idle_at = Instant::now() + IDLE_SESSION;
        loop {
            let restorable = worker.slot.is_restorable();
            tokio::select! {
                biased;
                () = driver.lifetime.cancelled() => break,
                request = worker.inbox.recv() => {
                    if let Some(request) = request {
                        if let Some(session) = &worker.slot.current
                            && !session.is_alive()
                        {
                            session.disconnect().await;
                            if let Err(error) = self.continue_idle(thread, driver, session).await {
                                tracing::error!(%thread, error = &error as &dyn std::error::Error, "saving idle ACP output");
                            } else {
                                worker.slot.close().await;
                            }
                        }
                        self.handle_request(thread, driver, &mut worker.slot, request).await;
                        idle_at = Instant::now() + IDLE_SESSION;
                    } else {
                        break;
                    }
                }
                changed = worker.slot.changed() => {
                    if changed {
                        if let Err(error) = self.refresh_session(thread, &worker.slot).await {
                            tracing::error!(%thread, error = &error as &dyn std::error::Error, "saving ACP session update");
                        }
                        ready = true;
                    }
                }
                () = driver.queued.notified() => ready = true,
                () = std::future::ready(()), if ready => {
                    let prepare = driver.prepare.swap(false, Ordering::Relaxed);
                    ready = match self.step(thread, driver, &mut worker.slot, prepare).await {
                        Ok(more) => {
                            retry = Retry::default();
                            more
                        }
                        Err(error) => {
                            tracing::error!(%thread, error = &error as &dyn std::error::Error, "ACP scheduler failed");
                            if prepare {
                                driver.prepare.store(true, Ordering::Relaxed);
                            }
                            retry.schedule();
                            false
                        }
                    };
                    idle_at = Instant::now() + IDLE_SESSION;
                }
                () = retry.due() => ready = true,
                () = sleep_until(idle_at), if restorable => {
                    if let Some(session) = &worker.slot.current
                        && let Err(error) = self.continue_idle(thread, driver, session).await
                    {
                        tracing::error!(%thread, error = &error as &dyn std::error::Error, "saving idle ACP output");
                    }
                    worker.slot.close().await;
                },
            }
        }
        worker.slot.close().await;
    }

    async fn handle_request(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
        slot: &mut SessionSlot,
        request: Request,
    ) {
        match request {
            Request::Configure {
                option,
                value,
                reply,
            } => {
                let result = self
                    .configure_session(thread, slot, &driver.lifetime, &option, value)
                    .await;
                if let Err(error) = &result
                    && reply.is_closed()
                {
                    tracing::warn!(
                        %thread,
                        %option,
                        error = %viz_client::present::Report(error),
                        "applying a deferred option"
                    );
                }
                let _ = reply.send(result);
            }
            Request::Rebind {
                before,
                after,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = self.apply_checkout(thread, &before, &after).await;
                    if result.is_ok() {
                        slot.close().await;
                        driver.wake(true);
                    }
                    let _ = reply.send(result);
                }
            }
            Request::Title(title) => self.title_session(thread, slot, &title).await,
            Request::Housekeep(binding, command) => {
                if let Some(session) = &slot.current
                    && let Err(error) = self.continue_idle(thread, driver, session).await
                {
                    tracing::error!(%thread, error = &error as &dyn std::error::Error, "saving idle ACP output");
                }
                slot.close().await;
                self.housekeep_now(&binding, command).await;
            }
        }
    }

    async fn step(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
        slot: &mut SessionSlot,
        prepare: bool,
    ) -> Result<bool, Error> {
        if let Some(session) = slot.current.as_ref() {
            if !session.is_alive() {
                session.disconnect().await;
            }
            self.continue_idle(thread, driver, session).await?;
            if !session.is_alive() {
                slot.close().await;
            }
        }
        let (claim, head) = self.db.read(move |db| runs::next(db, thread)).await?;
        if let Claim::Orphan(run) = claim {
            // No worker is on it: its settlement failed earlier.
            let ws = Arc::clone(self);
            self.db
                .write(move |tx| {
                    let settlement = Settlement::orphaned();
                    let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
                    runs::settle(tx, thread, run, settlement, &prepared, false)?;
                    tx.after(move || ws.settled(thread));
                    Ok(())
                })
                .await?;
            return Ok(true);
        }
        let claim = if let Some(head) = head {
            let root = self.turn_root(thread).await?;
            let staged = match head.start_entry() {
                Some(data) => Some(PreparedEntry::stage(&self.blobs, data).await?),
                None => None,
            };
            let writer = Arc::clone(driver);
            let reservations = Arc::clone(&self.reservations);
            let ws = Arc::clone(self);
            let claimed = self
                .db
                .write(move |tx| {
                    if writer.lifetime.is_cancelled() {
                        return Ok(None);
                    }
                    let Some(occupancy) = reservations.occupy(root.as_deref()) else {
                        return Ok(None);
                    };
                    let Some(claim) = head.start(tx, thread, staged.as_ref())? else {
                        return Ok(None);
                    };
                    // Begun under the write lease, so a stop committed after
                    // this claim finds the turn to signal.
                    let turn = writer.begin(claim.id);
                    tx.after(move || {
                        drop(staged);
                        ws.changed(Some(thread));
                    });
                    Ok(Some((claim, turn, occupancy)))
                })
                .await;
            if claimed.is_err() {
                driver.end();
            }
            claimed?
        } else {
            None
        };
        if let Some((claim, turn, _occupancy)) = claim {
            let result = driver
                .interpret(&turn, Box::pin(self.prompt(thread, slot, claim, &turn)))
                .await;
            if let Err(error) = self.finish(thread, driver, &turn, turn_end(result)).await {
                self.abandon(thread, driver, turn.run, &error).await;
                return Err(error);
            }
            return Ok(true);
        }
        if !prepare {
            return Ok(false);
        }
        let result = self.session(thread, slot, &driver.lifetime).await.map(drop);
        if let Err(error) = result
            && !driver.lifetime.is_cancelled()
        {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "ACP thread setup failed");
            let updates = Arc::clone(&self.updates);
            let ws = Arc::clone(self);
            self.db
                .write(move |tx| {
                    store::set_setup_failed(tx, thread, true)?;
                    let (current, _) = store::lifecycle(tx, thread)?;
                    let next = on_run_end(&current, updates.is_watched(thread));
                    store::save_lifecycle(tx, thread, &next)?;
                    tx.after(move || ws.relist(thread));
                    Ok(())
                })
                .await?;
        }
        Ok(true)
    }
}
