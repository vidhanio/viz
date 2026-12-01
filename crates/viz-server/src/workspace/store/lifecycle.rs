//! Thread lifecycles, and the activity triage is decided on.

use std::collections::HashMap;

use toasty::{Executor, stmt::Value};
use viz_protocol::{Lifecycle, RunStatus, Standing, ThreadId, ThreadStatus};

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
        let status = threads::status(self.working, thread.setup_failed, self.last);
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

/// Correlated counts and latest rows keep thread listing to a bounded number of
/// queries.
pub(super) async fn activities(
    db: &mut dyn Executor,
    thread: Option<ThreadId>,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<HashMap<ThreadId, StoredActivity>, Error> {
    let mut sql = String::from(
        "SELECT t.id,
            EXISTS (SELECT 1 FROM runs WHERE thread = t.id AND status IN ('queued','running')),
            (SELECT status FROM runs WHERE thread = t.id AND end_entry IS NOT NULL ORDER BY end_entry DESC LIMIT 1),
            (SELECT count(*) FROM agent_tasks WHERE parent = t.id AND status IN ('queued','running')),
            EXISTS (SELECT 1 FROM run_requests WHERE thread = t.id AND pending)
         FROM threads AS t WHERE 1 = 1",
    );
    if thread.is_some() {
        sql.push_str(" AND t.id = ?");
    }
    if archived.is_some() {
        sql.push_str(" AND t.archived = ?");
    }
    if project.is_some() {
        sql.push_str(" AND t.project = ?");
    }
    let mut query = toasty::sql::query(sql);
    if let Some(thread) = thread {
        query = query.bind(thread.as_uuid().as_bytes().to_vec());
    }
    if let Some(archived) = archived {
        query = query.bind(i64::from(archived));
    }
    if let Some(project) = project {
        query = query.bind(project);
    }
    query
        .exec(db)
        .await?
        .into_iter()
        .map(|value| {
            let Value::Record(record) = value else {
                return Err(Error::corrupt("expected thread activity record"));
            };
            let [
                Value::Bytes(id),
                Value::I64(working),
                last,
                Value::I64(waiting_on),
                Value::I64(awaiting_question),
            ] = <[Value; 5]>::try_from(record.fields)
                .map_err(|_| Error::corrupt("unexpected thread activity width"))?
            else {
                return Err(Error::corrupt("unexpected thread activity types"));
            };
            let last = match last {
                Value::Null => None,
                Value::String(status) => Some(runs::decode_status(&status)?),
                _ => return Err(Error::corrupt("unexpected last run status")),
            };
            Ok((
                ThreadId::from_uuid(uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?),
                StoredActivity {
                    working: working != 0,
                    last,
                    waiting_on: u32::try_from(waiting_on).unwrap_or(u32::MAX),
                    awaiting_question: awaiting_question != 0,
                },
            ))
        })
        .collect()
}

pub(super) async fn activity(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<StoredActivity, Error> {
    activities(db, Some(thread), None, None)
        .await?
        .remove(&thread)
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) async fn lifecycle(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<(Lifecycle, Activity), Error> {
    let record = StoredThread::require(db, thread).await?;
    let (activity, _) = activity(db, thread).await?.into_activity(&record);
    Ok((record.lifecycle(), activity))
}

pub(in crate::workspace) async fn save_lifecycle(
    db: &mut dyn Executor,
    thread: ThreadId,
    lifecycle: &Lifecycle,
) -> Result<(), Error> {
    let settled_at = match lifecycle.standing {
        Standing::Open => None,
        Standing::Settled { at } => Some(at),
    };
    StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .update()
        .settled_at(settled_at)
        .archived(lifecycle.archived)
        .unread(lifecycle.unread)
        .exec(db)
        .await?;
    Ok(())
}
