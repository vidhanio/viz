//! Triage decisions, and the periodic reconciliation pass.

use std::{sync::Arc, time::Duration};

use tokio::time;
use viz_protocol::{TriageThread, Triaged};

use super::{Workspace, store};
use crate::{acp::Housekeeping, error::Error, workspace::decisions::lifecycle};

/// How often reconciliation runs.
const RECONCILE_EVERY: Duration = Duration::from_mins(1);

impl Workspace {
    pub(super) async fn triage(self: &Arc<Self>, request: TriageThread) -> Result<Triaged, Error> {
        let TriageThread { thread, action } = request;
        let ws = Arc::clone(self);
        let (prior, lifecycle, binding) = self
            .db
            .write(move |tx| {
                let (prior, activity) = store::lifecycle(tx, thread)?;
                let lifecycle = lifecycle::triage(&prior, action, activity.working, store::now())?;
                store::save_lifecycle(tx, thread, &lifecycle)?;
                let binding = store::StoredThread::require(tx, thread)?.into_binding();
                tx.after(move || ws.relist(thread));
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
        Ok(Triaged { prior, lifecycle })
    }

    /// Reconciles the workspace's files and checkouts until shutdown.
    pub(super) async fn reconcile_forever(self: Arc<Self>) {
        loop {
            self.reconcile_periodic().await;
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = time::sleep(RECONCILE_EVERY) => {},
            }
        }
    }
}
