//! The workspace's SQLite database.
//!
//! sqlx drives SQLite from Tokio without blocking the runtime:
//!
//! - Writes run one at a time, in submission order, on one writer task, each in
//!   a transaction. A write whose caller stops waiting still runs to
//!   completion.
//! - Reads run on a pool of `query_only` WAL connections, each inside one
//!   transaction so its statements share a snapshot.
//!
//! [`Database::open`] applies the migrations before either kind of connection
//! opens.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap, HashSet},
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
    ConnectOptions as _, Connection as _, SqliteConnection, SqlitePool,
    migrate::MigrateError,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::sync::{mpsc, oneshot, watch};
use viz_protocol::EnvironmentId;

use super::{
    broadcast::{Batch, Change, LiveViews, Publication, Record, ThreadPresence, Views},
    capture::{Capture, Key, Touched, Work},
    git::{CheckoutInfo, Checkouts},
    ids::StoredId as _,
};
use crate::error::Error;

/// Concurrent readers; WAL lets them share the file with the writer.
const READERS: u32 = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type Hook = Box<dyn FnOnce(&mut Views) + Send>;
type Job = Box<dyn for<'a> FnOnce(&'a mut Writer, &'a Publication) -> JobFuture<'a> + Send>;
type Captured = std::sync::mpsc::Receiver<Result<Vec<Touched>, Error>>;
type JobFuture<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// What the writer task owns: its connection, the rows its preupdate hook
/// captured, and the views it publishes.
struct Writer {
    connection: SqliteConnection,
    rows: Captured,
    views: Views,
}

enum WriterMessage {
    Job(Job),
    Close(oneshot::Sender<()>),
}

pub(crate) struct Database {
    writer: mpsc::UnboundedSender<WriterMessage>,
    live: watch::Receiver<Arc<LiveViews>>,
    readers: SqlitePool,
    path: PathBuf,
    environment_id: EnvironmentId,
}

/// A write transaction dereferences to its connection for queries.
pub(crate) struct Tx<'a> {
    connection: &'a mut SqliteConnection,
    after: Vec<Hook>,
    views: &'a mut Views,
    live_change: Option<Record>,
    /// Presence this transaction changes, by thread; `None` clears it.
    staged_presence: HashMap<viz_protocol::ThreadId, Option<Arc<ThreadPresence>>>,
    pub(super) work: BTreeSet<Work>,
    pub(super) keys: BTreeSet<Key>,
    pub(super) checkouts: Arc<Checkouts>,
    pub(super) peers: Arc<HashSet<String>>,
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
    pub(super) fn set_live(
        &mut self,
        thread: viz_protocol::ThreadId,
        live: Option<viz_protocol::LiveTurn>,
    ) -> Result<(), Error> {
        let preview = live.map(super::transcript::live_preview);
        let prior = self.views.preview(thread);
        if prior.as_deref() != preview.as_ref() {
            let delta = viz_protocol::LiveDelta::between(prior.as_deref(), preview.as_ref());
            self.live_change = Some(Record {
                seq: 0,
                thread: Some(thread),
                change: super::broadcast::RecordChange::Thread(
                    viz_protocol::Encoded::new(&viz_protocol::ThreadChange::Live(delta))
                        .map_err(Error::Encode)?,
                ),
                binding: super::broadcast::BindingChange::Unchanged,
            });
            self.after_views(move |views| views.install_preview(thread, preview));
        }
        Ok(())
    }

    /// Shows `presence` as `thread`'s live work and subagents once committed,
    /// publishing its state when it changed.
    pub(super) fn set_presence(
        &mut self,
        thread: viz_protocol::ThreadId,
        presence: ThreadPresence,
    ) {
        if self.presence(thread).as_deref() != Some(&presence) {
            self.staged_presence
                .insert(thread, Some(Arc::new(presence)));
            self.keys.insert(Key::State(thread));
        }
    }

    /// Clears `thread`'s live work and subagents once committed, publishing
    /// its state when any were shown.
    pub(super) fn clear_presence(&mut self, thread: viz_protocol::ThreadId) {
        if self.presence(thread).is_some() {
            self.staged_presence.insert(thread, None);
            self.keys.insert(Key::State(thread));
        }
    }

    /// The live work and subagents `thread` shows within this transaction.
    pub(super) fn presence(&self, thread: viz_protocol::ThreadId) -> Option<Arc<ThreadPresence>> {
        self.staged_presence
            .get(&thread)
            .map_or_else(|| self.views.presence(thread), Option::clone)
    }

    pub(super) fn revision(&self) -> u64 {
        self.views.revision()
    }

    pub(super) async fn checkout_changed(&mut self, path: PathBuf) -> Result<(), Error> {
        let path = super::projects::path_text(&path)?.to_owned();
        let threads = sqlx::query_scalar!("SELECT id FROM threads WHERE worktree = ?1", path)
            .fetch_all(&mut **self)
            .await?;
        for id in threads {
            self.keys
                .extend(Key::thread(viz_protocol::ThreadId::from_stored(&id)?));
        }
        if sqlx::query_scalar!("SELECT path FROM projects WHERE path = ?1", path)
            .fetch_optional(&mut **self)
            .await?
            .is_some()
        {
            self.keys.insert(Key::Project(path));
        }
        Ok(())
    }

    pub(super) async fn reconcile_membership(&mut self) -> Result<bool, Error> {
        let paths = sqlx::query_scalar!(r#"SELECT path AS "path!: String" FROM projects UNION SELECT worktree FROM threads WHERE worktree IS NOT NULL"#)
            .fetch_all(&mut **self).await?;
        let paths: HashSet<_> = paths.into_iter().map(PathBuf::from).collect();
        if paths.len() == self.checkouts.len()
            && paths.iter().all(|path| self.checkouts.contains_key(path))
        {
            return Ok(false);
        }
        let generation = self.revision() + 1;
        let checkouts = Arc::make_mut(&mut self.checkouts);
        checkouts.retain(|path, _| paths.contains(path));
        for path in paths {
            checkouts.entry(path).or_insert_with(|| CheckoutInfo {
                generation,
                head: super::git::CheckoutHead::Pending,
            });
        }
        Ok(true)
    }

    /// Install previews and open or remove watches in commit order so the
    /// next transaction sees exactly the views belonging to its baseline.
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
    #[error("reading the environment id from {path}: {problem}")]
    Environment { path: PathBuf, problem: String },
    #[error("the change capture does not match {path}: {problem}")]
    Capture { path: PathBuf, problem: String },
    #[error("starting the database writer")]
    Writer(#[source] std::io::Error),
}

impl Database {
    /// Opens the database at `path`, creating and migrating it as needed, and
    /// starts the writer task.
    pub(super) async fn open(
        path: &Path,
        broadcast: Arc<Publication>,
    ) -> Result<Self, DatabaseError> {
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
        let environment_id = ensure_environment(&mut writer, path).await?;
        // Seed SQLite query-planner statistics once at startup per SQLite's
        // `PRAGMA optimize` guidance for long-lived connections.
        sqlx::query("PRAGMA optimize = 0x10002")
            .execute(&mut writer)
            .await
            .map_err(opening)?;
        let rows = capture(&mut writer, path).await?;
        let (views, live) = watch::channel(Arc::new(LiveViews::new(0)));
        let (jobs, inbox) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(DatabaseError::Writer)?;
        thread::Builder::new()
            .name("viz-sqlite-writer".to_owned())
            .spawn(move || {
                let writer = Writer {
                    connection: writer,
                    rows,
                    views: Views::new(views),
                };
                runtime.block_on(run_writer(writer, inbox, broadcast));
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
        Ok(self.write_revisioned(write).await?.value)
    }

    /// Returns the sequence of this transaction even when another writer job
    /// finishes before the caller wakes.
    pub(crate) async fn write_revisioned<T, F>(
        &self,
        write: F,
    ) -> Result<viz_protocol::Revisioned<T>, Error>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a mut Tx<'b>) -> Result<T, Error> + Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        let job: Job = Box::new(move |writer, broadcast| {
            Box::pin(async move {
                let outcome = AssertUnwindSafe(transact(writer, broadcast, write))
                    .catch_unwind()
                    .await;
                let outcome = match outcome {
                    Ok(outcome) => {
                        outcome.map(|commit| commit.dispatch(broadcast, &mut writer.views))
                    }
                    Err(payload) => {
                        tracing::error!(
                            panic = panic_message(payload.as_ref()),
                            "a database write panicked"
                        );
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

    pub(super) fn live(&self) -> Arc<LiveViews> {
        Arc::clone(&self.live.borrow())
    }

    /// Broadcasts a transient session notice in commit sequence order without
    /// writing any row to SQLite.
    pub(super) fn publish_notice(
        &self,
        thread: viz_protocol::ThreadId,
        notice: viz_protocol::SessionNotice,
    ) {
        let job: Job = Box::new(move |writer, broadcast| {
            Box::pin(async move {
                let views = &writer.views;
                let seq = views.revision() + 1;
                match Record::encode(
                    seq,
                    Some(thread),
                    super::broadcast::Payload::Thread(viz_protocol::ThreadChange::Notice(notice)),
                ) {
                    Ok(record) => {
                        views.commit(seq);
                        drop(broadcast.updates.send(Change::Committed(Batch {
                            records: Arc::from([record]),
                            work: Arc::from([]),
                        })));
                    }
                    Err(error) => {
                        tracing::warn!(%thread, %error, "encoding live ACP notice");
                    }
                }
            })
        });
        if self.writer.send(WriterMessage::Job(job)).is_err() {
            tracing::debug!(%thread, "the writer stopped before publishing a live notice");
        }
    }

    /// Releases one app's watch on `thread`.
    pub(super) fn close_watch(&self, thread: viz_protocol::ThreadId) {
        let job: Job = Box::new(move |writer, _broadcast| {
            Box::pin(async move {
                if !writer.views.close_watch(thread) {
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

/// Reads the environment's id, minting it on the database's first open.
async fn ensure_environment(
    writer: &mut SqliteConnection,
    path: &Path,
) -> Result<EnvironmentId, DatabaseError> {
    let opening = |source| DatabaseError::Open {
        path: path.to_owned(),
        source,
    };
    if let Some(id) = sqlx::query_scalar!("SELECT id FROM environment")
        .fetch_optional(&mut *writer)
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
    .execute(&mut *writer)
    .await
    .map_err(opening)?;
    Ok(environment_id)
}

/// Installs the writer's preupdate hook, which copies the keys of every row a
/// write touches, and returns where they arrive.
async fn capture(writer: &mut SqliteConnection, path: &Path) -> Result<Captured, DatabaseError> {
    let capture = Capture::resolve(writer)
        .await
        .map_err(|problem| DatabaseError::Capture {
            path: path.to_owned(),
            problem,
        })?;
    let (captured, rows) = std::sync::mpsc::channel();
    writer
        .lock_handle()
        .await
        .map_err(|source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        })?
        .set_preupdate_hook(move |row| {
            let touched = capture.touched(&row);
            if !matches!(&touched, Ok(keys) if keys.is_empty()) {
                drop(captured.send(touched));
            }
        });
    Ok(rows)
}

#[expect(
    clippy::future_not_send,
    reason = "the writer's transaction jobs are non-Send and run on its dedicated current-thread runtime"
)]
async fn run_writer(
    mut writer: Writer,
    mut inbox: mpsc::UnboundedReceiver<WriterMessage>,
    broadcast: Arc<Publication>,
) {
    while let Some(message) = inbox.recv().await {
        match message {
            WriterMessage::Job(job) => {
                let outcome = AssertUnwindSafe(job(&mut writer, &broadcast)).catch_unwind();
                if let Err(payload) = outcome.await {
                    tracing::error!(
                        panic = panic_message(payload.as_ref()),
                        "a database writer job panicked"
                    );
                }
            }
            WriterMessage::Close(reply) => {
                if let Err(error) = sqlx::query("PRAGMA optimize")
                    .execute(&mut writer.connection)
                    .await
                {
                    tracing::debug!(%error, "PRAGMA optimize failed on database shutdown");
                }
                drop(writer);
                if reply.send(()).is_err() {
                    tracing::debug!("shutdown caller stopped waiting");
                }
                return;
            }
        }
    }
}

struct Committed<T> {
    value: T,
    changes: Vec<Record>,
    work: BTreeSet<Work>,
    presence: HashMap<viz_protocol::ThreadId, Option<Arc<ThreadPresence>>>,
    checkouts: Arc<Checkouts>,
    peers: Arc<HashSet<String>>,
    paths_changed: bool,
    hooks: Vec<Hook>,
}

impl<T> Committed<T> {
    fn dispatch(self, broadcast: &Publication, views: &mut Views) -> viz_protocol::Revisioned<T> {
        if !Arc::ptr_eq(&self.checkouts, &broadcast.checkouts.borrow()) {
            broadcast.checkouts.send_replace(self.checkouts);
        }
        if !Arc::ptr_eq(&self.peers, &broadcast.peers.borrow()) {
            broadcast.peers.send_replace(self.peers);
        }
        if let Some(last) = self.changes.last() {
            views.commit(last.seq);
        }
        views.apply_presence(self.presence);
        // A work-only commit still reaches the owners its work names.
        if !self.changes.is_empty() || !self.work.is_empty() {
            drop(broadcast.updates.send(Change::Committed(Batch {
                records: self.changes.into(),
                work: self.work.into_iter().collect(),
            })));
        }
        if self.paths_changed {
            broadcast.checkout_paths.notify_one();
        }
        for hook in self.hooks {
            Self::dispatch_hook(|| hook(views));
        }
        viz_protocol::Revisioned {
            rev: views.revision(),
            value: self.value,
        }
    }

    fn dispatch_hook(hook: impl FnOnce()) {
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(hook)) {
            tracing::error!(
                panic = panic_message(payload.as_ref()),
                "post-commit hook panicked"
            );
        }
    }
}

async fn transact<T, F>(
    writer: &mut Writer,
    broadcast: &Publication,
    write: F,
) -> Result<Committed<T>, Error>
where
    T: Send,
    F: for<'a, 'b> AsyncFnOnce(&'a mut Tx<'b>) -> Result<T, Error> + Send + 'static,
{
    // What an earlier write captured before it rolled back is not a change.
    writer.rows.try_iter().for_each(drop);
    #[expect(
        clippy::disallowed_methods,
        reason = "the writer's one top-level transaction; capture cannot roll back with a savepoint"
    )]
    let mut transaction = writer.connection.begin_with("BEGIN IMMEDIATE").await?;
    let mut tx = Tx {
        connection: &mut transaction,
        after: Vec::new(),
        work: BTreeSet::new(),
        keys: BTreeSet::new(),
        live_change: None,
        staged_presence: HashMap::new(),
        checkouts: Arc::clone(&broadcast.checkouts.borrow()),
        peers: Arc::clone(&broadcast.peers.borrow()),
        views: &mut writer.views,
    };
    let value = write(&mut tx).await?;
    let mut touched = BTreeSet::new();
    for rows in writer.rows.try_iter() {
        touched.extend(rows?);
    }
    let mut keys = std::mem::take(&mut tx.keys);
    let mut work = std::mem::take(&mut tx.work);
    Touched::resolve(&mut tx, touched, &mut keys, &mut work).await?;
    let paths_changed = keys.contains(&Key::CheckoutPaths) && tx.reconcile_membership().await?;
    let mut changes = broadcast.records(&mut tx, keys).await?;
    if let Some(mut live) = tx.live_change {
        live.seq = changes
            .last()
            .map_or_else(|| tx.views.revision(), |record| record.seq)
            + 1;
        changes.push(live);
    }
    let checkouts = tx.checkouts;
    let peers = tx.peers;
    let presence = std::mem::take(&mut tx.staged_presence);
    let hooks = tx.after;
    transaction.commit().await?;
    Ok(Committed {
        value,
        changes,
        work,
        presence,
        checkouts,
        peers,
        paths_changed,
        hooks,
    })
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
             (id, title, user_title, harness, cwd, updated_at) \
             VALUES (?, 'schema test', 0, 'echo', '/tmp', 0)",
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
        let prompt_json = r#"{"text":"schema test","refs":[]}"#;
        if status == "running" {
            let segment: Vec<u8> = sqlx::query_scalar(
                "SELECT id FROM segments WHERE thread = ?1 AND closed_at IS NULL",
            )
            .bind([1_u8; 16].to_vec())
            .fetch_one(pool)
            .await?;
            sqlx::query(
                "INSERT INTO runs \
                 (id, thread, kind, status, prompt_json, end_entry, error, prompt_entry,
                  segment, delivery) \
                 VALUES (?, ?, 'prompt', 'running', ?, NULL, NULL,
                         X'05050505050505050505050505050505', ?,
                         '{\"message\":{\"turn\":\"ent_1\",\"blocks\":[],\"prompt\":{}}}')",
            )
            .bind([id; 16].to_vec())
            .bind([1_u8; 16].to_vec())
            .bind(prompt_json)
            .bind(segment)
            .execute(pool)
            .await
            .map(|_| ())
        } else {
            sqlx::query(
                "INSERT INTO runs \
                 (id, thread, kind, status, prompt_json, end_entry, error) \
                 VALUES (?, ?, 'prompt', ?, ?, ?, ?)",
            )
            .bind([id; 16].to_vec())
            .bind([1_u8; 16].to_vec())
            .bind(status)
            .bind(prompt_json)
            .bind(end_entry)
            .bind(error)
            .execute(pool)
            .await
            .map(|_| ())
        }
    }

    #[tokio::test]
    async fn a_terminal_run_keeps_its_status() {
        let pool = migrated().await;
        insert_run(&pool, 2, "completed", Some([9_u8; 16].to_vec()), None)
            .await
            .expect("insert a completed run");

        for status in ["queued", "running", "cancelled", "interrupted"] {
            let error = sqlx::query("UPDATE runs SET status = ?, end_entry = NULL WHERE id = ?")
                .bind(status)
                .bind([2_u8; 16].to_vec())
                .execute(&pool)
                .await
                .expect_err("a terminal run cannot change its status");
            assert!(
                error.to_string().contains("terminal"),
                "unexpected error for {status}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_names_a_run_of_its_own_thread() {
        let pool = migrated().await;
        insert_run(&pool, 7, "running", None, None)
            .await
            .expect("insert a run");
        sqlx::query(
            "INSERT INTO threads \
             (id, title, user_title, harness, cwd, updated_at) \
             VALUES (?, 'other', 0, 'echo', '/tmp', 0)",
        )
        .bind([8_u8; 16].to_vec())
        .execute(&pool)
        .await
        .expect("insert another thread");
        let error = sqlx::query(
            "INSERT INTO run_requests \
             (id, thread, run, created_at, body_json, state_kind) \
             VALUES (?, ?, ?, 0, ?, 'pending')",
        )
        .bind([9_u8; 16].to_vec())
        .bind([8_u8; 16].to_vec())
        .bind([7_u8; 16].to_vec())
        .bind(r#"{"question":{"message":"schema test","fields":[]}}"#)
        .execute(&pool)
        .await
        .expect_err("a request in another thread's run is rejected");
        assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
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
