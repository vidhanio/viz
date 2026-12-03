//! Thread triage decisions.

use std::sync::Arc;

use viz_protocol::{TriageThread, Triaged};

use super::{Workspace, store};
use crate::{acp::Housekeeping, error::Error, workspace::decisions::lifecycle};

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
            match self.workers.get(thread) {
                Some(driver) => driver.housekeep(binding, command),
                None => self.housekeep(&binding, command),
            }
        }
        Ok(Triaged { prior, lifecycle })
    }
}
