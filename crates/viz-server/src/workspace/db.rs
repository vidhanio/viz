//! The workspace's SQLite database.
//!
//! sqlx drives SQLite from Tokio without blocking the runtime:
//!
//! - Writes run one at a time, in submission order, on one writer task, each
//!   in a transaction. A write's [`Tx::after`] hooks run on that task right
//!   after its commit, so what they publish leaves in commit order and before
//!   the next write starts. A write whose caller stops waiting still runs to
//!   completion.
//! - Reads run on a pool of `query_only` WAL connections, each inside one
//!   transaction so its statements share a snapshot.
//!
//! [`Database::open`] applies the migrations before either kind of connection
//! opens.

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use sqlx::{
    ConnectOptions as _, Connection as _, Sqlite, SqliteConnection, SqlitePool, Transaction,
    migrate::MigrateError,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    journal::Journal,
    notifications::{LiveViews, Views},
};
use crate::error::Error;

/// Concurrent readers; WAL lets them share the file with the writer.
const READERS: u32 = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type Hook = Box<dyn FnOnce(&mut Views) + Send>;
type Job = Box<
    dyn for<'a> FnOnce(&'a mut SqliteConnection, &'a Journal, &'a mut Views) -> JobFuture<'a>
        + Send,
>;
type JobFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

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
    transaction: Transaction<'a, Sqlite>,
    after: Vec<Hook>,
    views: &'a mut Views,
}

impl Deref for Tx<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.transaction
    }
}

impl DerefMut for Tx<'_> {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.transaction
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
    #[error("initializing the change journal")]
    Journal(#[source] Error),
    #[error("starting the database writer")]
    Writer(#[source] std::io::Error),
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
                let outcome = transact(connection, journal, views, write).await;
                match reply.send(outcome) {
                    Ok(()) => {}
                    Err(_) => tracing::debug!("write caller stopped waiting"),
                }
            })
        });
        self.writer
            .send(WriterMessage::Job(job))
            .map_err(|_| Error::WriterStopped)?;
        result.await.map_err(|_| Error::WriterStopped)?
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
            Box::pin(async move { views.close_watch(thread) })
        });
        match self.writer.send(WriterMessage::Job(job)) {
            Ok(()) => {}
            Err(_) => tracing::debug!(%thread, "the writer stopped before closing its watch"),
        }
    }

    /// Lets earlier jobs finish and waits for the writer to drop its
    /// connection, then closes the reader pool.
    pub(crate) async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.writer.send(WriterMessage::Close(reply)).is_ok() {
            match done.await {
                Ok(()) => {}
                Err(_) => tracing::debug!("writer exited before acknowledging shutdown"),
            }
        }
        self.readers.close().await;
    }
}

async fn run_writer(
    mut connection: SqliteConnection,
    mut inbox: mpsc::UnboundedReceiver<WriterMessage>,
    journal: Arc<Journal>,
    live: watch::Sender<Arc<LiveViews>>,
) {
    let mut views = Views::new(live);
    while let Some(message) = inbox.recv().await {
        match message {
            WriterMessage::Job(job) => job(&mut connection, &journal, &mut views).await,
            WriterMessage::Close(reply) => {
                drop(connection);
                match reply.send(()) {
                    Ok(()) => {}
                    Err(()) => tracing::debug!("shutdown caller stopped waiting"),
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
    let transaction = connection.begin().await?;
    let mut tx = Tx {
        transaction,
        after: Vec::new(),
        views,
    };
    let value = write(&mut tx).await?;
    let paths_changed = sqlx::query("DELETE FROM change_keys WHERE kind = 'checkout_paths'")
        .execute(&mut *tx)
        .await?
        .rows_affected()
        != 0;
    if paths_changed {
        super::git::sync_checkout_paths(&mut tx).await?;
    }
    let changes = journal.record(&mut tx).await?;
    let Tx {
        transaction,
        after,
        views,
    } = tx;
    transaction.commit().await?;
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
