//! Transactional projection for the directory and committed transcript streams.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use tokio::sync::broadcast;
use viz_protocol::{
    DraftSummary, JournalCursor, JournalEpoch, Project, ThreadChange, ThreadId, ThreadState,
    ThreadSummary, ThreadWorktree, WorkspaceChange, limits,
};

use super::{Change, delegations, drafts, store};
use crate::{config::HarnessConfig, error::Error};

const MAX_ROWS: u64 = 8192;
const MAX_BYTES: i64 = 64 * 1024 * 1024;
pub(crate) const PAGE_BYTES: usize = limits::MAX_WS_FRAME - 16 * limits::KIB;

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

#[derive(Clone)]
struct CheckoutHead {
    git: bool,
    branch: Option<String>,
}

pub(crate) struct Journal {
    epoch: JournalEpoch,
    pub(super) seq: Arc<AtomicU64>,
    pub(super) updates: broadcast::Sender<Change>,
    environment: String,
    names: HashMap<String, String>,
    heads: Mutex<HashMap<String, CheckoutHead>>,
}

impl Journal {
    pub(super) fn new(environment: String, harnesses: &BTreeMap<String, HarnessConfig>) -> Self {
        Self {
            epoch: JournalEpoch::new(),
            seq: Arc::new(AtomicU64::new(0)),
            updates: broadcast::channel(256).0,
            environment,
            names: harnesses
                .iter()
                .filter_map(|(id, harness)| Some((id.clone(), harness.name.clone()?)))
                .collect(),
            heads: Mutex::default(),
        }
    }

    pub(super) fn initialize(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute("DELETE FROM change_links", [])?;
        self.seq.store(head(db)?, Ordering::Release);
        Ok(())
    }

    pub(crate) fn revision(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub(super) fn publish(&self, records: Vec<Arc<Record>>) {
        if let Some(last) = records.last().map(|last| last.seq) {
            self.seq.store(last, Ordering::Release);
            for record in records {
                let _ = self.updates.send(Change::Committed(record));
            }
            let _ = self.updates.send(Change::Watermark(last));
        }
    }

    pub(crate) fn cursor(&self, db: &Connection) -> rusqlite::Result<JournalCursor> {
        Ok(JournalCursor {
            epoch: self.epoch,
            seq: head(db)?,
        })
    }

    /// Returns a bounded page ending at a cursor for the same WAL snapshot.
    /// Unrelated rows advance the cursor without contributing to the page.
    pub(crate) fn replay(
        &self,
        db: &Connection,
        since: JournalCursor,
        thread: Option<ThreadId>,
    ) -> Result<Option<(JournalCursor, Vec<Payload>, bool)>, Error> {
        let mut cursor = self.cursor(db)?;
        let earliest: Option<i64> =
            db.query_row("SELECT min(seq) FROM changes", [], |row| row.get(0))?;
        if since.epoch != cursor.epoch
            || since.seq > cursor.seq
            || since.seq < earliest.map_or(cursor.seq, |seq| (seq - 1).cast_unsigned())
        {
            return Ok(None);
        }
        let mut stmt = db.prepare_cached(
            "SELECT seq, payload, bytes FROM changes WHERE seq > ?1 AND thread IS ?2 ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![since.seq.cast_signed(), thread])?;
        let mut used = 0;
        let mut last = since.seq;
        let mut changes = Vec::new();
        while let Some(row) = rows.next()? {
            let bytes = usize::try_from(row.get::<_, i64>(2)?).map_err(Error::corrupt)?;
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
            last = row.get::<_, i64>(0)?.cast_unsigned();
            used += bytes + 1;
            let json = row.get_ref(1)?.as_str().map_err(Error::corrupt)?;
            changes.push(if thread.is_some() {
                Payload::Thread(store::from_json(json)?)
            } else {
                Payload::Directory(store::from_json(json)?)
            });
        }
        Ok(Some((cursor, changes, false)))
    }

    pub(super) fn record(&self, db: &Connection) -> Result<Vec<Arc<Record>>, Error> {
        let mut keys = db.prepare_cached(
            "SELECT kind, key FROM change_keys AS changed
             WHERE kind <> 'state' OR NOT EXISTS (
                SELECT 1 FROM change_keys WHERE kind = 'thread' AND key = changed.key
             ) ORDER BY kind, key",
        )?;
        let mut rows = keys.query([])?;
        let mut records = Vec::new();
        let mut total: i64 = db.query_row(
            "SELECT coalesce((SELECT total_bytes FROM changes ORDER BY seq DESC LIMIT 1), 0)",
            [],
            |row| row.get(0),
        )?;
        while let Some(row) = rows.next()? {
            for (thread, payload) in self.project_key(db, row)?.into_iter().flatten() {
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
                let seq = db.query_row(
                    "INSERT INTO changes (thread, payload, bytes, total_bytes) VALUES (?1, ?2, ?3, ?4)
                     RETURNING seq",
                    params![thread, change.get(), bytes, total], |row| row.get::<_, i64>(0).map(i64::cast_unsigned),
                )?;
                records.push(Arc::new(Record {
                    seq,
                    thread,
                    change,
                    binding,
                }));
            }
        }
        drop(rows);
        if let Some(last) = records.last() {
            Self::prune(db, last.seq, total)?;
        }
        db.execute("DELETE FROM change_keys", [])?;
        Ok(records)
    }

    /// Prunes aged rows by count and bytes. Byte pruning removes through the
    /// first row whose cumulative size reaches the cutoff, so the rows left
    /// behind always sum to less than [`MAX_BYTES`].
    fn prune(db: &Connection, last: u64, total: i64) -> rusqlite::Result<()> {
        let cutoff = if total > MAX_BYTES {
            total - MAX_BYTES
        } else {
            i64::MAX
        };
        db.execute(
            "DELETE FROM changes WHERE seq <= max(?1, coalesce(
                (SELECT min(seq) FROM changes WHERE total_bytes >= ?2), 0))",
            params![last.saturating_sub(MAX_ROWS).cast_signed(), cutoff],
        )?;
        Ok(())
    }

    fn project_key(
        &self,
        db: &Connection,
        row: &rusqlite::Row<'_>,
    ) -> Result<[Option<Scoped>; 2], Error> {
        let kind = row.get_ref(0)?.as_str().map_err(Error::corrupt)?;
        let mut thread_change = None;
        let directory = match kind {
            "project" => {
                let path: String = row.get(1)?;
                self.invalidate(&path);
                Some(store::StoredProject::find(db, &path)?.map_or(
                    WorkspaceChange::ProjectRemoved { project: path },
                    |project| WorkspaceChange::ProjectUpsert {
                        project: Box::new(self.project(project.into_project_row())),
                    },
                ))
            }
            "thread" | "state" => {
                let thread = row.get(1)?;
                thread_change = Some((
                    Some(thread),
                    Payload::Thread(match self.state(db, thread) {
                        Ok(state) => ThreadChange::State(Box::new(state)),
                        Err(Error::NoThread(_)) => ThreadChange::Reset,
                        Err(error) => return Err(error),
                    }),
                ));
                if kind == "thread" {
                    Some(store::thread_row(db, thread)?.map_or(
                        WorkspaceChange::ThreadRemoved { thread },
                        |record| WorkspaceChange::ThreadUpsert {
                            thread: Box::new(self.summary(record)),
                        },
                    ))
                } else {
                    None
                }
            }
            "entry" => {
                thread_change = store::changed_entry(db, row.get(1)?)?.map(|(thread, entry)| {
                    (
                        Some(thread),
                        Payload::Thread(ThreadChange::Upsert(vec![entry])),
                    )
                });
                None
            }
            "draft" => {
                let draft = row.get(1)?;
                Some(drafts::summary(db, draft)?.map_or(
                    WorkspaceChange::DraftRemoved { draft },
                    |draft| WorkspaceChange::DraftSummaryUpsert {
                        draft: Box::new(draft),
                    },
                ))
            }
            "child" => {
                let thread = row.get(1)?;
                Some(match delegations::read_child(db, thread)? {
                    Some(task) => WorkspaceChange::ChildUpsert {
                        child: Box::new(self.child(db, &task)?),
                    },
                    None => WorkspaceChange::ChildRemoved { thread },
                })
            }
            "head" => {
                self.invalidate(&row.get::<_, String>(1)?);
                None
            }
            _ => return Err(Error::corrupt("unknown change journal key")),
        };
        Ok([
            directory.map(|change| (None, Payload::Directory(change))),
            thread_change,
        ])
    }

    pub(super) fn invalidate(&self, path: &str) {
        self.heads.lock().remove(path);
    }

    fn head_branch(&self, path: &str) -> CheckoutHead {
        let mut heads = self.heads.lock();
        if let Some(head) = heads.get(path) {
            return head.clone();
        }
        if heads.len() >= 512 {
            heads.clear();
        }
        let head = viz_git::fast_head_branch(Path::new(path));
        let checkout = CheckoutHead {
            git: head.is_some(),
            branch: head.flatten(),
        };
        heads.insert(path.to_owned(), checkout.clone());
        checkout
    }

    fn worktree(&self, path: Option<String>) -> Option<ThreadWorktree> {
        let path = path?;
        Some(ThreadWorktree {
            branch: self.head_branch(&path).branch,
            path,
        })
    }

    fn project(&self, row: store::ProjectRow) -> Project {
        let checkout = self.head_branch(&row.path);
        super::project_wire::preview(Project {
            id: row.id,
            settings: row.settings,
            git: checkout.git,
            branch: checkout.branch,
            path: row.path,
            name: row.name,
            created_at: row.created_at,
            partial: false,
        })
    }

    fn summary(&self, mut record: store::ThreadRecord) -> ThreadSummary {
        if let Some(name) = self.names.get(&record.summary.harness) {
            record.summary.harness_name.clone_from(name);
        }
        record.summary.worktree = self.worktree(record.worktree_path);
        record.summary
    }

    pub(super) fn state(&self, db: &Connection, thread: ThreadId) -> Result<ThreadState, Error> {
        let (mut state, path) = store::state_row(db, thread)?;
        state.worktree = self.worktree(path);
        retain_budget(&mut state.options, 256 * limits::KIB);
        retain_budget(&mut state.commands, 128 * limits::KIB);
        super::state_wire::project(&mut state);
        Ok(state)
    }

    fn child(
        &self,
        db: &Connection,
        task: &super::DelegatedRun,
    ) -> Result<viz_protocol::ChildThread, Error> {
        let reachable = task.environment == self.environment
            || db.query_row(
                "SELECT EXISTS (SELECT 1 FROM change_links WHERE environment = ?1)",
                [&task.environment],
                |row| row.get(0),
            )?;
        let mut child = task.wire(reachable);
        for text in [&mut child.result, &mut child.error].into_iter().flatten() {
            text.truncate(text.floor_char_boundary(16 * limits::KIB));
        }
        Ok(child)
    }

    pub(super) fn directory(&self, db: &Connection) -> Result<Vec<WorkspaceChange>, Error> {
        let projects =
            store::project_rows(db)?
                .into_iter()
                .map(|row| WorkspaceChange::ProjectUpsert {
                    project: Box::new(self.project(row)),
                });
        let threads = store::thread_rows(db, None, None)?.into_iter().map(|row| {
            WorkspaceChange::ThreadUpsert {
                thread: Box::new(self.summary(row)),
            }
        });
        let children = delegations::all_children(db)?
            .into_iter()
            .map(|task| {
                self.child(db, &task)
                    .map(|child| WorkspaceChange::ChildUpsert {
                        child: Box::new(child),
                    })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let drafts = drafts::summaries(db)?
            .into_iter()
            .map(|draft: DraftSummary| WorkspaceChange::DraftSummaryUpsert {
                draft: Box::new(draft),
            });
        Ok(projects
            .chain(threads)
            .chain(children)
            .chain(drafts)
            .collect())
    }
}

fn head(db: &Connection) -> rusqlite::Result<u64> {
    Ok(db
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'changes'",
            [],
            |row| row.get::<_, i64>(0).map(i64::cast_unsigned),
        )
        .optional()?
        .unwrap_or(0))
}

fn retain_budget<T: Serialize>(items: &mut Vec<T>, budget: usize) {
    let mut used = 0;
    items.retain(|item| {
        let next = used + store::serialized_len(item) + 1;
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
    use super::*;

    #[test]
    fn byte_pruning_drops_the_row_that_crosses_the_cutoff() {
        let db = Connection::open_in_memory().expect("in-memory database");
        db.execute_batch(
            "CREATE TABLE changes (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                thread BLOB,
                payload TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                total_bytes INTEGER NOT NULL
            );",
        )
        .expect("changes table");
        let mib = 1024 * 1024;
        let mut total = 0;
        for bytes in [30 * mib, 40 * mib, 50 * mib] {
            total += bytes;
            db.execute(
                "INSERT INTO changes (payload, bytes, total_bytes) VALUES ('{}', ?1, ?2)",
                params![bytes, total],
            )
            .expect("fixture record");
        }

        Journal::prune(&db, 3, total).expect("prune");

        let retained: Vec<(i64, i64)> = db
            .prepare("SELECT seq, bytes FROM changes ORDER BY seq")
            .expect("query")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("retained rows");
        assert_eq!(retained, vec![(3, 50 * mib)]);
        assert!(
            retained.iter().map(|(_, bytes)| bytes).sum::<i64>() <= MAX_BYTES,
            "retained bytes exceeded the cap"
        );
    }
}
