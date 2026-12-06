//! The workspace's SQLite database.
//!
//! SQLite blocks the thread that calls it, so nothing here runs on Tokio's
//! workers:
//!
//! - Writes run one at a time, in submission order, on a dedicated writer
//!   thread, each in an immediate transaction. A write's [`Tx::after`] hooks
//!   run on that thread right after its commit, so what they publish leaves in
//!   commit order and before the next write starts. A write whose caller stops
//!   waiting still runs to completion.
//! - Reads run on Tokio's blocking pool over a few `query_only` connections,
//!   each inside one transaction so its statements share a WAL snapshot.
//!
//! [`migrate`] brings every database to the current schema before either kind
//! of connection opens.

use std::{
    any::Any,
    ops::Deref,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use rusqlite_migration::{M, Migrations};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use super::{
    journal::Journal,
    notifications::{LiveViews, Views},
};
use crate::error::Error;

/// Concurrent readers; WAL lets them share the file with the writer.
const READERS: usize = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type Job = Box<dyn FnOnce(&mut Connection, &Journal, &mut Views) + Send>;
type Hook = Box<dyn FnOnce(&mut Views) + Send>;

enum WriterMessage {
    Job(Job),
    Close(oneshot::Sender<()>),
}
type Panic = Box<dyn Any + Send>;

pub(crate) struct Database {
    writer: mpsc::UnboundedSender<WriterMessage>,
    live: watch::Receiver<Arc<LiveViews>>,
    readers: Arc<Readers>,
}

struct Readers {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

/// A write transaction. It derefs to the connection for queries; work that
/// must happen only once it commits goes in [`Tx::after`].
pub(crate) struct Tx<'c> {
    transaction: Transaction<'c>,
    after: Vec<Hook>,
    views: &'c mut Views,
}

impl Deref for Tx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.transaction
    }
}

impl Tx<'_> {
    /// Runs `hook` on the writer thread once this transaction commits, before
    /// any later write begins. Nothing runs if it rolls back.
    pub(crate) fn after(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.after_views(move |_| hook());
    }

    pub(super) fn after_views(&mut self, hook: impl FnOnce(&mut Views) + Send + 'static) {
        self.after.push(Box::new(hook));
    }

    pub(super) fn is_watched(&self, thread: viz_protocol::ThreadId) -> bool {
        self.views.is_watched(thread)
    }
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.readers.path)
            .finish_non_exhaustive()
    }
}

/// Why the workspace database cannot be opened.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("opening {path}")]
    Open {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("migrating {path}")]
    Migrate {
        path: PathBuf,
        #[source]
        source: MigrateError,
    },
    #[error("starting the SQLite writer")]
    Writer(#[source] std::io::Error),
}

/// Why a database cannot be brought to the current schema.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Migration(#[from] rusqlite_migration::Error),
    #[error(
        "the database is at Toasty migration {0}, older than viz's oldest supported schema (28)"
    )]
    TooOld(i64),
}

impl Database {
    /// Opens the database at `path`, creating and migrating it as needed, and
    /// starts the writer thread. Blocks on SQLite.
    pub(super) fn open(path: &Path, journal: Arc<Journal>) -> Result<Self, DatabaseError> {
        let opening = |source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        };
        let mut writer = connect(path, false).map_err(opening)?;
        migrate(&mut writer).map_err(|source| DatabaseError::Migrate {
            path: path.to_owned(),
            source,
        })?;
        writer
            .pragma_update(None, "foreign_keys", true)
            .map_err(opening)?;
        Journal::initialize(&writer).map_err(opening)?;
        let initial = journal.cursor(&writer).map_err(opening)?.seq;
        let (views, live) = watch::channel(Arc::new(LiveViews::new(initial)));
        let (jobs, mut inbox) = mpsc::unbounded_channel();
        thread::Builder::new()
            .name("viz-sqlite".into())
            .spawn(move || {
                let mut views = Views::new(views);
                while let Some(message) = inbox.blocking_recv() {
                    match message {
                        WriterMessage::Job(job) => job(&mut writer, &journal, &mut views),
                        WriterMessage::Close(reply) => {
                            drop(writer);
                            let _ = reply.send(());
                            break;
                        }
                    }
                }
            })
            .map_err(DatabaseError::Writer)?;
        Ok(Self {
            writer: jobs,
            live,
            readers: Arc::new(Readers {
                path: path.to_owned(),
                idle: Mutex::new(Vec::new()),
                permits: Arc::new(Semaphore::new(READERS)),
            }),
        })
    }

    /// Runs `read` against one snapshot of the database.
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let readers = Arc::clone(&self.readers);
        let permit = Arc::clone(&readers.permits)
            .acquire_owned()
            .await
            .map_err(|_| Error::WriterStopped)?;
        let outcome = tokio::task::spawn_blocking(move || {
            let idle = readers.idle.lock().pop();
            let connection = match idle {
                Some(connection) => connection,
                None => connect(&readers.path, true)?,
            };
            let result = (|| {
                let snapshot = connection.unchecked_transaction()?;
                let value = read(&snapshot)?;
                snapshot.commit()?;
                Ok(value)
            })();
            readers.idle.lock().push(connection);
            drop(permit);
            result
        })
        .await;
        match outcome {
            Ok(result) => result,
            Err(error) if error.is_panic() => resume_unwind(error.into_panic()),
            Err(_) => Err(Error::WriterStopped),
        }
    }

    /// Runs `write` in a transaction on the writer thread, committing on `Ok`
    /// and rolling back on `Err` or a panic, which is raised again here.
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        write: impl FnOnce(&mut Tx<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.run(move |connection, journal, views| transact(connection, journal, views, write))
            .await
    }

    pub(super) fn revision(&self) -> u64 {
        self.live.borrow().committed
    }

    pub(super) fn live(&self) -> Arc<LiveViews> {
        Arc::clone(&self.live.borrow())
    }

    async fn run<T: Send + 'static>(
        &self,
        run: impl FnOnce(&mut Connection, &Journal, &mut Views) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (reply, result) = oneshot::channel::<Result<Result<T, Error>, Panic>>();
        let job = Box::new(
            move |db: &mut Connection, journal: &Journal, views: &mut Views| {
                let outcome = catch_unwind(AssertUnwindSafe(|| run(db, journal, views)));
                let _ = reply.send(outcome);
            },
        );
        self.writer
            .send(WriterMessage::Job(job))
            .map_err(|_| Error::WriterStopped)?;
        match result.await.map_err(|_| Error::WriterStopped)? {
            Ok(result) => result,
            Err(panic) => resume_unwind(panic),
        }
    }

    pub(super) fn close_watch(&self, thread: viz_protocol::ThreadId) {
        let _ = self
            .writer
            .send(WriterMessage::Job(Box::new(move |_, _, views| {
                views.close_watch(thread);
            })));
    }

    /// Lets earlier jobs finish and waits for the writer to drop its
    /// connection.
    pub(crate) async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.writer.send(WriterMessage::Close(reply)).is_ok() {
            let _ = done.await;
        }
    }
}

fn transact<T>(
    connection: &mut Connection,
    journal: &Journal,
    views: &mut Views,
    write: impl FnOnce(&mut Tx<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut tx = Tx {
        transaction: tx,
        after: Vec::new(),
        views,
    };
    let value = write(&mut tx)?;
    let paths_changed =
        tx.execute("DELETE FROM change_keys WHERE kind = 'checkout_paths'", [])? != 0;
    if paths_changed {
        super::git::sync_checkout_paths(&tx)?;
    }
    let changes = journal.record(&tx)?;
    let Tx {
        transaction,
        after,
        views,
    } = tx;
    transaction.commit()?;
    if let Some(last) = changes.last() {
        views.commit(last.seq);
    }
    journal.publish(changes);
    if paths_changed {
        journal.checkout_paths.notify_one();
    }
    for hook in after {
        hook(views);
    }
    Ok(value)
}

/// Opens a connection. Only the writer may create the file: a reader that
/// finds it missing fails instead of reading an empty database.
fn connect(path: &Path, read_only: bool) -> rusqlite::Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    if !read_only {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "foreign_keys", true)?;
    if read_only {
        connection.pragma_update(None, "query_only", true)?;
    } else {
        // A successful RPC or a post-commit effect can rely on this commit
        // surviving a power loss. In WAL mode NORMAL would only sync at
        // checkpoints.
        connection.pragma_update(None, "synchronous", "FULL")?;
    }
    Ok(connection)
}

/// The schema, one migration per file. Applied with foreign keys off so a
/// migration can rebuild a referenced table, and checked afterwards.
fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(include_str!("../../migrations/0001_baseline.sql")),
        M::up(include_str!("../../migrations/0002_tasks_and_runs.sql")).foreign_key_check(),
        M::up(include_str!("../../migrations/0003_queue_held.sql")),
        M::up(include_str!(
            "../../migrations/0004_harness_catalog_checks.sql"
        )),
        M::up(include_str!("../../migrations/0005_tasks_undelivered.sql")),
        M::up(include_str!(
            "../../migrations/0006_proxied_parent_environment.sql"
        )),
        M::up(include_str!("../../migrations/0007_delegated_runs.sql")),
        M::up(include_str!(
            "../../migrations/0008_delegation_cancellations.sql"
        )),
        M::up(include_str!("../../migrations/0009_change_journal.sql")),
        M::up(include_str!("../../migrations/0010_run_failures.sql")),
        M::up(include_str!("../../migrations/0011_legacy_run_failure.sql")),
        M::up(include_str!("../../migrations/0012_setup_failures.sql")),
        M::up(include_str!("../../migrations/0013_stop_intents.sql")),
        M::up(include_str!("../../migrations/0014_pill_labels.sql")),
        M::up(include_str!("../../migrations/0015_admission_waits.sql")),
        M::up(include_str!("../../migrations/0016_draft_revisions.sql")),
        M::up(include_str!("../../migrations/0017_request_summary.sql")),
        M::up(include_str!("../../migrations/0018_journal_branch.sql")),
        M::up(include_str!("../../migrations/0019_image_previews.sql")),
        M::up(include_str!("../../migrations/0020_receipts.sql")).foreign_key_check(),
        M::up(include_str!("../../migrations/0021_thread_effects.sql")),
        M::up(include_str!(
            "../../migrations/0022_owned_workspace_state.sql"
        )),
        M::up(include_str!("../../migrations/0023_blob_collections.sql")),
    ])
}

/// Brings the database at `connection` to the current schema.
fn migrate(connection: &mut Connection) -> Result<(), MigrateError> {
    connection.pragma_update(None, "foreign_keys", false)?;
    adopt_toasty(connection)?;
    migrations().to_latest(connection)?;
    Ok(())
}

/// Moves a database Toasty created onto `user_version`. Toasty's last two
/// migrations left it at [`migrations`]'s baseline; the last one, which only
/// dropped fork records, is applied here if missing.
fn adopt_toasty(connection: &mut Connection) -> Result<(), MigrateError> {
    let toasty: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = '__toasty_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !toasty {
        return Ok(());
    }
    let tx = connection.transaction()?;
    let latest: i64 = tx.query_row("SELECT max(id) FROM __toasty_migrations", [], |row| {
        row.get(0)
    })?;
    match latest {
        29 => {}
        28 => tx.execute_batch(
            "DROP TABLE fork_requests;
             ALTER TABLE threads DROP COLUMN forked_from;
             ALTER TABLE threads DROP COLUMN forked_at;
             UPDATE threads
             SET session = json_set(session, '$.handoff', json_object('kind', 'reopened'))
             WHERE json_extract(session, '$.handoff.kind') = 'forked';",
        )?,
        latest => return Err(MigrateError::TooOld(latest)),
    }
    tx.execute_batch("DROP TABLE __toasty_migrations; PRAGMA user_version = 1;")?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every migration applies to an empty database and leaves foreign keys
    /// consistent.
    #[test]
    fn migrates_an_empty_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut connection = connect(&dir.path().join("db.sqlite3"), false).unwrap();
        migrate(&mut connection).unwrap();
    }

    #[test]
    fn upgrades_a_populated_database_and_resets_a_pruned_cursor() {
        use viz_protocol::DraftId;

        let dir = tempfile::tempdir().unwrap();
        let mut connection = connect(&dir.path().join("db.sqlite3"), false).unwrap();
        migrations().to_version(&mut connection, 8).unwrap();
        let id = DraftId::new();
        connection
            .execute(
                r#"INSERT INTO drafts (id, launch, prompt, updated_at)
             VALUES (?1, '{}', '{"text":"existing draft","refs":[]}', 1)"#,
                [id],
            )
            .unwrap();

        migrate(&mut connection).unwrap();
        let journal = Journal::new("test".into(), &std::collections::BTreeMap::new());
        Journal::initialize(&connection).unwrap();
        let baseline = journal.cursor(&connection).unwrap();
        let original = super::super::drafts::read_draft(&connection, id)
            .unwrap()
            .unwrap();
        assert_eq!(original.prompt.text, "existing draft");
        assert_eq!(original.revision, 1);

        let mut views = Views::new(watch::channel(Arc::new(LiveViews::new(baseline.seq))).0);
        let aborted = transact(&mut connection, &journal, &mut views, |tx| {
            tx.execute("UPDATE drafts SET updated_at = 2 WHERE id = ?1", [id])?;
            Err::<(), _>(Error::invalid("abort this edit"))
        });
        assert!(aborted.is_err());
        assert_eq!(journal.cursor(&connection).unwrap(), baseline);

        transact(&mut connection, &journal, &mut views, |tx| {
            tx.execute_batch(
                r#"WITH RECURSIVE n(i) AS (
                     SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 8300
                 )
                 INSERT INTO drafts (id, launch, prompt, updated_at)
                 SELECT randomblob(16), '{}', '{"text":"","refs":[]}', i FROM n;"#,
            )?;
            Ok(())
        })
        .unwrap();

        assert!(
            journal
                .replay(&connection, baseline, None)
                .unwrap()
                .is_none()
        );
        let recent = journal.cursor(&connection).unwrap();
        transact(&mut connection, &journal, &mut views, |tx| {
            tx.execute("DELETE FROM drafts WHERE id = ?1", [id])?;
            Ok(())
        })
        .unwrap();
        let (cursor, replay, more) = journal.replay(&connection, recent, None).unwrap().unwrap();
        assert!(cursor.seq > recent.seq);
        assert!(!more);
        assert!(matches!(&replay[..], [
            super::super::journal::Payload::Directory(viz_protocol::WorkspaceChange::DraftRemoved { draft })
        ] if *draft == id));
    }

    #[test]
    fn fallback_settles_when_the_end_entry_cannot_be_written() {
        use viz_protocol::{RunId, ThreadId};

        type Fallback = (
            String,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
        );

        let dir = tempfile::tempdir().unwrap();
        let mut connection = connect(&dir.path().join("db.sqlite3"), false).unwrap();
        migrate(&mut connection).unwrap();
        let thread = ThreadId::new();
        let run = RunId::new();
        connection
            .execute(
                "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, session)
                 VALUES (?1, 'test', 0, 'echo', '/tmp', 0, '{}')",
                rusqlite::params![thread],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO runs (id, thread, kind, status, prompt)
                 VALUES (?1, ?2, 'prompt', 'running', 'prompt')",
                rusqlite::params![run, thread],
            )
            .unwrap();

        connection
            .execute_batch(
                "CREATE TRIGGER reject_run_end BEFORE INSERT ON entries WHEN NEW.kind = 'run'
                 BEGIN SELECT RAISE(ABORT, 'end entry unavailable'); END;",
            )
            .unwrap();
        crate::workspace::runs::mark_unsettled(&connection, run, "harness lost").unwrap();
        let (status, ended, error, reason, certainty, retry_at, late): Fallback = connection
            .query_row(
                "SELECT status, end_entry IS NOT NULL, error, failure_reason, failure_certainty,
                        retry_at, late_outcome
                 FROM runs WHERE id = ?1",
                [run],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert!(!ended);
        assert_eq!(error.as_deref(), Some("harness lost"));
        assert_eq!(reason.as_deref(), Some("harness_lost"));
        assert_eq!(certainty.as_deref(), Some("possibly_executed"));
        assert!(retry_at.is_none());
        assert!(late.is_none());
    }

    #[test]
    fn migrates_legacy_usage_and_auth_failures_to_structured_failures() {
        use viz_protocol::{EntryId, RunId, ThreadId};

        let dir = tempfile::tempdir().unwrap();
        let mut connection = connect(&dir.path().join("db.sqlite3"), false).unwrap();
        migrations().to_version(&mut connection, 10).unwrap();
        let thread = ThreadId::new();
        connection
            .execute(
                "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, session)
                 VALUES (?1, 'test', 0, 'echo', '/tmp', 0, '{}')",
                rusqlite::params![thread],
            )
            .unwrap();
        let cases = [("usage_limit", "rate_limited"), ("auth", "auth")];
        let mut rows = Vec::new();
        for (legacy, expected) in cases {
            let entry = EntryId::new();
            let run = RunId::new();
            let data = format!(
                r#"{{"kind":"run","data":{{"stopReason":"error","error":"old failure","errorKind":"{legacy}","answer":null}}}}"#
            );
            connection
                .execute(
                    "INSERT INTO entries (id, thread, data, kind) VALUES (?1, ?2, ?3, 'run')",
                    rusqlite::params![entry, thread, data],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO runs (id, thread, kind, status, prompt, end_entry)
                     VALUES (?1, ?2, 'prompt', 'failed', 'prompt', ?3)",
                    rusqlite::params![run, thread, entry],
                )
                .unwrap();
            rows.push((entry, run, expected));
        }

        migrate(&mut connection).unwrap();

        for (entry, run, expected) in rows {
            let (reason, certainty, legacy_field): (String, String, Option<String>) = connection
                .query_row(
                    "SELECT json_extract(data, '$.data.failure.reason'),
                            json_extract(data, '$.data.failure.certainty'),
                            json_extract(data, '$.data.errorKind')
                     FROM entries WHERE id = ?1",
                    [entry],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(reason, expected);
            assert_eq!(certainty, "possibly_executed");
            assert!(legacy_field.is_none());
            let (reason, certainty): (String, String) = connection
                .query_row(
                    "SELECT failure_reason, failure_certainty FROM runs WHERE id = ?1",
                    [run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(reason, expected);
            assert_eq!(certainty, "possibly_executed");
        }
    }
}
