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

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, params};
use viz_protocol::ThreadId;

use super::{Workspace, db::Tx, store};
use crate::{error::Error, wire::RunId};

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
    pub(super) fn admit_run(
        &self,
        db: &Connection,
        thread: ThreadId,
    ) -> Result<Option<Grant>, Error> {
        if self.quota_groups.is_empty() {
            return Ok(Some(Grant::Ungrouped));
        }
        let (harness, session): (String, String) = db
            .prepare_cached("SELECT harness, session FROM threads WHERE id = ?1")?
            .query_row([thread], |row| Ok((row.get(0)?, row.get(1)?)))?;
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
        if self.quota_has_room(db, group)?
            && next_waiter(db, group)?.is_none_or(|first| first == thread)
        {
            return Ok(Some(Grant::Grouped(group.clone())));
        }
        db.prepare_cached(
            "UPDATE threads
             SET capacity_position = (
                 SELECT COALESCE(MAX(capacity_position), 0) + 1
                 FROM threads WHERE capacity_group = ?2
             ), capacity_group = ?2
             WHERE id = ?1 AND capacity_group IS NOT ?2",
        )?
        .execute(params![thread, group])?;
        Ok(None)
    }

    /// Passes available capacity to the oldest remaining waiter after commit.
    pub(super) fn wake_quota(&self, tx: &mut Tx<'_>, group: &str) -> Result<(), Error> {
        if self.quota_groups.contains_key(group)
            && self.quota_has_room(tx, group)?
            && let Some(next) = next_waiter(tx, group)?
        {
            let workers = Arc::clone(&self.workers);
            tx.after(move || workers.wake(next));
        }
        Ok(())
    }

    fn quota_has_room(&self, db: &Connection, group: &str) -> Result<bool, Error> {
        let active: i64 = db
            .prepare_cached(
                "SELECT COUNT(*) FROM runs WHERE quota_group = ?1 AND status = 'running'",
            )?
            .query_row([group], |row| row.get(0))?;
        Ok(active < self.quota_groups[group])
    }
}

fn next_waiter(db: &Connection, group: &str) -> Result<Option<ThreadId>, Error> {
    Ok(db
        .prepare_cached(
            "SELECT id FROM threads WHERE capacity_group = ?1
             ORDER BY capacity_position LIMIT 1",
        )?
        .query_row([group], |row| row.get(0))
        .optional()?)
}

pub(super) fn waiting_group(db: &Connection, thread: ThreadId) -> Result<Option<String>, Error> {
    Ok(db
        .prepare_cached("SELECT capacity_group FROM threads WHERE id = ?1")?
        .query_row([thread], |row| row.get(0))
        .optional()?
        .flatten())
}

/// The current waiters to wake after a slot release commits.
pub(super) fn released(db: &Connection, run: RunId) -> Result<Vec<ThreadId>, Error> {
    Ok(db
        .prepare_cached(
            "SELECT t.id FROM runs AS r JOIN threads AS t ON t.capacity_group = r.quota_group
             WHERE r.id = ?1",
        )?
        .query_map([run], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Ends a thread's wait after it started or lost its pending queue.
pub(super) fn clear_wait(db: &Connection, thread: ThreadId) -> Result<(), Error> {
    db.prepare_cached(
        "UPDATE threads SET capacity_group = NULL, capacity_position = NULL
         WHERE id = ?1 AND capacity_group IS NOT NULL",
    )?
    .execute([thread])?;
    Ok(())
}
