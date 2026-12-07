//! Transactional projection, thread watches, and live delta fan-out.
//!
//! Durable changes are published after commit. Watch and live state updates
//! that must agree with persisted rows run on the SQLite writer thread
//! immediately after commit.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use sqlx::SqliteConnection;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use viz_protocol::{
    DraftSummary, JournalCursor, JournalEpoch, LiveDelta, ThreadChange, ThreadId, ThreadState,
    ThreadSummary, WorkspaceChange, limits,
};

use super::{
    StoredId, Workspace, capacity, delegations, drafts, harnesses, projects, threads, transcript,
};
use crate::{config::HarnessConfig, error::Error, wire::LiveTurn};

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
    catalogue: harnesses::Catalogue,
    waits: capacity::Waits,
}

impl Journal {
    pub(super) fn new(
        environment: String,
        harnesses: &BTreeMap<String, HarnessConfig>,
        catalogue: harnesses::Catalogue,
        waits: capacity::Waits,
    ) -> Self {
        Self {
            epoch: JournalEpoch::new(),
            checkout_paths: Notify::new(),
            updates: broadcast::channel(256).0,
            environment,
            names: harnesses
                .iter()
                .filter_map(|(id, harness)| Some((id.clone(), harness.name.clone()?)))
                .collect(),
            catalogue,
            waits,
        }
    }

    pub(super) async fn initialize(db: &mut SqliteConnection) -> Result<(), Error> {
        sqlx::query!("DELETE FROM change_links").execute(db).await?;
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
        let earliest: Option<i64> = sqlx::query_scalar!("SELECT min(seq) FROM changes")
            .fetch_one(&mut *db)
            .await?;
        if since.epoch != cursor.epoch
            || since.seq > cursor.seq
            || since.seq < earliest.map_or(cursor.seq, |seq| (seq - 1).cast_unsigned())
        {
            return Ok(None);
        }
        let since_seq = since.seq.cast_signed();
        let thread_key = thread.map(StoredId::stored);
        let rows = sqlx::query!(
            "SELECT seq, payload, bytes FROM changes
             WHERE seq > ?1 AND thread IS ?2 ORDER BY seq",
            since_seq,
            thread_key,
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
            last = row.seq.cast_unsigned();
            used += bytes + 1;
            changes.push(if thread.is_some() {
                Payload::Thread(super::from_json(&row.payload)?)
            } else {
                Payload::Directory(super::from_json(&row.payload)?)
            });
        }
        Ok(Some((cursor, changes, false)))
    }

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "the journal projection writes change, binding, and payload atomically"
    )]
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
        let mut total: i64 = sqlx::query_scalar!(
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
                            ThreadChange::Upsert(_)
                            | ThreadChange::Live(_)
                            | ThreadChange::Cursor => BindingChange::Unchanged,
                        };
                        (to_raw_value(&change)?, binding)
                    }
                };
                let bytes = i64::try_from(change.get().len()).map_err(Error::corrupt)?;
                total += bytes;
                let thread_key_2 = thread.map(StoredId::stored);
                let change_value = change.get();
                let bytes_value = bytes;
                let total_value = total;
                let seq = sqlx::query_scalar!(
                    "INSERT INTO changes (thread, payload, bytes, total_bytes) VALUES (?1, ?2, ?3, ?4)
                     RETURNING seq", thread_key_2, change_value, bytes_value, total_value,)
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
        sqlx::query!("DELETE FROM change_keys")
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
        let max_rows = last.saturating_sub(MAX_ROWS).cast_signed();
        sqlx::query!(
            "DELETE FROM changes WHERE seq <= max(?1, coalesce(
                (SELECT min(seq) FROM changes WHERE total_bytes >= ?2), 0))",
            max_rows,
            cutoff,
        )
        .execute(db)
        .await?;
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "projection decides binding and key changes from one payload"
    )]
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
                        project: Box::new(projects::preview(project.into_project())),
                    },
                ))
            }
            "thread" => {
                let thread = ThreadId::from_stored(key)?;
                thread_change = Some((
                    Some(thread),
                    Payload::Thread(match self.state(db, thread).await {
                        Ok(state) => ThreadChange::State(Box::new(state)),
                        Err(Error::NoThread(_)) => ThreadChange::Reset,
                        Err(error) => return Err(error),
                    }),
                ));
                Some(threads::thread_row(db, thread).await?.map_or(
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

    fn summary(&self, mut record: threads::ThreadRecord) -> ThreadSummary {
        if let Some(name) = self.names.get(&record.summary.harness) {
            record.summary.harness_name.clone_from(name);
        }
        record.summary
    }

    pub(super) async fn state(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<ThreadState, Error> {
        let mut state = threads::state_row(db, thread, &self.catalogue, &self.waits).await?;
        retain_budget(&mut state.options, 256 * limits::KIB);
        retain_budget(&mut state.commands, 128 * limits::KIB);
        threads::project(&mut state);
        Ok(state)
    }

    async fn child(
        &self,
        db: &mut SqliteConnection,
        task: &super::DelegatedRun,
    ) -> Result<viz_protocol::ChildThread, Error> {
        let environment = task.environment.as_str();
        let reachable = task.environment == self.environment
            || sqlx::query_scalar!(
                "SELECT EXISTS (SELECT 1 FROM change_links WHERE environment = ?1) != 0",
                environment,
            )
            .fetch_one(&mut *db)
            .await?
                != 0;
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
                project: Box::new(projects::preview(row)),
            }
        });
        let threads = threads::thread_rows(db, None, None)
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
    let seq: Option<i64> = sqlx::query_scalar!(
        r#"SELECT seq AS "seq!: i64" FROM sqlite_sequence WHERE name = 'changes'"#,
    )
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

#[derive(Debug, Clone)]
pub(crate) enum Change {
    Committed(Arc<Record>),
    Watermark(u64),
    /// Live uncommitted ACP tail delta for a watched thread (zero SQLite or Git
    /// work required on delivery).
    Live {
        thread: ThreadId,
        update: Arc<LiveUpdate>,
    },
    /// Persisted entries or thread state changed for `thread`.
    Thread(ThreadId),
    /// A run settled on `thread` (wakes `wait_run` and refreshes watchers).
    Settled(ThreadId),
    Harnesses,
}

/// Captures the live delta and its source versions in writer order.
#[derive(Debug)]
pub(crate) struct LiveUpdate {
    pub base: u64,
    pub revision: u64,
    pub committed: u64,
    pub next: u64,
    pub delta: LiveDelta,
}

/// A counted app watch, including while it is in flight from the SQLite writer.
pub(crate) struct WatchLease {
    workspace: Arc<Workspace>,
    thread: ThreadId,
}

impl Drop for WatchLease {
    fn drop(&mut self) {
        self.workspace.db.close_watch(self.thread);
    }
}

/// A published view of the latest live previews and their journal watermark.
#[derive(Clone)]
pub(super) struct LiveViews {
    previews: HashMap<ThreadId, LivePreview>,
    live_revision: u64,
    pub(super) committed: u64,
}

#[derive(Clone)]
struct LivePreview {
    version: u64,
    committed: u64,
    turn: Arc<LiveTurn>,
}

impl LiveViews {
    pub(super) fn new(committed: u64) -> Self {
        Self {
            previews: HashMap::new(),
            live_revision: 0,
            committed,
        }
    }

    pub(super) fn snapshot(&self, thread: ThreadId) -> (u64, u64, u64, Option<LiveTurn>) {
        let (version, committed, live) = self.previews.get(&thread).map_or_else(
            || (0, self.committed, None),
            |preview| {
                (
                    preview.version,
                    preview.committed,
                    Some((*preview.turn).clone()),
                )
            },
        );
        (self.live_revision, version, committed, live)
    }
}

/// The writer owns watch counts and publishes preview snapshots in commit
/// order. Readers take an Arc and release the watch borrow before using it.
pub(super) struct Views {
    live: watch::Sender<Arc<LiveViews>>,
    watches: HashMap<ThreadId, usize>,
}

impl Views {
    pub(super) fn new(live: watch::Sender<Arc<LiveViews>>) -> Self {
        Self {
            live,
            watches: HashMap::new(),
        }
    }

    pub(super) fn commit(&self, revision: u64) {
        self.live
            .send_modify(|live| Arc::make_mut(live).committed = revision);
    }

    /// Trims and diffs each live turn once, outside the watch borrow.
    pub(super) fn live(&self, thread: ThreadId, live: Option<LiveTurn>) -> Option<Arc<LiveUpdate>> {
        let preview = live.map(transcript::live_preview);
        let current = Arc::clone(&self.live.borrow());
        let prior = current.previews.get(&thread);
        let base = prior.map_or(0, |prior| prior.version);
        let prior = prior.map(|prior| prior.turn.as_ref());
        if prior == preview.as_ref() {
            return None;
        }
        let committed = current.committed;
        let revision = current.live_revision + 1;
        let delta = LiveDelta::between(prior, preview.as_ref());
        drop(current);

        let next = preview.as_ref().map_or(0, |_| revision);
        self.live.send_modify(|live| {
            let live = Arc::make_mut(live);
            live.live_revision = revision;
            if let Some(turn) = preview {
                live.previews.insert(
                    thread,
                    LivePreview {
                        version: revision,
                        committed,
                        turn: Arc::new(turn),
                    },
                );
            } else {
                live.previews.remove(&thread);
            }
        });
        Some(Arc::new(LiveUpdate {
            base,
            revision,
            committed,
            next,
            delta,
        }))
    }

    pub(super) fn remove(&self, thread: ThreadId) {
        self.live.send_modify(|live| {
            Arc::make_mut(live).previews.remove(&thread);
        });
    }

    fn open_watch(&mut self, thread: ThreadId) {
        *self.watches.entry(thread).or_default() += 1;
    }

    pub(super) fn close_watch(&mut self, thread: ThreadId) -> bool {
        let Some(entry) = self.watches.get_mut(&thread) else {
            return false;
        };
        *entry -= 1;
        if *entry == 0 {
            self.watches.remove(&thread);
        }
        true
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.watches.contains_key(&thread)
    }
}

impl Workspace {
    /// Current workspace revision. Every committed workspace change advances
    /// it after its commit, from the writer thread, so a revision read after a
    /// write returns covers that write.
    pub(crate) fn revision(&self) -> u64 {
        self.db.revision()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.journal.updates.subscribe()
    }

    pub(super) fn live_delta(&self, thread: ThreadId, update: Arc<LiveUpdate>) {
        drop(self.journal.updates.send(Change::Live { thread, update }));
    }

    pub(super) fn changed(&self, thread: Option<ThreadId>) {
        if let Some(thread) = thread {
            drop(self.journal.updates.send(Change::Thread(thread)));
        }
    }

    pub(super) fn harnesses_changed(&self) {
        drop(self.journal.updates.send(Change::Harnesses));
    }

    pub(crate) fn relist(&self, thread: ThreadId) {
        self.changed(Some(thread));
    }

    pub(super) fn settled(&self, thread: ThreadId) {
        drop(self.journal.updates.send(Change::Settled(thread)));
    }

    /// Counts an app watching `thread`, which also reads it.
    pub(crate) async fn open_watch(
        self: &Arc<Self>,
        thread: ThreadId,
    ) -> Result<WatchLease, Error> {
        let ws = Arc::clone(self);
        let (opened, lease) = oneshot::channel();
        self.db
            .write(async move |tx| {
                let changed = threads::mark_read(tx, thread).await?;
                tx.after_views(move |views| {
                    if changed {
                        ws.relist(thread);
                    }
                    views.open_watch(thread);
                    drop(opened.send(WatchLease {
                        workspace: ws,
                        thread,
                    }));
                });
                Ok(())
            })
            .await?;
        lease.await.map_err(|error| {
            tracing::debug!(%error, "the database writer stopped before acknowledging a watch");
            Error::WriterStopped
        })
    }
}
