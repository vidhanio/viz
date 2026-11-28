//! Interpret settled results, continuation outboxes, and durable stop requests.
//! The delivery lease serializes prompt wakes against family cancellation.

use std::time::Duration;

use tokio::{sync::broadcast, time};
use viz_protocol::{
    RunId, TaskId, ThreadId,
    peer::{FollowUp, ProgressRequest, ProgressResult},
};

use super::{
    POLL, Tasks,
    store::{self, StoppedTaskRun, is_stopping, snapshot, suppress},
};
use crate::{
    error::Error,
    workspace::{
        Change, EntityChange, NewWake, Woken,
        decisions::tasks::{self as decisions, Command, Step, WakeSource},
    },
};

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
        let outcome = self
            .workspace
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
            )
            .await?;
        match outcome {
            Some(true) => self.signal_removed(&task.id, None),
            Some(false) => self.signal_upsert(&task.id, Some(parent)),
            None => {}
        }
        Ok(())
    }

    /// The child retains the outbox row until the parent acknowledges its
    /// durable wake. Retrying uses the same (task, continuation run) key.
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
        let request = FollowUp {
            source: self.peers.local.clone(),
            task: *task,
            thread,
            run,
            text,
        };
        let acknowledged = if environment == self.peers.local {
            self.follow_up(request).await?
        } else {
            self.peers
                .call::<FollowUp>(environment, &request, Duration::ZERO)
                .await?
        };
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
        let _delivery = self.delivery.lock().await;
        let task_id = request.task;
        let source = request.source.clone();
        let child = request.thread;
        let (task, decision) = self
            .workspace
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move { decide_follow_up(tx, task_id, &source, child).await })
            })
            .await?;
        let (task, mode) = match (decision, task) {
            (decisions::FollowUp::Later, _) => return Ok(false),
            (decisions::FollowUp::Discard, _) | (_, None) => return Ok(true),
            (decisions::FollowUp::Wake(mode), Some(task)) => (task, mode),
        };
        let text = format!(
            "Task {} ({}) on {} thread {} continued.\n\n{}",
            request.task, task.title, request.source, request.thread, request.text,
        );
        let parent = task.parent;
        let source_for_tx = request.source;
        let wake = NewWake {
            thread: parent,
            task: task_id,
            source: WakeSource::Continuation(request.run),
            text,
            mode,
        };
        let (acknowledged, notified) = self
            .workspace
            .wake(
                wake,
                move |tx| {
                    Box::pin(async move {
                        let (_, decision) =
                            decide_follow_up(tx, task_id, &source_for_tx, child).await?;
                        Ok(match decision {
                            decisions::FollowUp::Wake(mode) => Some(mode),
                            decisions::FollowUp::Later | decisions::FollowUp::Discard => None,
                        })
                    })
                },
                move |tx, woken| {
                    Box::pin(async move {
                        if woken.is_some() {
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
                        Ok((!still_pending, false))
                    })
                },
            )
            .await?;
        if notified {
            self.signal_upsert(&task_id, Some(parent));
        }
        Ok(acknowledged)
    }

    pub(crate) async fn progress(&self, request: ProgressRequest) -> Result<ProgressResult, Error> {
        let ProgressRequest {
            thread,
            run,
            cancel,
        } = request;
        let _delivery = self.delivery.lock().await;
        let current = self
            .workspace
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    {
                        let (family, _) = snapshot(tx, thread, run).await?;
                        let stopped = is_stopping(tx, thread, run).await?;
                        let needs_stop = family.should_record_stop(cancel, stopped);
                        Ok((family.progress(thread, run, stopped), needs_stop))
                    }
                })
            })
            .await?;
        if !current.1 {
            return Ok(ProgressResult { run: current.0 });
        }
        let (run_progress, recorded_stop, suppressed) = self
            .workspace
            .db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    let (family, tasks) = snapshot(tx, thread, run).await?;
                    let stopped = is_stopping(tx, thread, run).await?;
                    let recorded_stop = family.should_record_stop(cancel, stopped);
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
                    ))
                })
            })
            .await?;
        for (task, parent) in suppressed {
            self.signal_upsert(&task, Some(parent));
        }
        if recorded_stop {
            self.scan.notify_one();
            self.signal_resync();
        }
        Ok(ProgressResult { run: run_progress })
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
        let (active, suppressed) = {
            let _delivery = self.delivery.lock().await;
            let outcome = self
                .workspace
                .db
                .orm_write_tx(move |tx| {
                    Box::pin(async move {
                        let (family, tasks) = snapshot(tx, thread, run).await?;
                        if !family.pending() {
                            StoppedTaskRun::finish(tx, thread, run).await?;
                            return Ok(None);
                        }
                        let suppressed = suppress(tx, tasks).await?;
                        Ok(Some((family.active, suppressed)))
                    })
                })
                .await?;
            match outcome {
                Some(pair) => pair,
                None => return Ok(true),
            }
        };
        if !suppressed.is_empty() {
            for (task, parent) in suppressed {
                self.signal_upsert(&task, Some(parent));
            }
            self.scan.notify_one();
        }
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
