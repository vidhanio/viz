//! Apply triage decisions, and let time pass for threads nobody touches.

use std::{sync::Arc, time::Duration};

use tokio::time;
use viz_protocol::{RetitleThread, ThreadUpdated, TriageThread, Triaged};

use super::{Workspace, runs, store};
use crate::{
    acp::Housekeeping,
    error::Error,
    workspace::decisions::{lifecycle, threads},
};

/// The longest wait between looks at the clock; a suspended machine may have
/// slept through a timer.
const LOOK: Duration = Duration::from_mins(1);

impl Workspace {
    pub(super) async fn triage(self: &Arc<Self>, request: TriageThread) -> Result<Triaged, Error> {
        let TriageThread { thread, action } = request;
        let (prior, lifecycle, binding) = self
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let (prior, activity) = store::lifecycle(tx, thread).await?;
                        let lifecycle =
                            lifecycle::triage(&prior, action, activity.working, store::now())?;
                        store::save_lifecycle(tx, thread, &lifecycle).await?;
                        let binding = store::StoredThread::require(tx, thread)
                            .await?
                            .into_binding()?;
                        Ok((prior, lifecycle, binding))
                    })
                },
                move |ws, _| {
                    ws.due.notify_one();
                    ws.relist(thread);
                },
            )
            .await?;
        if lifecycle.archived != prior.archived {
            let command = if lifecycle.archived {
                Housekeeping::Archive
            } else {
                Housekeeping::Unarchive
            };
            self.housekeep(&binding, command);
        }
        Ok(Triaged { prior, lifecycle })
    }

    pub(super) async fn retitle(
        self: &Arc<Self>,
        request: RetitleThread,
    ) -> Result<ThreadUpdated, Error> {
        let RetitleThread { thread } = request;
        let updated = self
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let record = store::StoredThread::require(tx, thread).await?;
                        let harness = record.saved_session()?.title;
                        let prior = record.metadata();
                        let prompt = runs::replay_prompts(tx, thread, false)
                            .await?
                            .pop()
                            .map(|turn| turn.prompt);
                        let next =
                            threads::retitle(prior.clone(), harness.as_deref(), prompt.as_deref());
                        store::save_metadata(tx, thread, &next).await?;
                        Ok(store::updated(&prior, &next))
                    })
                },
                move |ws, _| ws.relist(thread),
            )
            .await?;
        Ok(updated)
    }

    /// Wake and settle threads as their time comes, running convergent
    /// reconciliation for blobs and orphaned directories each
    /// cycle.
    pub(super) async fn keep_time(self: Arc<Self>) {
        loop {
            self.reconcile_periodic().await;
            let wait = match self.pass_time().await {
                Ok(wait) => wait,
                Err(error) => {
                    tracing::error!(%error, "settling and waking threads");
                    LOOK
                }
            };
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = self.due.notified() => {},
                () = time::sleep(wait) => {},
            }
        }
    }

    async fn pass_time(self: &Arc<Self>) -> Result<Duration, Error> {
        let (wait, _) = self
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let now = store::now();
                        let mut wait = LOOK;
                        let mut changed = Vec::new();
                        for thread in store::standings(tx).await? {
                            let policy = lifecycle::project_policy(thread.auto_settle);
                            let current = &thread.lifecycle;
                            if let Some(next) =
                                lifecycle::on_time(current, &thread.activity, policy, now)
                            {
                                store::save_lifecycle(tx, thread.thread, &next).await?;
                                changed.push(thread.thread);
                            } else if let Some(until) = current.snoozed_until {
                                let left = u64::try_from(until - now).unwrap_or_default();
                                wait = wait.min(Duration::from_millis(left));
                            }
                        }
                        Ok((wait, changed))
                    })
                },
                |ws, (_, changed)| {
                    for &thread in changed {
                        ws.relist(thread);
                    }
                },
            )
            .await?;
        Ok(wait)
    }
}
