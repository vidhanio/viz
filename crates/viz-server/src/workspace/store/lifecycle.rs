//! Thread lifecycles, and the activity triage is decided on.

use std::collections::HashMap;

use rusqlite::{Connection, params};
use viz_protocol::{Lifecycle, RunStatus, ThreadId, ThreadStatus};

use super::StoredThread;
use crate::{
    error::Error,
    workspace::{
        decisions::{lifecycle::Activity, threads},
        runs,
    },
};

pub(super) struct StoredActivity {
    working: bool,
    last: Option<RunStatus>,
    waiting_on: u32,
    awaiting_question: bool,
}

impl StoredActivity {
    pub(super) fn into_activity(self, thread: &StoredThread) -> (Activity, ThreadStatus) {
        let status = threads::status(self.working, thread.setup_failed(), self.last);
        (
            Activity {
                working: self.working,
                failed: status == ThreadStatus::Failed,
                awaiting_question: self.awaiting_question,
                waiting_on: self.waiting_on,
                updated_at: thread.updated_at,
                last_input_at: thread.last_input_at,
            },
            status,
        )
    }
}

/// Reads every listed thread's activity in one query, counting the tasks each
/// thread delegated that are still running.
pub(super) fn activities(
    db: &Connection,
    thread: Option<ThreadId>,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<HashMap<ThreadId, StoredActivity>, Error> {
    db.prepare_cached(&format!(
        "SELECT t.id,
            EXISTS (SELECT 1 FROM runs AS r WHERE r.thread = t.id AND {PENDING_RUN}),
            (SELECT status FROM runs WHERE thread = t.id AND end_entry IS NOT NULL
                ORDER BY end_entry DESC LIMIT 1),
            (SELECT count(DISTINCT child) FROM delegated_runs WHERE parent = t.id AND status IN ('pending', 'running')),
            EXISTS (SELECT 1 FROM run_requests WHERE thread = t.id AND pending = 1)
         FROM threads AS t
         WHERE (?1 IS NULL OR t.id = ?1)
           AND (?2 IS NULL OR t.archived = ?2)
           AND (?3 IS NULL OR t.project = ?3)",
        PENDING_RUN = crate::workspace::runs::PENDING_RUN,
    ))?
    .query_map(params![thread, archived, project], |row| {
        Ok((
            row.get::<_, ThreadId>(0)?,
            row.get::<_, bool>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, bool>(4)?,
        ))
    })?
    .map(|row| {
        let (id, working, last, waiting_on, awaiting_question) = row?;
        Ok((
            id,
            StoredActivity {
                working,
                last: last.as_deref().map(runs::decode_status).transpose()?,
                waiting_on: u32::try_from(waiting_on).unwrap_or(u32::MAX),
                awaiting_question,
            },
        ))
    })
    .collect()
}

pub(super) fn activity(db: &Connection, thread: ThreadId) -> Result<StoredActivity, Error> {
    activities(db, Some(thread), None, None)?
        .remove(&thread)
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) fn lifecycle(
    db: &Connection,
    thread: ThreadId,
) -> Result<(Lifecycle, Activity), Error> {
    let record = StoredThread::require(db, thread)?;
    let (activity, _) = activity(db, thread)?.into_activity(&record);
    Ok((record.lifecycle(), activity))
}
