//! Transactional projection for the directory and committed transcript streams.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use sqlx::SqliteConnection;
use tokio::sync::{Notify, broadcast};
use viz_protocol::{
    DraftSummary, JournalCursor, JournalEpoch, ThreadChange, ThreadId, ThreadState, ThreadSummary,
    WorkspaceChange, limits,
};

use super::{Change, StoredId, delegations, drafts, projects, store, transcript};
use crate::{config::HarnessConfig, error::Error};

const MAX_ROWS: u64 = 8192;
const MAX_BYTES: i64 = 64 * 1024 * 1024;
pub(crate) const PAGE_BYTES: usize = limits::MAX_MESSAGE_BYTES - 16 * limits::KIB;

#[derive(Debug)]
pub(crate) enum Payload {
    Directory(WorkspaceChange),
    Thread(ThreadChange),
}

#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) seq: u64,
    pub(crate) thread: Option<ThreadId>,
    pub(crate) change: Box<RawValue>,
    pub(crate) binding: BindingChange,
}

#[derive(Debug)]
pub(crate) enum BindingChange {
    Unchanged,
    Directory(String),
    Removed,
}

type Scoped = (Option<ThreadId>, Payload);

pub(crate) struct Journal {
    epoch: JournalEpoch,
    pub(super) checkout_paths: Notify,
    pub(super) updates: broadcast::Sender<Change>,
    environment: String,
    names: HashMap<String, String>,
}

impl Journal {
    pub(super) fn new(environment: String, harnesses: &BTreeMap<String, HarnessConfig>) -> Self {
        Self {
            epoch: JournalEpoch::new(),
            checkout_paths: Notify::new(),
            updates: broadcast::channel(256).0,
            environment,
            names: harnesses
                .iter()
                .filter_map(|(id, harness)| Some((id.clone(), harness.name.clone()?)))
                .collect(),
        }
    }

    pub(super) async fn initialize(db: &mut SqliteConnection) -> Result<(), Error> {
        sqlx::query("DELETE FROM change_links").execute(db).await?;
        Ok(())
    }

    pub(super) fn publish(&self, records: Vec<Arc<Record>>) {
        if let Some(last) = records.last().map(|last| last.seq) {
            for record in records {
                self.announce(Change::Committed(record));
            }
            self.announce(Change::Watermark(last));
        }
    }

    /// Broadcasts a change; having no subscribers is an ordinary state.
    fn announce(&self, change: Change) {
        if self.updates.send(change).is_err() {
            tracing::trace!("no change subscriber");
        }
    }

    pub(crate) async fn cursor(&self, db: &mut SqliteConnection) -> Result<JournalCursor, Error> {
        Ok(JournalCursor {
            epoch: self.epoch,
            seq: head(db).await?,
        })
    }

    /// Returns a bounded page ending at a cursor for the same WAL snapshot.
    /// Unrelated rows advance the cursor without contributing to the page.
    pub(crate) async fn replay(
        &self,
        db: &mut SqliteConnection,
        since: JournalCursor,
        thread: Option<ThreadId>,
    ) -> Result<Option<(JournalCursor, Vec<Payload>, bool)>, Error> {
        let mut cursor = self.cursor(db).await?;
        let earliest: Option<i64> = sqlx::query_scalar("SELECT min(seq) FROM changes")
            .fetch_one(&mut *db)
            .await?;
        if since.epoch != cursor.epoch
            || since.seq > cursor.seq
            || since.seq < earliest.map_or(cursor.seq, |seq| (seq - 1).cast_unsigned())
        {
            return Ok(None);
        }
        let __sqlx_arg56_0 = since.seq.cast_signed();
        let __sqlx_arg56_1 = thread.map(StoredId::stored);
        let rows = sqlx::query!(
            "SELECT seq, payload, bytes FROM changes
             WHERE seq > ?1 AND thread IS ?2 ORDER BY seq",
            __sqlx_arg56_0,
            __sqlx_arg56_1,
        )
        .fetch_all(&mut *db)
        .await?;
        let mut used = 0;
        let mut last = since.seq;
        let mut changes = Vec::new();
        for row in rows {
            let bytes = usize::try_from(row.bytes).map_err(Error::corrupt)?;
            // A single record that cannot fit in one page must not be admitted
            // ahead of the budget: the transport would reject the frame. The
            // caller resets to a fresh baseline instead, which is bounded by
            // the same projection rules.
            if used + bytes + 1 > PAGE_BYTES {
                if changes.is_empty() {
                    return Ok(None);
                }
                cursor.seq = last;
                return Ok(Some((cursor, changes, true)));
            }
            last = row.seq.unwrap_or(0).cast_unsigned();
            used += bytes + 1;
            changes.push(if thread.is_some() {
                Payload::Thread(store::from_json(&row.payload)?)
            } else {
                Payload::Directory(store::from_json(&row.payload)?)
            });
        }
        Ok(Some((cursor, changes, false)))
    }

    pub(super) async fn record(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<Vec<Arc<Record>>, Error> {
        let keys = sqlx::query!(
            "SELECT kind, CAST(key AS BLOB) AS key FROM change_keys ORDER BY kind, key"
        )
        .fetch_all(&mut *db)
        .await?;
        let mut records = Vec::new();
        let mut total: i64 = sqlx::query_scalar(
            "SELECT coalesce((SELECT total_bytes FROM changes ORDER BY seq DESC LIMIT 1), 0)",
        )
        .fetch_one(&mut *db)
        .await?;
        for key in keys {
            for (thread, payload) in self
                .project_key(db, &key.kind, &key.key)
                .await?
                .into_iter()
                .flatten()
            {
                let (change, binding) = match payload {
                    Payload::Directory(change) => {
                        (to_raw_value(&change)?, BindingChange::Unchanged)
                    }
                    Payload::Thread(change) => {
                        let binding = match &change {
                            ThreadChange::State(state) => {
                                BindingChange::Directory(state.cwd.clone())
                            }
                            ThreadChange::Reset => BindingChange::Removed,
                            _ => BindingChange::Unchanged,
                        };
                        (to_raw_value(&change)?, binding)
                    }
                };
                let bytes = i64::try_from(change.get().len()).map_err(Error::corrupt)?;
                total += bytes;
                let __sqlx_arg57_0 = thread.map(StoredId::stored);
                let __sqlx_arg57_1 = change.get();
                let __sqlx_arg57_2 = bytes;
                let __sqlx_arg57_3 = total;
                let seq = sqlx::query_scalar!(
                    "INSERT INTO changes (thread, payload, bytes, total_bytes) VALUES (?1, ?2, ?3, ?4)
                     RETURNING seq", __sqlx_arg57_0, __sqlx_arg57_1, __sqlx_arg57_2, __sqlx_arg57_3,)
                .fetch_one(&mut *db)
                .await?
                .cast_unsigned();
                records.push(Arc::new(Record {
                    seq,
                    thread,
                    change,
                    binding,
                }));
            }
        }
        if let Some(last) = records.last() {
            Self::prune(db, last.seq, total).await?;
        }
        sqlx::query("DELETE FROM change_keys")
            .execute(&mut *db)
            .await?;
        Ok(records)
    }

    /// Prunes aged rows by count and bytes. Byte pruning removes through the
    /// first row whose cumulative size reaches the cutoff, so the rows left
    /// behind always sum to less than [`MAX_BYTES`].
    async fn prune(db: &mut SqliteConnection, last: u64, total: i64) -> Result<(), Error> {
        let cutoff = if total > MAX_BYTES {
            total - MAX_BYTES
        } else {
            i64::MAX
        };
        sqlx::query(
            "DELETE FROM changes WHERE seq <= max(?1, coalesce(
                (SELECT min(seq) FROM changes WHERE total_bytes >= ?2), 0))",
        )
        .bind(last.saturating_sub(MAX_ROWS).cast_signed())
        .bind(cutoff)
        .execute(db)
        .await?;
        Ok(())
    }

    async fn project_key(
        &self,
        db: &mut SqliteConnection,
        kind: &str,
        key: &[u8],
    ) -> Result<[Option<Scoped>; 2], Error> {
        let mut thread_change = None;
        let directory = match kind {
            "project" => {
                let path = String::from_utf8(key.to_vec()).map_err(Error::corrupt)?;
                Some(projects::StoredProject::find(db, &path).await?.map_or(
                    WorkspaceChange::ProjectRemoved { project: path },
                    |project| WorkspaceChange::ProjectUpsert {
                        project: Box::new(super::projects::preview(project.into_project())),
                    },
                ))
            }
            "thread" => {
                let thread = ThreadId::from_stored(key)?;
                thread_change = Some((
                    Some(thread),
                    Payload::Thread(match Self::state(db, thread).await {
                        Ok(state) => ThreadChange::State(Box::new(state)),
                        Err(Error::NoThread(_)) => ThreadChange::Reset,
                        Err(error) => return Err(error),
                    }),
                ));
                Some(store::thread_row(db, thread).await?.map_or(
                    WorkspaceChange::ThreadRemoved { thread },
                    |record| WorkspaceChange::ThreadUpsert {
                        thread: Box::new(self.summary(record)),
                    },
                ))
            }
            "entry" => {
                let entry = viz_protocol::EntryId::from_stored(key)?;
                thread_change =
                    transcript::changed_entry(db, entry)
                        .await?
                        .map(|(thread, entry)| {
                            (
                                Some(thread),
                                Payload::Thread(ThreadChange::Upsert(vec![entry])),
                            )
                        });
                None
            }
            "draft" => {
                let draft = viz_protocol::DraftId::from_stored(key)?;
                Some(drafts::summary(db, draft).await?.map_or(
                    WorkspaceChange::DraftRemoved { draft },
                    |draft| WorkspaceChange::DraftSummaryUpsert {
                        draft: Box::new(draft),
                    },
                ))
            }
            "child" => {
                let thread = ThreadId::from_stored(key)?;
                Some(match delegations::read_child(db, thread).await? {
                    Some(task) => WorkspaceChange::ChildUpsert {
                        child: Box::new(self.child(db, &task).await?),
                    },
                    None => WorkspaceChange::ChildRemoved { thread },
                })
            }
            _ => return Err(Error::corrupt("unknown change journal key")),
        };
        Ok([
            directory.map(|change| (None, Payload::Directory(change))),
            thread_change,
        ])
    }

    fn summary(&self, mut record: store::ThreadRecord) -> ThreadSummary {
        if let Some(name) = self.names.get(&record.summary.harness) {
            record.summary.harness_name.clone_from(name);
        }
        record.summary
    }

    pub(super) async fn state(
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<ThreadState, Error> {
        let mut state = store::state_row(db, thread).await?;
        retain_budget(&mut state.options, 256 * limits::KIB);
        retain_budget(&mut state.commands, 128 * limits::KIB);
        super::state_wire::project(&mut state);
        Ok(state)
    }

    async fn child(
        &self,
        db: &mut SqliteConnection,
        task: &super::DelegatedRun,
    ) -> Result<viz_protocol::ChildThread, Error> {
        let reachable = task.environment == self.environment
            || sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM change_links WHERE environment = ?1) != 0",
            )
            .bind(&task.environment)
            .fetch_one(&mut *db)
            .await?;
        let mut child = task.wire(reachable);
        for text in [&mut child.result, &mut child.error].into_iter().flatten() {
            text.truncate(text.floor_char_boundary(16 * limits::KIB));
        }
        Ok(child)
    }

    pub(super) async fn directory(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<Vec<WorkspaceChange>, Error> {
        let projects = projects::project_rows(db).await?.into_iter().map(|row| {
            WorkspaceChange::ProjectUpsert {
                project: Box::new(super::projects::preview(row)),
            }
        });
        let threads = store::thread_rows(db, None, None)
            .await?
            .into_iter()
            .map(|row| WorkspaceChange::ThreadUpsert {
                thread: Box::new(self.summary(row)),
            });
        let tasks = delegations::all_children(db).await?;
        let mut children = Vec::with_capacity(tasks.len());
        for task in &tasks {
            let child = self.child(db, task).await?;
            children.push(WorkspaceChange::ChildUpsert {
                child: Box::new(child),
            });
        }
        let mut changes = Vec::new();
        changes.extend(projects);
        changes.extend(threads);
        changes.extend(children);
        let drafts = drafts::summaries(db)
            .await?
            .into_iter()
            .map(|draft: DraftSummary| WorkspaceChange::DraftSummaryUpsert {
                draft: Box::new(draft),
            });
        changes.extend(drafts);
        Ok(changes)
    }
}

async fn head(db: &mut SqliteConnection) -> Result<u64, Error> {
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'changes'")
            .fetch_optional(db)
            .await?;
    Ok(seq.unwrap_or(0).cast_unsigned())
}

fn retain_budget<T: Serialize>(items: &mut Vec<T>, budget: usize) {
    let mut used = 0;
    items.retain(|item| {
        let next = used + transcript::serialized_len(item) + 1;
        if next <= budget {
            used = next;
            true
        } else {
            false
        }
    });
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection as _, SqliteConnection};

    use super::*;

    #[tokio::test]
    async fn byte_pruning_drops_the_row_that_crosses_the_cutoff() {
        let mut db = SqliteConnection::connect(":memory:")
            .await
            .expect("in-memory database");
        sqlx::query(
            "CREATE TABLE changes (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                thread BLOB,
                payload TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                total_bytes INTEGER NOT NULL
            )",
        )
        .execute(&mut db)
        .await
        .expect("changes table");
        let mib = 1024 * 1024;
        let mut total = 0;
        for bytes in [30 * mib, 40 * mib, 50 * mib] {
            total += bytes;
            sqlx::query("INSERT INTO changes (payload, bytes, total_bytes) VALUES ('{}', ?1, ?2)")
                .bind(bytes)
                .bind(total)
                .execute(&mut db)
                .await
                .expect("fixture record");
        }

        Journal::prune(&mut db, 3, total).await.expect("prune");

        let retained: Vec<(i64, i64)> =
            sqlx::query_as("SELECT seq, bytes FROM changes ORDER BY seq")
                .fetch_all(&mut db)
                .await
                .expect("retained rows");
        assert_eq!(retained, vec![(3, 50 * mib)]);
        assert!(
            retained.iter().map(|(_, bytes)| bytes).sum::<i64>() <= MAX_BYTES,
            "retained bytes exceeded the cap"
        );
    }
}
