//! Thread triage decisions.

use std::sync::Arc;

use viz_protocol::{TriageThread, Triaged};

use super::{Workspace, store, worker::ThreadMsg};
use crate::{acp::Housekeeping, error::Error, workspace::decisions::lifecycle};

impl Workspace {
    pub(super) async fn triage(self: &Arc<Self>, request: TriageThread) -> Result<Triaged, Error> {
        let TriageThread { thread, action } = request;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let (prior, activity) = store::lifecycle(tx, thread).await?;
                let lifecycle = lifecycle::triage(&prior, action, activity.working, store::now())?;
                store::save_lifecycle(tx, thread, &lifecycle).await?;
                let housekeeping = if lifecycle.archived == prior.archived {
                    None
                } else {
                    let binding = store::StoredThread::require(tx, thread)
                        .await?
                        .into_binding();
                    let command = if lifecycle.archived {
                        Housekeeping::Archive
                    } else {
                        Housekeeping::Unarchive
                    };
                    Some(ThreadMsg::Housekeep(Box::new(binding), command))
                };
                tx.after(move || {
                    ws.relist(thread);
                    if let Some(message) = housekeeping {
                        ws.post(thread, message);
                    }
                });
                Ok(Triaged { prior, lifecycle })
            })
            .await
    }
}
