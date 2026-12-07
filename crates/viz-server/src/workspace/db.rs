//! The workspace's SQLite database.
//!
//! sqlx drives SQLite from Tokio without blocking the runtime:
//!
//! - Writes run one at a time, in submission order, on one writer task, each in
//!   a transaction. A write's [`Tx::after`] hooks run on that task right after
//!   its commit, so what they publish leaves in commit order and before the
//!   next write starts. A write whose caller stops waiting still runs to
//!   completion.
//! - Reads run on a pool of `query_only` WAL connections, each inside one
//!   transaction so its statements share a snapshot.
//!
//! [`Database::open`] applies the migrations before either kind of connection
//! opens.

use std::{
    any::Any,
    future::Future,
    ops::{Deref, DerefMut},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    thread,
    time::Duration,
};

use futures_util::FutureExt as _;
use sqlx::{
    ConnectOptions as _, SqliteConnection, SqlitePool,
    migrate::MigrateError,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::sync::{mpsc, oneshot, watch};

use super::journal::{Journal, LiveViews, Views};
use crate::error::Error;

/// Concurrent readers; WAL lets them share the file with the writer.
const READERS: u32 = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type Hook = Box<dyn FnOnce(&mut Views) + Send>;
type Job = Box<
    dyn for<'a> FnOnce(&'a mut SqliteConnection, &'a Journal, &'a mut Views) -> JobFuture<'a>
        + Send,
>;
type JobFuture<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

enum WriterMessage {
    Job(Job),
    Close(oneshot::Sender<()>),
}

pub(crate) struct Database {
    writer: mpsc::UnboundedSender<WriterMessage>,
    live: watch::Receiver<Arc<LiveViews>>,
    readers: SqlitePool,
    path: PathBuf,
}

/// A write transaction. It derefs to the connection for queries; work that
/// must happen only once it commits goes in [`Tx::after`].
pub(crate) struct Tx<'a> {
    connection: &'a mut SqliteConnection,
    after: Vec<Hook>,
    views: &'a mut Views,
}

impl Deref for Tx<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        self.connection
    }
}

impl DerefMut for Tx<'_> {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        self.connection
    }
}

impl Tx<'_> {
    /// Runs `hook` on the writer task once this transaction commits, before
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
            .field("path", &self.path)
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
        source: sqlx::Error,
    },
    #[error("migrating {path}")]
    Migrate {
        path: PathBuf,
        #[source]
        source: MigrateError,
    },
    #[error(
        "the database at {path} predates this version's sqlx schema (found table `{table}`); \
         stop viz, move {directory} aside (for example, `mv {directory} {directory}.pre-sqlx`), \
         and start viz again"
    )]
    Legacy {
        path: PathBuf,
        directory: PathBuf,
        table: String,
    },
    #[error("initializing the change journal")]
    Journal(#[source] Error),
    #[error("starting the database writer")]
    Writer(#[source] std::io::Error),
}

/// Rejects a pre-sqlx state database before migrations touch it.
async fn check_legacy(database: &mut SqliteConnection, path: &Path) -> Result<(), DatabaseError> {
    let opening = |source| DatabaseError::Open {
        path: path.to_owned(),
        source,
    };
    let has_migrations: i64 = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM sqlite_master
               WHERE type = 'table' AND name = '_sqlx_migrations'
           ) AS "present!: i64""#
    )
    .fetch_one(&mut *database)
    .await
    .map_err(opening)?;
    if has_migrations != 0 {
        return Ok(());
    }
    let legacy_table: Option<String> = sqlx::query_scalar!(
        r#"SELECT name AS "name!: String" FROM sqlite_master
           WHERE type = 'table'
             AND name NOT LIKE 'sqlite_%'
             AND name <> '_sqlx_migrations'
           ORDER BY name LIMIT 1"#
    )
    .fetch_optional(&mut *database)
    .await
    .map_err(opening)?;
    let Some(table) = legacy_table else {
        return Ok(());
    };
    Err(DatabaseError::Legacy {
        path: path.to_owned(),
        directory: path.parent().unwrap_or_else(|| Path::new(".")).to_owned(),
        table,
    })
}

impl Database {
    /// Opens the database at `path`, creating and migrating it as needed, and
    /// starts the writer task.
    pub(super) async fn open(path: &Path, journal: Arc<Journal>) -> Result<Self, DatabaseError> {
        let opening = |source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        };
        let writer_options = writer_options(path);
        let mut writer = writer_options.connect().await.map_err(opening)?;
        check_legacy(&mut writer, path).await?;
        sqlx::migrate!("./migrations")
            .run(&mut writer)
            .await
            .map_err(|source| DatabaseError::Migrate {
                path: path.to_owned(),
                source,
            })?;
        Journal::initialize(&mut writer)
            .await
            .map_err(DatabaseError::Journal)?;
        let initial = journal
            .cursor(&mut writer)
            .await
            .map_err(DatabaseError::Journal)?
            .seq;
        let (views, live) = watch::channel(Arc::new(LiveViews::new(initial)));
        let (jobs, inbox) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(DatabaseError::Writer)?;
        thread::Builder::new()
            .name("viz-sqlite-writer".to_owned())
            .spawn(move || {
                runtime.block_on(run_writer(writer, inbox, journal, views));
            })
            .map_err(DatabaseError::Writer)?;
        let readers = SqlitePoolOptions::new()
            .max_connections(READERS)
            .connect_with(reader_options(path))
            .await
            .map_err(opening)?;
        Ok(Self {
            writer: jobs,
            live,
            readers,
            path: path.to_owned(),
        })
    }

    /// Runs `read` against one snapshot of the database.
    pub(crate) async fn read<T, F>(&self, read: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: for<'a> AsyncFnOnce(&'a mut SqliteConnection) -> Result<T, Error> + Send + 'static,
    {
        let mut transaction = self.readers.begin().await?;
        let value = read(&mut transaction).await?;
        transaction.rollback().await?;
        Ok(value)
    }

    /// Runs `write` in a transaction on the writer task, committing on `Ok`
    /// and rolling back on `Err`.
    pub(crate) async fn write<T, F>(&self, write: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a mut Tx<'b>) -> Result<T, Error> + Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        let job: Job = Box::new(move |connection, journal, views| {
            Box::pin(async move {
                let outcome = AssertUnwindSafe(transact(connection, journal, views, write))
                    .catch_unwind()
                    .await;
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(payload) => {
                        tracing::error!(
                            panic = panic_message(payload.as_ref()),
                            "a database write panicked"
                        );
                        rollback(connection, "panicked write").await;
                        Err(Error::WriterPanicked)
                    }
                };
                if reply.send(outcome).is_err() {
                    tracing::debug!("write caller stopped waiting");
                }
            })
        });
        if self.writer.send(WriterMessage::Job(job)).is_err() {
            tracing::debug!("the database writer stopped before accepting a write");
            return Err(Error::WriterStopped);
        }
        result.await.map_err(|error| {
            tracing::debug!(%error, "the database writer stopped before answering a write");
            Error::WriterStopped
        })?
    }

    pub(super) fn revision(&self) -> u64 {
        self.live.borrow().committed
    }

    pub(super) fn live(&self) -> Arc<LiveViews> {
        Arc::clone(&self.live.borrow())
    }

    /// Releases one app's watch on `thread`.
    pub(super) fn close_watch(&self, thread: viz_protocol::ThreadId) {
        let job: Job = Box::new(move |_connection, _journal, views| {
            Box::pin(async move {
                if !views.close_watch(thread) {
                    tracing::warn!(%thread, "closing an unregistered live watch");
                }
            })
        });
        if self.writer.send(WriterMessage::Job(job)).is_err() {
            tracing::debug!(%thread, "the writer stopped before closing its watch");
        }
    }

    /// Lets earlier jobs finish and waits for the writer to drop its
    /// connection, then closes the reader pool.
    pub(crate) async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.writer.send(WriterMessage::Close(reply)).is_ok()
            && let Err(error) = done.await
        {
            tracing::debug!(%error, "writer exited before acknowledging shutdown");
        }
        self.readers.close().await;
    }
}

#[expect(
    clippy::future_not_send,
    reason = "the writer's transaction jobs are non-Send and run on its dedicated current-thread runtime"
)]
async fn run_writer(
    mut connection: SqliteConnection,
    mut inbox: mpsc::UnboundedReceiver<WriterMessage>,
    journal: Arc<Journal>,
    live: watch::Sender<Arc<LiveViews>>,
) {
    let mut views = Views::new(live);
    while let Some(message) = inbox.recv().await {
        match message {
            WriterMessage::Job(job) => {
                let outcome =
                    AssertUnwindSafe(job(&mut connection, &journal, &mut views)).catch_unwind();
                if let Err(payload) = outcome.await {
                    tracing::error!(
                        panic = panic_message(payload.as_ref()),
                        "a database writer job panicked"
                    );
                }
            }
            WriterMessage::Close(reply) => {
                drop(connection);
                if reply.send(()).is_err() {
                    tracing::debug!("shutdown caller stopped waiting");
                }
                return;
            }
        }
    }
}

async fn transact<T, F>(
    connection: &mut SqliteConnection,
    journal: &Journal,
    views: &mut Views,
    write: F,
) -> Result<T, Error>
where
    T: Send,
    F: for<'a, 'b> AsyncFnOnce(&'a mut Tx<'b>) -> Result<T, Error> + Send + 'static,
{
    connection.begin_with("BEGIN IMMEDIATE").await?;
    let mut tx = Tx {
        connection,
        after: Vec::new(),
        views,
    };
    let outcome = async {
        let value = write(&mut tx).await?;
        let paths_changed = sqlx::query!("DELETE FROM change_keys WHERE kind = 'checkout_paths'")
            .execute(&mut *tx)
            .await?
            .rows_affected()
            != 0;
        if paths_changed {
            super::git::sync_checkout_paths(&mut tx).await?;
        }
        let changes = journal.record(&mut tx).await?;
        Ok((value, changes, paths_changed))
    }
    .await;
    let Tx {
        connection,
        after,
        views,
    } = tx;
    match outcome {
        Ok((value, changes, paths_changed)) => {
            if let Err(error) = sqlx::query("COMMIT").execute(&mut *connection).await {
                rollback(connection, "write whose commit failed").await;
                return Err(error.into());
            }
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
        Err(error) => {
            rollback(connection, "failed write").await;
            Err(error)
        }
    }
}

/// Rolls back a transaction after a failed or panicked write.
async fn rollback(connection: &mut SqliteConnection, context: &'static str) {
    if let Err(error) = sqlx::query("ROLLBACK").execute(&mut *connection).await {
        tracing::warn!(%error, context, "rolling back a write");
    }
}

/// Starts a write transaction with SQLite's immediate lock, so contention is
/// visible before the caller starts composing the write.
trait BeginImmediate {
    async fn begin_with(&mut self, statement: &'static str) -> Result<(), sqlx::Error>;
}

impl BeginImmediate for SqliteConnection {
    async fn begin_with(&mut self, statement: &'static str) -> Result<(), sqlx::Error> {
        sqlx::query(statement).execute(self).await.map(|_| ())
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic")
}

/// The writer serializes commits and enables WAL; a successful RPC can rely
/// on its commit surviving a power loss, so `synchronous` is `FULL`.
fn writer_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
}

/// Readers never create the file and must not write, even by accident.
fn reader_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .pragma("query_only", "true")
        .busy_timeout(BUSY_TIMEOUT)
}

#[cfg(test)]
mod schema_tests {
    use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

    use super::*;

    async fn migrated() -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("open an in-memory database");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("apply the schema");
        sqlx::query(
            "INSERT INTO threads \
             (id, title, user_title, harness, cwd, updated_at, session) \
             VALUES (?, 'schema test', 0, 'echo', '/tmp', 0, '{}')",
        )
        .bind([1_u8; 16].to_vec())
        .execute(&pool)
        .await
        .expect("insert a thread");
        pool
    }

    async fn insert_run(
        pool: &SqlitePool,
        id: u8,
        status: &str,
        end_entry: Option<Vec<u8>>,
        error: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO runs \
             (id, thread, kind, status, prompt, end_entry, error) \
             VALUES (?, ?, 'prompt', ?, 'schema test', ?, ?)",
        )
        .bind([id; 16].to_vec())
        .bind([1_u8; 16].to_vec())
        .bind(status)
        .bind(end_entry)
        .bind(error)
        .execute(pool)
        .await
        .map(|_| ())
    }

    #[tokio::test]
    async fn terminal_runs_cannot_restart() {
        let pool = migrated().await;
        insert_run(&pool, 2, "completed", Some([9_u8; 16].to_vec()), None)
            .await
            .expect("insert a completed run");

        for status in ["queued", "running"] {
            let error = sqlx::query("UPDATE runs SET status = ?, end_entry = NULL WHERE id = ?")
                .bind(status)
                .bind([2_u8; 16].to_vec())
                .execute(&pool)
                .await
                .expect_err("a terminal run cannot move back to active");
            assert!(
                error.to_string().contains("terminal"),
                "unexpected error for {status}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn terminal_statuses_have_their_required_outcome() {
        let pool = migrated().await;

        let error = insert_run(&pool, 3, "completed", None, None)
            .await
            .expect_err("completed needs an end entry");
        assert!(error.to_string().contains("CHECK"));

        let error = insert_run(&pool, 4, "failed", None, None)
            .await
            .expect_err("failed needs an error");
        assert!(error.to_string().contains("CHECK"));
    }

    #[tokio::test]
    async fn a_thread_has_at_most_one_running_run() {
        let pool = migrated().await;
        insert_run(&pool, 5, "running", None, None)
            .await
            .expect("insert the first running run");

        let error = insert_run(&pool, 6, "running", None, None)
            .await
            .expect_err("a second running run is rejected");
        assert!(error.to_string().contains("UNIQUE"));
    }
}
