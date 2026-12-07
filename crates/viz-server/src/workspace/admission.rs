//! Static admission control for harness work.
//!
//! Each quota group admits at most its configured `active` number of running
//! attempts. Groups are configured by the server and assigned to a harness,
//! optionally per model, so several harnesses that share a provider quota can
//! share one limit. A model is matched by the raw value the harness configures,
//! never by its display label.
//!
//! SQLite is the authority. A claim counts the group's `running` runs in the
//! same write transaction that starts the run, and ending a run releases its
//! slot. A refused claim records the wait on the thread row (`capacity_group`,
//! `capacity_position`), which is what `ThreadState.capacity` reads: there is
//! no in-memory slot table or queue snapshot that can drift from the database.
//!
//! Fairness orders only threads that have a recorded wait. A new claimant that
//! finds an earlier wait records its own wait and gives way, so it cannot
//! overtake a thread that was already waiting. A thread whose worker never
//! reaches its claim never records a wait, so it cannot hold up the group.
//! Wakes are targeted: ending a grouped run wakes only the threads whose stored
//! wait names the run's group, and a start that leaves room wakes just the
//! earliest remaining waiter so a free slot cannot sit idle.
//!
//! Ungrouped work bypasses admission entirely: no count, no wait, no wake. A
//! harness that reports unprompted work likewise bypasses it, because the
//! provider already ran that work before viz could refuse it.

use sqlx::SqliteConnection;
use viz_protocol::ThreadId;

use super::{Workspace, db::Tx, store};
use crate::{error::Error, wire::RunId, workspace::StoredId};

/// The group a queued run may occupy.
pub(super) enum Grant {
    Ungrouped,
    Grouped(String),
}

impl Grant {
    pub(super) fn group(&self) -> Option<&str> {
        match self {
            Self::Ungrouped => None,
            Self::Grouped(group) => Some(group),
        }
    }
}

impl Workspace {
    /// Resolve and record admission in the transaction that starts the run.
    /// Only the claimant's session is decoded.
    pub(super) async fn admit_run(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Option<Grant>, Error> {
        if self.quota_groups.is_empty() {
            return Ok(Some(Grant::Ungrouped));
        }
        let __sqlx_arg53_0 = thread.stored();
        let row = sqlx::query!(
            "SELECT harness, session FROM threads WHERE id = ?1",
            __sqlx_arg53_0,
        )
        .fetch_one(&mut *db)
        .await?;
        let (harness, session) = (row.harness, row.session);
        let Some(harness) = self.harnesses.get(&harness) else {
            return Ok(Some(Grant::Ungrouped));
        };
        let model = store::session_model(thread, &session);
        let group = model
            .as_deref()
            .or(harness.model.as_deref())
            .and_then(|model| harness.quota_models.get(model))
            .or(harness.quota_group.as_ref());
        let Some(group) = group else {
            return Ok(Some(Grant::Ungrouped));
        };
        if self.quota_has_room(db, group).await?
            && next_waiter(db, group)
                .await?
                .is_none_or(|first| first == thread)
        {
            return Ok(Some(Grant::Grouped(group.clone())));
        }
        let __sqlx_arg54_0 = thread.stored();
        let __sqlx_arg54_1 = group;
        sqlx::query!(
            "UPDATE threads
             SET capacity_position = (
                 SELECT COALESCE(MAX(capacity_position), 0) + 1
                 FROM threads WHERE capacity_group = ?2
             ), capacity_group = ?2
             WHERE id = ?1 AND capacity_group IS NOT ?2",
            __sqlx_arg54_0,
            __sqlx_arg54_1,
        )
        .execute(&mut *db)
        .await?;
        Ok(None)
    }

    /// Passes available capacity to the oldest remaining waiter after commit.
    pub(super) async fn wake_quota(&self, tx: &mut Tx<'_>, group: &str) -> Result<(), Error> {
        if self.quota_groups.contains_key(group)
            && self.quota_has_room(tx, group).await?
            && let Some(next) = next_waiter(tx, group).await?
        {
            let supervisor = self.supervisor.clone();
            tx.after(move || super::worker::wake(&supervisor, next));
        }
        Ok(())
    }

    async fn quota_has_room(&self, db: &mut SqliteConnection, group: &str) -> Result<bool, Error> {
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs WHERE quota_group = ?1 AND status = 'running'",
        )
        .bind(group)
        .fetch_one(db)
        .await?;
        Ok(active < self.quota_groups[group])
    }
}

async fn next_waiter(db: &mut SqliteConnection, group: &str) -> Result<Option<ThreadId>, Error> {
    let id: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM threads WHERE capacity_group = ?1
         ORDER BY capacity_position LIMIT 1",
    )
    .bind(group)
    .fetch_optional(db)
    .await?;
    match id {
        Some(id) => Ok(Some(ThreadId::from_stored(&id)?)),
        None => Ok(None),
    }
}

pub(super) async fn waiting_group(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<String>, Error> {
    Ok(
        sqlx::query_scalar("SELECT capacity_group FROM threads WHERE id = ?1")
            .bind(thread.stored())
            .fetch_optional(db)
            .await?
            .flatten(),
    )
}

/// The current waiters to wake after a slot release commits.
pub(super) async fn released(
    db: &mut SqliteConnection,
    run: RunId,
) -> Result<Vec<ThreadId>, Error> {
    let ids: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT t.id FROM runs AS r JOIN threads AS t ON t.capacity_group = r.quota_group
         WHERE r.id = ?1",
    )
    .bind(run.stored())
    .fetch_all(db)
    .await?;
    ids.iter().map(|id| ThreadId::from_stored(id)).collect()
}

/// Ends a thread's wait after it started or lost its pending queue.
pub(super) async fn clear_wait(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    let __sqlx_arg55_0 = thread.stored();
    sqlx::query!(
        "UPDATE threads SET capacity_group = NULL, capacity_position = NULL
         WHERE id = ?1 AND capacity_group IS NOT NULL",
        __sqlx_arg55_0,
    )
    .execute(db)
    .await?;
    Ok(())
}
