//! Thread lifecycles, and the activity triage is decided on.

use std::collections::HashMap;

use sqlx::SqliteConnection;
use viz_protocol::{Lifecycle, RunStatus, ThreadId, ThreadStatus};

use super::StoredThread;
use crate::{
    error::Error,
    workspace::{
        StoredId,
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
pub(super) async fn activities(
    db: &mut SqliteConnection,
    thread: Option<ThreadId>,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<HashMap<ThreadId, StoredActivity>, Error> {
    let __sqlx_arg90_0 = thread.map(StoredId::stored);
    let __sqlx_arg90_1 = archived;
    let __sqlx_arg90_2 = project;
    let rows = sqlx::query!(
        "SELECT t.id,
            EXISTS (SELECT 1 FROM pending_runs AS p WHERE p.thread = t.id)
                AS \"working!: bool\",
            (SELECT status FROM runs WHERE thread = t.id AND end_entry IS NOT NULL
                ORDER BY end_entry DESC LIMIT 1) AS last,
            (SELECT count(DISTINCT child) FROM delegated_runs
                WHERE parent = t.id AND status IN ('pending', 'running'))
                AS \"waiting_on!: i64\",
            EXISTS (SELECT 1 FROM run_requests WHERE thread = t.id AND pending = 1)
                AS \"awaiting_question!: bool\"
         FROM threads AS t
         WHERE (?1 IS NULL OR t.id = ?1)
           AND (?2 IS NULL OR t.archived = ?2)
           AND (?3 IS NULL OR t.project = ?3)",
        __sqlx_arg90_0,
        __sqlx_arg90_1,
        __sqlx_arg90_2,
    )
    .fetch_all(db)
    .await?;
    let mut activities = HashMap::with_capacity(rows.len());
    for row in rows {
        let id = ThreadId::from_stored(&row.id)?;
        let last = row.last.as_deref().map(runs::decode_status).transpose()?;
        activities.insert(
            id,
            StoredActivity {
                working: row.working,
                last,
                waiting_on: u32::try_from(row.waiting_on).unwrap_or(u32::MAX),
                awaiting_question: row.awaiting_question,
            },
        );
    }
    Ok(activities)
}

pub(super) async fn activity(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<StoredActivity, Error> {
    activities(db, Some(thread), None, None)
        .await?
        .remove(&thread)
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) async fn lifecycle(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(Lifecycle, Activity), Error> {
    let record = StoredThread::require(db, thread).await?;
    let (activity, _) = activity(db, thread).await?.into_activity(&record);
    Ok((record.lifecycle(), activity))
}
