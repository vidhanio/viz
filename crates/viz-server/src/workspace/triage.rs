//! Apply triage decisions, and let time pass for threads nobody touches.

use std::{collections::HashMap, sync::Arc, time::Duration};

use tokio::time;
use viz_core::{lifecycle, threads};
use viz_protocol::{RetitleThread, ThreadUpdated, TriageThread, Triaged};

use super::{Workspace, sql::row, store};
use crate::{acp::Housekeeping, error::Error};

/// The longest wait between looks at the clock; a suspended machine may have
/// slept through a timer.
const LOOK: Duration = Duration::from_mins(1);

impl Workspace {
    pub(super) async fn triage(&self, request: TriageThread) -> Result<Triaged, Error> {
        let TriageThread { thread, action } = request;
        let (prior, lifecycle, binding) = self
            .db
            .write_tx(move |tx| {
                let (prior, activity) = store::lifecycle(tx, thread)?;
                let lifecycle = lifecycle::triage(&prior, action, activity.working, store::now())?;
                store::save_lifecycle(tx, thread, &lifecycle)?;
                let binding = store::binding(tx, thread)?;
                Ok((prior, lifecycle, binding))
            })
            .await?;
        if lifecycle.archived != prior.archived {
            let command = if lifecycle.archived {
                Housekeeping::Archive
            } else {
                Housekeeping::Unarchive
            };
            self.housekeep(&binding, command);
        }
        self.due.notify_one();
        self.relist(thread);
        Ok(Triaged { prior, lifecycle })
    }

    pub(super) async fn retitle(&self, request: RetitleThread) -> Result<ThreadUpdated, Error> {
        let RetitleThread { thread } = request;
        let updated = self
            .db
            .write_tx(move |tx| {
                let (prior, _) = store::metadata(tx, thread)?;
                let mut sources = row(
                    tx,
                    "SELECT json_extract(session, '$.title'), (SELECT prompt FROM runs
                        WHERE thread = t.id AND kind = 'prompt' AND NOT EXISTS (
                            SELECT 1 FROM entries e WHERE e.id = runs.prompt_entry
                                AND json_extract(e.data, '$.kind') = 'resumed'
                        ) ORDER BY id DESC LIMIT 1)
                     FROM threads AS t WHERE id = ?1",
                    [thread.into()],
                )?
                .ok_or(Error::NoThread(thread))?;
                let harness = sources.opt_str(0)?;
                let prompt = sources
                    .opt_str(1)?
                    .map(|json| store::from_json::<viz_protocol::Prompt>(&json))
                    .transpose()?
                    .map(|prompt| prompt.display_text());
                let next = threads::retitle(prior.clone(), harness.as_deref(), prompt.as_deref());
                store::save_metadata(tx, thread, &next)?;
                Ok(store::updated(&prior, &next))
            })
            .await?;
        self.relist(thread);
        Ok(updated)
    }

    /// Wake and settle threads as their time comes, running convergent
    /// reconciliation for checkpoints, blobs, and orphaned directories each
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

    /// Finished pull requests are checked against each checkout's `HEAD`
    /// before entering the SQLite writer; the decisions use the standings read
    /// inside the write transaction.
    async fn pass_time(&self) -> Result<Duration, Error> {
        let candidates = self.db.read(|conn| store::standings(conn)).await?;
        let mut pulls = HashMap::new();
        for thread in candidates {
            if let Some(pull) = self.finished_pull(thread.thread, &thread.cwd).await {
                pulls.insert(thread.thread, (thread.cwd, pull));
            }
        }
        let (wait, changed) = self
            .db
            .write_tx(move |tx| {
                let now = store::now();
                let mut wait = LOOK;
                let mut changed = Vec::new();
                for mut thread in store::standings(tx)? {
                    let policy = lifecycle::project_policy(thread.auto_settle);
                    let current = &thread.lifecycle;
                    thread.activity.pull_request = pulls
                        .remove(&thread.thread)
                        .filter(|(cwd, _)| *cwd == thread.cwd)
                        .map(|(_, pull)| pull);
                    if let Some(next) = lifecycle::on_time(current, &thread.activity, policy, now) {
                        store::save_lifecycle(tx, thread.thread, &next)?;
                        changed.push(thread.thread);
                    } else if let Some(until) = current.snoozed_until {
                        let left = u64::try_from(until - now).unwrap_or_default();
                        wait = wait.min(Duration::from_millis(left));
                    }
                }
                Ok((wait, changed))
            })
            .await?;
        for thread in changed {
            self.relist(thread);
        }
        Ok(wait)
    }
}
