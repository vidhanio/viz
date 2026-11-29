//! Interpret settled results, continuation outboxes, and durable stop requests.
//! The delivery lease serializes prompt wakes against family cancellation.

use std::{sync::Arc, time::Duration};

use tokio::{sync::broadcast, time};
use viz_protocol::{
    RunId, RunStatus, TaskId, ThreadId,
    peer::{FollowUp, ProgressRequest, ProgressResult},
};

use super::{
    POLL, Tasks,
    store::{self, StoppedTaskRun, is_stopping, snapshot, suppress},
};
use crate::{
    error::Error,
    workspace::{
        Change, EntityChange, NewWake, Woken, Workspace,
        decisions::{
            runs::is_open,
            tasks::{self as decisions, Command, Step, WakeSource},
        },
    },
};

/// Upper bound on server-side long-poll duration for peer `task.progress`
/// calls.
const MAX_PROGRESS_WAIT: Duration = Duration::from_secs(30);

impl Tasks {
    /// Give the parent thread a settled result.
    pub(super) async fn deliver(&self, task: &TaskId) -> Result<(), Error> {
        let _delivery = self.delivery.lock().await;
        let task_id = *task;
        let task = self
            .workspace
            .db
            .orm_read(move |db| Box::pin(async move { store::read_task(db, task_id, None).await }))
            .await?;
        let Step::Deliver(mode) = decisions::next(&task.state) else {
            return Ok(());
        };
        let text = task.state.report(&task.id, &task.title, &task.environment);
        let wake = NewWake {
            thread: task.parent,
            task: task.id,
            source: WakeSource::Result,
            text,
            mode,
        };
        let id = task.id;
        let parent = task.parent;
        let changed = self.changed.clone();
        self.workspace
            .wake(
                wake,
                move |tx| {
                    Box::pin(async move {
                        let fresh = match store::read_task(tx, id, None).await {
                            Ok(fresh) => fresh,
                            Err(Error::NoTask(_)) => return Ok(None),
                            Err(error) => return Err(error),
                        };
                        Ok(match decisions::next(&fresh.state) {
                            Step::Deliver(mode) => Some(mode),
                            _ => None,
                        })
                    })
                },
                move |tx, woken| {
                    Box::pin(async move {
                        let Some(woken) = woken else {
                            return Ok(None);
                        };
                        let run = match woken {
                            Woken::Run(run) => Some(run),
                            Woken::Entry => None,
                            Woken::Deleted => {
                                store::StoredTask::delete_by_id(
                                    tx,
                                    id.as_uuid().as_bytes().to_vec(),
                                )
                                .await?;
                                return Ok(Some(true));
                            }
                        };
                        let fresh = store::read_task(tx, id, None).await?;
                        if let Some(next) = decisions::decide(&fresh.state, Command::Delivered(run))
                        {
                            store::save_task(tx, id, next).await?;
                        }
                        Ok(Some(false))
                    })
                },
                move |ws, &removed| {
                    if let Some(removed) = removed {
                        let _ = changed.send(());
                        if removed {
                            ws.task_removed(id, None);
                        } else {
                            ws.task_upserted(id, Some(parent));
                        }
                    }
                },
            )
            .await?;
        Ok(())
    }

    /// The child retains the outbox row until the parent acknowledges its
    /// durable wake. Local continuations deliver directly to the parent thread
    /// in one transaction without constructing a peer [`FollowUp`] RPC.
    pub(super) async fn send_follow_up(
        &self,
        environment: &str,
        task: &TaskId,
        run: RunId,
    ) -> Result<bool, Error> {
        let env_owned = environment.to_owned();
        let task_owned = *task;
        let Some((thread, text)) = self
            .workspace
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    store::StoredFollowUp::message(db, &env_owned, task_owned, run).await
                })
            })
            .await?
        else {
            return Ok(true);
        };
        if environment == self.peers.local {
            return self
                .deliver_follow_up(environment, *task, thread, run, text, true)
                .await;
        }
        let request = FollowUp {
            source: self.peers.local.clone(),
            task: *task,
            thread,
            run,
            text,
        };
        let acknowledged = self
            .peers
            .call_if_connected::<FollowUp>(environment, &request, Duration::ZERO)
            .await?;
        if acknowledged {
            let env_owned = environment.to_owned();
            let task_owned = *task;
            self.workspace
                .db
                .orm_write(async move |mut db| {
                    store::StoredFollowUp::acknowledge(&mut db, &env_owned, task_owned, run).await
                })
                .await?;
        }
        Ok(acknowledged)
    }

    /// Deliver the original result first. A stopped parent run can receive
    /// transcript entries, but cannot be woken by a follow-up.
    pub(crate) async fn follow_up(&self, request: FollowUp) -> Result<bool, Error> {
        self.deliver_follow_up(
            &request.source,
            request.task,
            request.thread,
            request.run,
            request.text,
            false,
        )
        .await
    }

    async fn deliver_follow_up(
        &self,
        source: &str,
        task_id: TaskId,
        child: ThreadId,
        run: RunId,
        text: String,
        ack_local: bool,
    ) -> Result<bool, Error> {
        let _delivery = self.delivery.lock().await;
        let source_for_read = source.to_owned();
        let (task, decision) = self
            .workspace
            .db
            .orm_snapshot(move |tx| {
                Box::pin(
                    async move { decide_follow_up(tx, task_id, &source_for_read, child).await },
                )
            })
            .await?;
        let (task, mode) = match (decision, task) {
            (decisions::FollowUp::Later, _) => return Ok(false),
            (decisions::FollowUp::Discard, _) | (_, None) => {
                if ack_local {
                    let env_owned = source.to_owned();
                    self.workspace
                        .db
                        .orm_write(async move |mut db| {
                            store::StoredFollowUp::acknowledge(&mut db, &env_owned, task_id, run)
                                .await
                        })
                        .await?;
                }
                return Ok(true);
            }
            (decisions::FollowUp::Wake(mode), Some(task)) => (task, mode),
        };
        let text = format!(
            "Task {task_id} ({}) on {source} thread {child} continued.\n\n{text}",
            task.title,
        );
        let parent = task.parent;
        let source_for_resolve = source.to_owned();
        let source_for_ack = source.to_owned();
        let wake = NewWake {
            thread: parent,
            task: task_id,
            source: WakeSource::Continuation(run),
            text,
            mode,
        };
        let changed = self.changed.clone();
        let (acknowledged, _) = self
            .workspace
            .wake(
                wake,
                move |tx| {
                    Box::pin(async move {
                        let (_, decision) =
                            decide_follow_up(tx, task_id, &source_for_resolve, child).await?;
                        Ok(match decision {
                            decisions::FollowUp::Wake(mode) => Some(mode),
                            decisions::FollowUp::Later | decisions::FollowUp::Discard => None,
                        })
                    })
                },
                move |tx, woken| {
                    Box::pin(async move {
                        if woken.is_some() {
                            if ack_local {
                                store::StoredFollowUp::acknowledge(
                                    tx,
                                    &source_for_ack,
                                    task_id,
                                    run,
                                )
                                .await?;
                            }
                            return Ok((true, true));
                        }
                        let still_pending = match store::read_task(tx, task_id, None).await {
                            Ok(task) => matches!(
                                task.state.delivery,
                                crate::workspace::decisions::tasks::Delivery::Owed(_)
                            ),
                            Err(Error::NoTask(_)) => false,
                            Err(error) => return Err(error),
                        };
                        let acknowledged = !still_pending;
                        if acknowledged && ack_local {
                            store::StoredFollowUp::acknowledge(tx, &source_for_ack, task_id, run)
                                .await?;
                        }
                        Ok((acknowledged, false))
                    })
                },
                move |ws, &(_, notified)| {
                    if notified {
                        let _ = changed.send(());
                        ws.task_upserted(task_id, Some(parent));
                    }
                },
            )
            .await?;
        Ok(acknowledged)
    }

    /// Reads local run family progress directly without the peer RPC layer,
    /// recording and applying family cancellation when `cancel` is true.
    pub(super) async fn local_progress(
        &self,
        thread: ThreadId,
        run: RunId,
        cancel: bool,
    ) -> Result<Option<viz_protocol::Run>, Error> {
        let (run_progress, active_to_stop) = self.progress_once(None, thread, run, cancel).await?;
        if let Some(active) = active_to_stop {
            self.workspace.stop_family_runs(thread, &active).await?;
        }
        Ok(run_progress)
    }

    /// Immediately records a stop for a locally delegated child family and
    /// stops its queued/active runs.
    pub(super) async fn record_and_stop_local(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> Result<(), Error> {
        let (_, active_to_stop) = self.progress_once(None, thread, run, true).await?;
        if let Some(active) = active_to_stop {
            self.workspace.stop_family_runs(thread, &active).await?;
        }
        Ok(())
    }

    pub(crate) async fn progress(
        &self,
        peer: &str,
        request: ProgressRequest,
    ) -> Result<ProgressResult, Error> {
        let ProgressRequest {
            thread,
            run,
            cancel,
            wait_ms,
        } = request;
        let wait = wait_ms
            .filter(|&ms| ms > 0)
            .map(|ms| Duration::from_millis(ms).min(MAX_PROGRESS_WAIT));
        let mut runs = self.workspace.subscribe();
        let mut tasks = self.changed.subscribe();
        let (initial, _) = self.progress_once(Some(peer), thread, run, cancel).await?;
        let Some(wait) = wait else {
            return Ok(ProgressResult { run: initial });
        };
        let Some(initial_status) = initial
            .as_ref()
            .map(|run| run.state.status())
            .filter(|status| is_open(*status))
        else {
            return Ok(ProgressResult { run: initial });
        };
        let deadline = time::Instant::now() + wait;
        let timer = time::sleep_until(deadline);
        tokio::pin!(timer);
        loop {
            let woken = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => false,
                () = &mut timer => false,
                () = wait_progress_change(
                    thread,
                    initial_status == RunStatus::Queued,
                    &mut runs,
                    &mut tasks,
                ) => true,
            };
            let (latest, _) = self.progress_once(Some(peer), thread, run, cancel).await?;
            if !woken {
                return Ok(ProgressResult { run: latest });
            }
            let unchanged = latest
                .as_ref()
                .is_some_and(|run| run.state.status() == initial_status);
            if !unchanged {
                return Ok(ProgressResult { run: latest });
            }
        }
    }

    async fn progress_once(
        &self,
        peer: Option<&str>,
        thread: ThreadId,
        run: RunId,
        cancel: bool,
    ) -> Result<(Option<viz_protocol::Run>, Option<Vec<RunId>>), Error> {
        let _delivery = self.delivery.lock().await;
        let read_peer = peer.map(str::to_owned);
        let current = self
            .workspace
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    if let Some(peer) = read_peer {
                        Workspace::require_peer_receipt(tx, &peer, thread, run).await?;
                    }
                    let (family, _) = snapshot(tx, thread, run).await?;
                    let stopped = is_stopping(tx, thread, run).await?;
                    let needs_stop = family.should_record_stop(cancel, stopped);
                    Ok((family.progress(thread, run, stopped), needs_stop))
                })
            })
            .await?;
        if !current.1 {
            return Ok((current.0, None));
        }
        let peer = peer.map(str::to_owned);
        let changed = self.changed.clone();
        let scan = Arc::clone(&self.scan);
        let (run_progress, recorded_stop, _, active) = self
            .workspace
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        if let Some(peer) = peer {
                            Workspace::require_peer_receipt(tx, &peer, thread, run).await?;
                        }
                        let (family, tasks) = snapshot(tx, thread, run).await?;
                        let stopped = is_stopping(tx, thread, run).await?;
                        let recorded_stop = family.should_record_stop(cancel, stopped);
                        let active = if recorded_stop {
                            family.active.clone()
                        } else {
                            Vec::new()
                        };
                        let suppressed = if recorded_stop {
                            StoppedTaskRun::record(tx, thread, run).await?;
                            suppress(tx, tasks).await?
                        } else {
                            Vec::new()
                        };
                        Ok((
                            family.progress(thread, run, stopped || recorded_stop),
                            recorded_stop,
                            suppressed,
                            active,
                        ))
                    })
                },
                move |ws, (_, recorded_stop, suppressed, _)| {
                    for &(task, parent) in suppressed {
                        ws.task_upserted(task, Some(parent));
                    }
                    if *recorded_stop {
                        scan.notify_one();
                        let _ = changed.send(());
                        ws.workspace_resync();
                    }
                },
            )
            .await?;
        Ok((run_progress, recorded_stop.then_some(active)))
    }

    pub(super) async fn drive_stop(
        &self,
        thread: ThreadId,
        run: RunId,
        slots: &tokio::sync::Semaphore,
    ) {
        loop {
            let mut runs = self.workspace.subscribe();
            let mut tasks = self.changed.subscribe();
            let next = {
                let _slot = slots.acquire().await.expect("task slots stay open");
                self.stop_family(thread, run).await
            };
            match next {
                Ok(true) => return,
                Ok(false) => {
                    wait_stop_change(thread, &mut runs, &mut tasks).await;
                }
                Err(error) => {
                    tracing::error!(%thread, %run, %error, "cancelling delegated run tree");
                    time::sleep(POLL).await;
                }
            }
        }
    }

    async fn stop_family(&self, thread: ThreadId, run: RunId) -> Result<bool, Error> {
        let active = {
            let _delivery = self.delivery.lock().await;
            let changed = self.changed.clone();
            let scan = Arc::clone(&self.scan);
            let outcome = self
                .workspace
                .write_and_publish(
                    move |tx| {
                        Box::pin(async move {
                            let (family, tasks) = snapshot(tx, thread, run).await?;
                            if !family.pending() {
                                StoppedTaskRun::finish(tx, thread, run).await?;
                                return Ok(None);
                            }
                            let suppressed = suppress(tx, tasks).await?;
                            Ok(Some((family.active, suppressed)))
                        })
                    },
                    move |ws, outcome| {
                        if let Some((_, suppressed)) = outcome
                            && !suppressed.is_empty()
                        {
                            for &(task, parent) in suppressed {
                                ws.task_upserted(task, Some(parent));
                            }
                            let _ = changed.send(());
                            scan.notify_one();
                        }
                    },
                )
                .await?;
            match outcome {
                Some((active, _)) => active,
                None => return Ok(true),
            }
        };
        self.workspace.stop_family_runs(thread, &active).await?;
        Ok(false)
    }
}

async fn decide_follow_up(
    db: &mut dyn toasty::Executor,
    task_id: TaskId,
    source: &str,
    child: ThreadId,
) -> Result<(Option<store::Stored>, decisions::FollowUp), Error> {
    let task = match store::read_task(db, task_id, None).await {
        Ok(task) if task.environment == source => Some(task),
        Ok(_) | Err(Error::NoTask(_)) => None,
        Err(error) => return Err(error),
    };
    let stopped = match &task {
        Some(task) => match task.parent_run {
            Some(run) => is_stopping(db, task.parent, run).await?,
            None => false,
        },
        None => false,
    };
    let decision = decisions::follow_up(task.as_ref().map(|task| &task.state), child, stopped)?;
    Ok((task, decision))
}

async fn wait_progress_change(
    thread: ThreadId,
    queued: bool,
    runs: &mut broadcast::Receiver<Change>,
    tasks: &mut broadcast::Receiver<()>,
) {
    let workspace_event = async {
        loop {
            match runs.recv().await {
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
    let task_event = async {
        match tasks.recv().await {
            Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    };
    tokio::select! {
        () = workspace_event => {},
        () = task_event => {},
    }
}

async fn wait_stop_change(
    thread: ThreadId,
    runs: &mut broadcast::Receiver<Change>,
    tasks: &mut broadcast::Receiver<()>,
) {
    let workspace_event = async {
        loop {
            match runs.recv().await {
                Ok(
                    Change::Settled(settled)
                    | Change::Entity {
                        change: EntityChange::ThreadRemoved(settled),
                        ..
                    },
                ) if settled == thread => return,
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
    let task_event = async {
        match tasks.recv().await {
            Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    };
    tokio::select! {
        () = workspace_event => {},
        () = task_event => {},
    }
}
