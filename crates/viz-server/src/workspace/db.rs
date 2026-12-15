//! The workspace's SQLite database.
//!
//! sqlx drives SQLite from Tokio without blocking the runtime:
//!
//! - One writer task owns the single write connection and the views commits
//!   publish. It serves its inbox in order: each write runs whole, in one
//!   `BEGIN IMMEDIATE` transaction, and commits and publishes before the next
//!   message, whether or not its caller still waits.
//! - Reads run on a pool of `query_only` WAL connections, each inside one
//!   transaction so its statements share a snapshot. [`Database::pin`] has the
//!   writer start that snapshot between two writes, so it matches the live
//!   views and the change subscription it returns.
//!
//! [`Database::open`] applies the migrations before either kind of connection
//! opens.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::{Deref, DerefMut},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use futures_util::FutureExt as _;
use sqlx::{
    Sqlite, SqliteConnection, SqlitePool, Transaction,
    migrate::MigrateError,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use viz_protocol::{
    DraftId, EnvironmentId, LiveDelta, LiveTurn, Revisioned, ThreadChange, ThreadId,
};

use super::{
    broadcast::{Batch, Change, LiveViews, Payload, Publication, Record, ThreadPresence, Views},
    dirty::{CheckoutPaths, Dirty, Work},
    git::CheckoutInfo,
    ids::StoredId as _,
};
use crate::error::Error;

/// Concurrent readers; WAL lets them share the file with the writer.
const READERS: u32 = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type Hook = Box<dyn FnOnce(&mut Views) + Send>;

/// A write for the writer task to run, type-erased.
type Job =
    Box<dyn for<'w> FnOnce(&'w mut Writer) -> Pin<Box<dyn Future<Output = ()> + Send + 'w>> + Send>;

/// What a write's caller hears back: its commit, its error, or the panic
/// that ended it.
type Outcome<T> = std::thread::Result<Result<Revisioned<T>, Error>>;

/// What the writer task serves, in the order it was sent.
enum Message {
    Write(Job),
    /// Starts `transaction`'s snapshot between two writes.
    Pin {
        transaction: Transaction<'static, Sqlite>,
        reply: oneshot::Sender<Result<Pinned, Error>>,
    },
    /// A notice to publish at the next revision, written nowhere.
    Notice(Record),
    /// An app stopped watching a thread.
    CloseWatch(ThreadId),
    /// Optimizes and closes the write connection, then stops.
    Close(oneshot::Sender<()>),
}

/// The writer task's state: the one write connection, pooled so a
/// transaction owns it, and the views commits publish.
struct Writer {
    pool: SqlitePool,
    views: Views,
    broadcast: Arc<Publication>,
}

impl Writer {
    /// Serves `inbox` until it closes or asks the writer to.
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Message>) {
        while let Some(message) = inbox.recv().await {
            match message {
                Message::Write(job) => job(&mut self).await,
                Message::Pin { transaction, reply } => {
                    drop(reply.send(self.pin(transaction).await));
                }
                Message::Notice(record) => self.notice(record),
                Message::CloseWatch(thread) => {
                    if !self.views.close_watch(thread) {
                        tracing::warn!(%thread, "closing an unregistered live watch");
                    }
                }
                Message::Close(reply) => {
                    if let Err(error) = sqlx::query("PRAGMA optimize").execute(&self.pool).await {
                        tracing::debug!(%error, "PRAGMA optimize failed on database shutdown");
                    }
                    self.pool.close().await;
                    if reply.send(()).is_err() {
                        tracing::debug!("the database closed after its shutdown stopped waiting");
                    }
                    return;
                }
            }
        }
    }

    /// Runs `write` in one transaction, then commits and publishes it.
    async fn transact<T, F, Fut>(&mut self, write: F) -> Result<Revisioned<T>, Error>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = Result<TxCommit<T>, Error>>,
    {
        let transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| {
                if matches!(error, sqlx::Error::PoolClosed) {
                    Error::WriterStopped
                } else {
                    Error::Database(error)
                }
            })?;
        let published = self.views.published();
        let tx = Tx::new(transaction, published.clone(), self.views.watches());
        let TxCommit { tx, value } = write(tx).await?;
        let commit = tx.prepare(&self.broadcast, &published, value).await?;
        commit.apply(&self.broadcast, &mut self.views).await
    }

    /// Starts `transaction`'s snapshot at the latest published revision and
    /// subscribes to every change after it.
    async fn pin(&self, mut transaction: Transaction<'static, Sqlite>) -> Result<Pinned, Error> {
        sqlx::query_scalar!("SELECT 1 AS \"pinned!: i64\" FROM environment")
            .fetch_optional(&mut *transaction)
            .await?;
        Ok(Pinned {
            live: self.views.published(),
            updates: self.broadcast.updates.subscribe(),
            transaction,
        })
    }

    /// Publishes `record` at the next revision.
    fn notice(&self, mut record: Record) {
        let mut live = self.views.published();
        live.committed += 1;
        record.seq = live.committed;
        self.views.publish(live);
        drop(self.broadcast.updates.send(Change::Committed(Batch {
            records: Arc::from([record]),
            work: Arc::from([]),
        })));
    }
}

pub(crate) struct Database {
    writer: mpsc::UnboundedSender<Message>,
    live: watch::Receiver<LiveViews>,
    readers: SqlitePool,
    path: PathBuf,
    environment_id: EnvironmentId,
}

/// A write transaction, owned by the write running in it. It dereferences
/// to its connection for queries; dropping it rolls the write back, and
/// [`Tx::commit`] hands it back to commit.
pub(crate) struct Tx {
    transaction: Transaction<'static, Sqlite>,
    /// The live views this transaction publishes once it commits.
    pub(super) live: LiveViews,
    /// How many apps watched each thread when it began.
    watches: Arc<HashMap<ThreadId, usize>>,
    /// Threads whose live preview this transaction set.
    previewed: BTreeSet<ThreadId>,
    after: Vec<Hook>,
    pub(super) dirty: Dirty,
}

/// A finished write: its transaction, ready to commit, and what it returns.
pub(crate) struct TxCommit<T> {
    tx: Tx,
    value: T,
}

impl Deref for Tx {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.transaction
    }
}

impl DerefMut for Tx {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.transaction
    }
}

/// What a projection reads: one database snapshot and the live views
/// published at the same revision.
pub(super) struct Snapshot<'a> {
    pub(super) db: &'a mut SqliteConnection,
    pub(super) live: &'a LiveViews,
}

/// A read transaction pinned at the latest published revision, with the
/// live views published at it and every change committed after it.
pub(crate) struct Pinned {
    transaction: Transaction<'static, Sqlite>,
    pub(super) live: LiveViews,
    pub(super) updates: broadcast::Receiver<Change>,
}

impl Pinned {
    /// The revision the snapshot reflects.
    pub(super) const fn rev(&self) -> u64 {
        self.live.committed
    }

    pub(super) fn snapshot(&mut self) -> Snapshot<'_> {
        Snapshot {
            db: &mut self.transaction,
            live: &self.live,
        }
    }
}

impl Tx {
    fn new(
        transaction: Transaction<'static, Sqlite>,
        live: LiveViews,
        watches: Arc<HashMap<ThreadId, usize>>,
    ) -> Self {
        Self {
            transaction,
            live,
            watches,
            previewed: BTreeSet::new(),
            after: Vec::new(),
            dirty: Dirty::default(),
        }
    }

    /// Ends this write with `value`, for the writer to commit.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "write closures return Result<TxCommit<T>, Error>, so returning Result keeps tail and early-return commits uniform"
    )]
    pub(crate) const fn commit<T>(self, value: T) -> Result<TxCommit<T>, Error> {
        Ok(TxCommit { tx: self, value })
    }

    /// Shows `live` as `thread`'s preview once committed. The commit
    /// publishes one delta from the preview published before it.
    pub(super) fn set_live(&mut self, thread: ThreadId, live: Option<LiveTurn>) {
        let previews = Arc::make_mut(&mut self.live.previews);
        match live.map(super::transcript::live_preview) {
            Some(preview) => previews.insert(thread, Arc::new(preview)),
            None => previews.remove(&thread),
        };
        self.previewed.insert(thread);
    }

    /// Shows `presence` as `thread`'s live work and subagents once committed,
    /// publishing its state when it changed.
    pub(super) fn set_presence(&mut self, thread: ThreadId, presence: ThreadPresence) {
        if self.live.presence(thread).as_deref() != Some(&presence) {
            Arc::make_mut(&mut self.live.presence).insert(thread, Arc::new(presence));
            self.dirty.thread_state(thread);
        }
    }

    /// Clears `thread`'s live work and subagents once committed, publishing
    /// its state when any were shown.
    pub(super) fn clear_presence(&mut self, thread: ThreadId) {
        if self.live.presence(thread).is_some() {
            Arc::make_mut(&mut self.live.presence).remove(&thread);
            self.dirty.thread_state(thread);
        }
    }

    pub(super) fn is_watched(&self, thread: ThreadId) -> bool {
        self.watches.contains_key(&thread)
    }

    /// Runs `hook` on the writer's views once this transaction committed,
    /// before the next transaction begins.
    pub(super) fn after_commit(&mut self, hook: impl FnOnce(&mut Views) + Send + 'static) {
        self.after.push(Box::new(hook));
    }

    /// Marks a thread row just inserted with `worktree`, as the home of
    /// `bot` if it names one.
    pub(super) fn thread_created(
        &mut self,
        thread: ThreadId,
        worktree: Option<&str>,
        bot: Option<&str>,
    ) {
        self.dirty.thread(thread);
        if worktree.is_some() {
            self.dirty.checkout_paths();
        }
        if bot.is_some() {
            self.dirty.work(Work::Dreams);
        }
    }

    /// Deletes `thread` with everything that cascades from it, releasing its
    /// delegated tasks first, and marks every projection and owner the
    /// deletion changes.
    pub(super) async fn delete_thread(&mut self, thread: ThreadId) -> Result<(), Error> {
        let id_key = thread.stored();
        let Some(row) = sqlx::query!(
            r#"SELECT worktree IS NOT NULL AS "worktree!: bool",
                      bot IS NOT NULL OR EXISTS (SELECT 1 FROM dreams WHERE thread = ?1)
                          AS "dreams!: bool",
                      EXISTS (SELECT 1 FROM drafts WHERE id = ?1) AS "draft!: bool"
               FROM threads WHERE id = ?1"#,
            id_key,
        )
        .fetch_optional(&mut **self)
        .await?
        else {
            return Ok(());
        };
        super::delegations::release_delegations_of(self, thread).await?;
        sqlx::query!("DELETE FROM threads WHERE id = ?1", id_key)
            .execute(&mut **self)
            .await?;
        // Its runs, requests, segments and draft cascade with it.
        self.dirty.run(thread);
        if row.draft {
            self.dirty.draft(DraftId::for_thread(thread));
        }
        if row.worktree {
            self.dirty.checkout_paths();
        }
        if row.dreams {
            self.dirty.work(Work::Dreams);
        }
        Arc::make_mut(&mut self.live.previews).remove(&thread);
        Arc::make_mut(&mut self.live.presence).remove(&thread);
        Ok(())
    }

    /// Marks the thread and project projections that show `path`'s checkout
    /// HEAD.
    pub(super) async fn checkout_changed(&mut self, path: PathBuf) -> Result<(), Error> {
        let path = super::projects::path_text(&path)?.to_owned();
        let threads = sqlx::query_scalar!("SELECT id FROM threads WHERE worktree = ?1", path)
            .fetch_all(&mut **self)
            .await?;
        for id in threads {
            self.dirty.thread(ThreadId::from_stored(&id)?);
        }
        if sqlx::query_scalar!("SELECT path FROM projects WHERE path = ?1", path)
            .fetch_optional(&mut **self)
            .await?
            .is_some()
        {
            self.dirty.project(&path);
        }
        Ok(())
    }

    /// Brings the checkouts this transaction publishes to the paths its rows
    /// name, returning whether that set changed.
    pub(super) async fn reconcile_membership(&mut self) -> Result<CheckoutPaths, Error> {
        let paths = sqlx::query_scalar!(r#"SELECT path AS "path!: String" FROM projects UNION SELECT worktree FROM threads WHERE worktree IS NOT NULL"#)
            .fetch_all(&mut **self).await?;
        let paths: HashSet<_> = paths.into_iter().map(PathBuf::from).collect();
        let checkouts = &self.live.checkouts;
        if paths.len() == checkouts.len() && paths.iter().all(|path| checkouts.contains_key(path)) {
            return Ok(CheckoutPaths::Unchanged);
        }
        let generation = self.live.committed + 1;
        let checkouts = Arc::make_mut(&mut self.live.checkouts);
        checkouts.retain(|path, _| paths.contains(path));
        for path in paths {
            checkouts.entry(path).or_insert_with(|| CheckoutInfo {
                generation,
                head: super::git::CheckoutHead::Pending,
            });
        }
        Ok(CheckoutPaths::Changed)
    }

    /// Projects what this transaction marked against the views it will
    /// publish, numbering its records after the published revision.
    async fn prepare<T>(
        mut self,
        broadcast: &Publication,
        published: &LiveViews,
        value: T,
    ) -> Result<Commit<T>, Error> {
        let Dirty {
            entries,
            keys,
            work,
            checkout_paths,
        } = std::mem::take(&mut self.dirty);
        let checkout_paths = match checkout_paths {
            CheckoutPaths::Changed => self.reconcile_membership().await?,
            CheckoutPaths::Unchanged => CheckoutPaths::Unchanged,
        };
        let mut seq = published.committed;
        let mut records = Vec::new();
        let mut snapshot = Snapshot {
            db: &mut self.transaction,
            live: &self.live,
        };
        if !entries.is_empty() {
            let mut changed = Vec::with_capacity(entries.len());
            for id in entries {
                if let Some(entry) = super::transcript::changed_entry(snapshot.db, id).await? {
                    changed.push(entry);
                }
            }
            changed.sort_by_key(|(_, entry)| entry.seq);
            for (thread, entry) in changed {
                seq += 1;
                records.push(Record::encode(
                    seq,
                    Some(thread),
                    Payload::Thread(ThreadChange::Upsert(vec![entry])),
                )?);
            }
        }
        for key in keys {
            if let Some((thread, payload)) = broadcast.project(&mut snapshot, key).await? {
                seq += 1;
                records.push(Record::encode(seq, thread, payload)?);
            }
        }
        for thread in self.previewed {
            let prior = published.previews.get(&thread).map(Arc::as_ref);
            let next = self.live.previews.get(&thread).map(Arc::as_ref);
            if prior != next {
                seq += 1;
                let delta = ThreadChange::Live(LiveDelta::between(prior, next));
                records.push(Record::encode(seq, Some(thread), Payload::Thread(delta))?);
            }
        }
        self.live.committed = seq;
        Ok(Commit {
            transaction: self.transaction,
            value,
            records,
            work,
            live: self.live,
            checkout_paths,
            hooks: self.after,
        })
    }
}

/// A prepared write: what it returns, publishes and wakes once it commits.
struct Commit<T> {
    transaction: Transaction<'static, Sqlite>,
    value: T,
    records: Vec<Record>,
    work: BTreeSet<Work>,
    live: LiveViews,
    checkout_paths: CheckoutPaths,
    hooks: Vec<Hook>,
}

impl<T> Commit<T> {
    /// Commits `transaction`, then publishes its views before its records,
    /// so a reader pinned after the records sees the views that match them.
    async fn apply(
        self,
        broadcast: &Publication,
        views: &mut Views,
    ) -> Result<Revisioned<T>, Error> {
        self.transaction.commit().await?;
        let rev = self.live.committed;
        views.publish(self.live);
        // A work-only commit still reaches the owners its work names.
        if !self.records.is_empty() || !self.work.is_empty() {
            drop(broadcast.updates.send(Change::Committed(Batch {
                records: self.records.into(),
                work: self.work.into_iter().collect(),
            })));
        }
        if self.checkout_paths == CheckoutPaths::Changed {
            broadcast.checkout_paths.notify_one();
        }
        for hook in self.hooks {
            hook(views);
        }
        Ok(Revisioned {
            rev,
            value: self.value,
        })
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
    #[error("reading the environment id from {path}: {problem}")]
    Environment { path: PathBuf, problem: String },
}

impl Database {
    /// Opens the database at `path`, creating and migrating it as needed.
    /// Commits publish through `broadcast`.
    pub(super) async fn open(
        path: &Path,
        broadcast: Arc<Publication>,
    ) -> Result<Self, DatabaseError> {
        let opening = |source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        };
        // One connection that never idles out: the writer holds SQLite's
        // write lock alone, and a transaction owns its connection.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(Self::writer_options(path))
            .await
            .map_err(opening)?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|source| DatabaseError::Migrate {
                path: path.to_owned(),
                source,
            })?;
        let environment_id = Self::environment(&pool, path).await?;
        // Seed SQLite query-planner statistics once at startup per SQLite's
        // `PRAGMA optimize` guidance for long-lived connections.
        sqlx::query("PRAGMA optimize = 0x10002")
            .execute(&pool)
            .await
            .map_err(opening)?;
        let readers = SqlitePoolOptions::new()
            .max_connections(READERS)
            .connect_with(Self::reader_options(path))
            .await
            .map_err(opening)?;
        let (views, live) = watch::channel(LiveViews::default());
        let (writer, inbox) = mpsc::unbounded_channel();
        let owner = Writer {
            pool,
            views: Views::new(views),
            broadcast,
        };
        tokio::spawn(owner.run(inbox));
        Ok(Self {
            writer,
            live,
            readers,
            path: path.to_owned(),
            environment_id,
        })
    }

    /// The environment's persistent identity, minted with its database.
    pub(super) const fn environment_id(&self) -> EnvironmentId {
        self.environment_id
    }

    /// Runs `read` against one snapshot of the database.
    pub(crate) async fn read<T, F>(&self, read: F) -> Result<T, Error>
    where
        F: for<'a> AsyncFnOnce(&'a mut SqliteConnection) -> Result<T, Error> + Send,
    {
        let mut transaction = self.readers.begin().await?;
        let value = read(&mut transaction).await?;
        transaction.rollback().await?;
        Ok(value)
    }

    /// Pins a read snapshot at the latest published revision. The reader
    /// connection is taken first; the writer only starts its snapshot
    /// between two writes, and reading what it holds never blocks a writer.
    pub(super) async fn pin(&self) -> Result<Pinned, Error> {
        let transaction = self.readers.begin().await?;
        let (reply, pinned) = oneshot::channel();
        self.send(Message::Pin { transaction, reply })?;
        pinned.await.map_err(|_closed| Error::WriterStopped)?
    }

    /// Runs `write` in a transaction, committing what [`Tx::commit`] ends it
    /// with and rolling back on `Err`.
    pub(crate) async fn write<T, F, Fut>(&self, write: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(Tx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TxCommit<T>, Error>> + Send + 'static,
    {
        Ok(self.write_revisioned(write).await?.value)
    }

    /// Runs `write` as [`Self::write`] does, returning the revision its
    /// commit published. The writer runs it whole even if its caller stops
    /// waiting; a panic in it reaches the caller.
    pub(crate) async fn write_revisioned<T, F, Fut>(&self, write: F) -> Result<Revisioned<T>, Error>
    where
        T: Send + 'static,
        F: FnOnce(Tx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TxCommit<T>, Error>> + Send + 'static,
    {
        let (reply, outcome) = oneshot::channel::<Outcome<T>>();
        self.send(Message::Write(Box::new(move |writer| {
            Box::pin(async move {
                let outcome = AssertUnwindSafe(writer.transact(write))
                    .catch_unwind()
                    .await;
                drop(reply.send(outcome));
            })
        })))?;
        match outcome.await {
            Ok(Ok(result)) => result,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => Err(Error::WriterStopped),
        }
    }

    fn send(&self, message: Message) -> Result<(), Error> {
        self.writer
            .send(message)
            .map_err(|_closed| Error::WriterStopped)
    }

    /// The live views of the latest commit.
    pub(super) fn live(&self) -> LiveViews {
        self.live.borrow().clone()
    }

    /// Follows the live views commit by commit.
    pub(super) fn watch_live(&self) -> watch::Receiver<LiveViews> {
        self.live.clone()
    }

    /// Broadcasts a transient session notice in commit sequence order without
    /// writing any row to SQLite.
    pub(super) fn publish_notice(&self, thread: ThreadId, notice: viz_protocol::SessionNotice) {
        let payload = Payload::Thread(ThreadChange::Notice(notice));
        match Record::encode(0, Some(thread), payload) {
            Ok(record) => drop(self.send(Message::Notice(record))),
            Err(error) => tracing::warn!(%thread, %error, "encoding live ACP notice"),
        }
    }

    /// Releases one app's watch on `thread`, before any write sent after it.
    pub(super) fn close_watch(&self, thread: ThreadId) {
        drop(self.send(Message::CloseWatch(thread)));
    }

    /// Lets earlier writes finish, optimizes and closes the writer, then
    /// closes the reader pool. Later writes fail with
    /// [`Error::WriterStopped`].
    pub(crate) async fn shutdown(&self) {
        let (reply, closed) = oneshot::channel();
        if self.send(Message::Close(reply)).is_ok() {
            drop(closed.await);
        }
        self.readers.close().await;
    }

    /// Reads the environment's id, minting it on the database's first open.
    async fn environment(pool: &SqlitePool, path: &Path) -> Result<EnvironmentId, DatabaseError> {
        let opening = |source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        };
        if let Some(id) = sqlx::query_scalar!("SELECT id FROM environment")
            .fetch_optional(pool)
            .await
            .map_err(opening)?
        {
            return EnvironmentId::from_stored(&id).map_err(|error| DatabaseError::Environment {
                path: path.to_owned(),
                problem: error.to_string(),
            });
        }
        let environment_id = EnvironmentId::new();
        let environment_key = environment_id.stored();
        sqlx::query!(
            "INSERT INTO environment (id, created_at) VALUES (?1, ?2)",
            environment_key,
            super::now(),
        )
        .execute(pool)
        .await
        .map_err(opening)?;
        Ok(environment_id)
    }

    /// The writer serializes commits and enables WAL; a successful RPC can
    /// rely on its commit surviving a power loss, so `synchronous` is `FULL`.
    fn writer_options(path: &Path) -> SqliteConnectOptions {
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .pragma("temp_store", "MEMORY")
            .pragma("cache_size", "-16384")
            .busy_timeout(BUSY_TIMEOUT)
    }

    /// Readers never create the file and must not write, even by accident.
    fn reader_options(path: &Path) -> SqliteConnectOptions {
        SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .pragma("query_only", "true")
            .pragma("temp_store", "MEMORY")
            .pragma("cache_size", "-16384")
            .busy_timeout(BUSY_TIMEOUT)
    }
}
