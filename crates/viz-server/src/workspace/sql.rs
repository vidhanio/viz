//! Workspace database access through the Toasty SQLite driver.
//!
//! One bounded queue serializes writes and their post-commit side effects.
//! A bounded pool serves independent read snapshots on blocking threads.
//! Raw SQL covers SQLite-specific operations such as FTS and recursive CTEs
//! while normal typed operations can use the same database's Toasty models.

mod migrations;

pub(super) const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

use std::{
    cell::RefCell,
    future::Future,
    ops::Deref,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Context as _;
use futures_util::{FutureExt as _, future::BoxFuture};
use toasty_core::{
    Schema,
    driver::{
        ConnectContext, Connection, Driver, Rows,
        operation::{
            Operation, RawSql, RawSqlRet, Transaction as DriverTransaction, TransactionMode,
            TypedValue,
        },
    },
    schema::db::Type,
    stmt::Value as SqlValue,
};
use toasty_driver_sqlite::{Sqlite, Synchronous};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use uuid::Uuid;
use viz_protocol::{EntryId, HarnessRequestId, ProjectId, RunId, TaskId, ThreadId};

use crate::error::Error;

/// Runs the SQLite driver's synchronous I/O inline on its owning worker,
/// including for raw statements inside a multi-operation transaction.
#[derive(Debug)]
pub(crate) struct Conn {
    connection: RefCell<Box<dyn Connection>>,
    schema: Arc<Schema>,
    path: PathBuf,
}

impl Conn {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    fn run(&self, operation: Operation) -> Result<Rows, Error> {
        let mut connection = self.connection.borrow_mut();
        let result =
            tokio::runtime::Handle::current().block_on(connection.exec(&self.schema, operation))?;
        Ok(result.values)
    }

    fn raw<const N: usize>(
        &self,
        sql: &str,
        args: [Value; N],
        ret: RawSqlRet,
    ) -> Result<Rows, Error> {
        let params = args
            .into_iter()
            .map(Value::parameter)
            .collect::<Result<_, _>>()?;
        self.run(
            RawSql {
                sql: sql.to_owned(),
                params,
                ret,
            }
            .into(),
        )
    }
}

const READ_POOL_SIZE: usize = 4;
const WRITE_QUEUE_CAPACITY: usize = 64;

enum WriteJob {
    Driver(Box<dyn FnOnce(&mut Conn) + Send>),
    Model(BoxFuture<'static, ()>),
}

fn abort_writer(context: &str) -> ! {
    tracing::error!(%context, "workspace writer failed; aborting to recover SQLite state");
    std::process::abort()
}

#[derive(Debug)]
struct ReadPool {
    semaphore: Arc<Semaphore>,
    connections: Mutex<Vec<Conn>>,
}

struct PooledReader {
    pool: Arc<ReadPool>,
    conn: Option<Conn>,
    _permit: OwnedSemaphorePermit,
}

impl PooledReader {
    const fn conn_mut(&mut self) -> &mut Conn {
        self.conn
            .as_mut()
            .expect("pooled SQLite reader present until drop")
    }
}

impl Drop for PooledReader {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut connections = self
                .pool
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            connections.push(conn);
        }
    }
}

/// Concurrent WAL snapshots and a serialized write queue.
#[derive(Debug)]
pub(crate) struct Database {
    writer: mpsc::Sender<WriteJob>,
    readers: Arc<ReadPool>,
    orm: toasty::Db,
}

impl Database {
    pub(super) async fn open(path: PathBuf) -> anyhow::Result<Self> {
        let orm = migrations::open(&path).await?;
        let (writer, mut inbox) = mpsc::channel::<WriteJob>(WRITE_QUEUE_CAPACITY);
        let writer_path = path.clone();
        let writer_schema = Arc::clone(orm.schema());
        let mut conn =
            tokio::task::spawn_blocking(move || open_connection(writer_path, writer_schema, false))
                .await??;
        tokio::spawn(async move {
            while let Some(job) = inbox.recv().await {
                match job {
                    WriteJob::Driver(job) => {
                        conn = tokio::task::spawn_blocking(move || {
                            job(&mut conn);
                            conn
                        })
                        .await
                        .unwrap_or_else(|error| abort_writer(&error.to_string()));
                    }
                    WriteJob::Model(job) => {
                        if AssertUnwindSafe(job).catch_unwind().await.is_err() {
                            abort_writer("typed write job panicked");
                        }
                    }
                }
            }
        });
        let read_schema = Arc::clone(orm.schema());
        let reader_conns = tokio::task::spawn_blocking(move || {
            (0..READ_POOL_SIZE)
                .map(|_| open_connection(path.clone(), Arc::clone(&read_schema), true))
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .await??;
        Ok(Self {
            writer,
            orm,
            readers: Arc::new(ReadPool {
                semaphore: Arc::new(Semaphore::new(READ_POOL_SIZE)),
                connections: Mutex::new(reader_conns),
            }),
        })
    }

    /// Runs typed reads through Toasty’s connection pool.
    pub(crate) async fn orm_read<T: Send + 'static>(
        &self,
        operation: impl AsyncFnOnce(&mut toasty::Db) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let mut db = self.orm.clone();
        operation(&mut db).await
    }

    /// Reads related values from the same committed SQLite snapshot.
    pub(crate) async fn orm_snapshot<T: Send + 'static>(
        &self,
        operation: impl AsyncFnOnce(&mut toasty::Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.orm_read(async move |db| {
            let mut tx = db.transaction().await?;
            let value = operation(&mut tx).await?;
            tx.commit().await?;
            Ok(value)
        })
        .await
    }

    /// Runs a typed write to completion once it is accepted into the queue.
    pub(crate) async fn orm_write<T, F>(
        &self,
        operation: impl FnOnce(toasty::Db) -> F + Send + 'static,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        let db = self.orm.clone();
        self.writer
            .send(WriteJob::Model(Box::pin(async move {
                let _ = reply.send(operation(db).await);
            })))
            .await
            .map_err(|_| Error::WriterStopped)?;
        result.await.map_err(|_| Error::WriterStopped)?
    }

    /// Runs a typed mutation in an immediate transaction on the serialized
    /// write path.
    pub(crate) async fn orm_write_tx<T: Send + 'static>(
        &self,
        operation: impl for<'a, 'db> FnOnce(
            &'a mut toasty::Transaction<'db>,
        ) -> BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        self.orm_write(async move |mut db| {
            let mut tx = orm_immediate(&mut db).await?;
            let value = operation(&mut tx).await?;
            tx.commit().await?;
            Ok(value)
        })
        .await
    }

    /// Executes a synchronous read-only query closure on the WAL reader pool.
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Conn) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let mut lease = PooledReader {
            pool: Arc::clone(&self.readers),
            _permit: Arc::clone(&self.readers.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| Error::WriterStopped)?,
            conn: Some(
                self.readers
                    .connections
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop()
                    .ok_or(Error::WriterStopped)?,
            ),
        };
        tokio::task::spawn_blocking(move || operation(lease.conn_mut()))
            .await
            .map_err(|_| Error::WriterStopped)?
    }

    /// Executes a synchronous multi-query read snapshot inside a `DEFERRED`
    /// read transaction on the WAL reader pool so every query sees the same
    /// committed state.
    pub(crate) async fn read_snapshot<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.read(move |conn| {
            let tx = Transaction::start(conn, TransactionMode::Deferred)?;
            operation(&tx)
        })
        .await
    }

    /// Executes a synchronous write closure on a Tokio blocking worker. Use
    /// this when a post-commit in-memory update must serialize
    /// before the next write begins.
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Conn) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (reply, result) = oneshot::channel();
        self.writer
            .send(WriteJob::Driver(Box::new(move |db| {
                let _ = reply.send(operation(db));
            })))
            .await
            .map_err(|_| Error::WriterStopped)?;
        result.await.map_err(|_| Error::WriterStopped)?
    }

    /// Executes a synchronous write closure inside an `IMMEDIATE` transaction
    /// in the write queue, committing on `Ok` and rolling
    /// back automatically on `Err`.
    pub(crate) async fn write_tx<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.write(move |conn| {
            let tx = immediate(conn)?;
            let value = operation(&tx)?;
            tx.commit()?;
            Ok(value)
        })
        .await
    }
}

pub(crate) async fn orm_immediate(db: &mut toasty::Db) -> Result<toasty::Transaction<'_>, Error> {
    Ok(db
        .transaction_builder()
        .mode(TransactionMode::Immediate)
        .begin()
        .await?)
}

/// Opens a driver connection whose operations run on the workspace's workers.
fn open_connection(path: PathBuf, schema: Arc<Schema>, read_only: bool) -> anyhow::Result<Conn> {
    let mut driver = Sqlite::open(&path)
        .busy_timeout(BUSY_TIMEOUT)
        .foreign_keys(true)
        .synchronous(Synchronous::Normal);
    if read_only {
        driver = driver.pragma("query_only", "ON");
    }
    let connection = tokio::runtime::Handle::current()
        .block_on(driver.connect(&ConnectContext::default()))
        .with_context(|| format!("opening {}", path.display()))?;
    Ok(Conn {
        connection: RefCell::new(connection),
        schema,
        path,
    })
}

/// Transaction guard for workspace operations running on the worker.
pub(crate) struct Transaction<'a> {
    conn: &'a mut Conn,
    committed: bool,
}

impl<'a> Transaction<'a> {
    fn start(conn: &'a mut Conn, mode: TransactionMode) -> Result<Self, Error> {
        conn.run(
            DriverTransaction::Start {
                isolation: None,
                read_only: false,
                mode,
            }
            .into(),
        )?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    pub(crate) fn commit(mut self) -> Result<(), Error> {
        self.conn.run(DriverTransaction::Commit.into())?;
        self.committed = true;
        Ok(())
    }
}

impl Deref for Transaction<'_> {
    type Target = Conn;

    fn deref(&self) -> &Conn {
        self.conn
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = self.conn.run(DriverTransaction::Rollback.into())
        {
            tracing::error!(%error, "rolling back workspace transaction");
        }
    }
}

pub(crate) fn immediate(conn: &mut Conn) -> Result<Transaction<'_>, Error> {
    Transaction::start(conn, TransactionMode::Immediate)
}

#[derive(Debug)]
pub(crate) enum Value {
    Sql(SqlValue),
    Unsigned(u64),
}

impl Value {
    fn parameter(self) -> Result<TypedValue, Error> {
        let value = match self {
            Self::Sql(value) => value,
            Self::Unsigned(value) => SqlValue::I64(
                i64::try_from(value).map_err(|error| Error::invalid(error.to_string()))?,
            ),
        };
        let ty = match value {
            SqlValue::Null | SqlValue::String(_) => Type::Text,
            SqlValue::I64(_) => Type::Integer(8),
            SqlValue::Bytes(_) => Type::Blob,
            _ => return Err(Error::corrupt("unsupported workspace SQL parameter type")),
        };
        Ok(TypedValue { value, ty })
    }
}

macro_rules! sql_values {
    ($($type:ty => $variant:ident, $convert:expr;)*) => {
        $(impl From<$type> for Value {
            fn from(value: $type) -> Self {
                Self::Sql(SqlValue::$variant(($convert)(value)))
            }
        })*
    };
}

sql_values! {
    bool => I64, i64::from;
    i64 => I64, std::convert::identity;
    String => String, std::convert::identity;
    &str => String, str::to_owned;
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::Unsigned(value)
    }
}

/// Managed identifiers stored as their UUID's 16 big-endian bytes, which
/// SQLite compares bytewise, so v7 UUID columns sort by creation. Only the
/// wire form carries the type prefix.
pub(crate) trait Id: Copy {
    fn from_uuid(uuid: Uuid) -> Self;
    fn uuid(self) -> Uuid;
}

/// A JSON array of ids as hex text, in order, for statements that iterate it
/// with `json_each` and compare `unhex(value)` against id columns.
pub(crate) fn id_array<'a, T: Id + 'a>(ids: impl IntoIterator<Item = &'a T>) -> Value {
    let hex: Vec<String> = ids
        .into_iter()
        .map(|id| id.uuid().simple().to_string())
        .collect();
    Value::Sql(SqlValue::String(
        serde_json::to_string(&hex).expect("hex strings serialize"),
    ))
}

macro_rules! sql_ids {
    ($($id:ident),+) => {$(
        impl Id for $id {
            fn from_uuid(uuid: Uuid) -> Self {
                Self::from_uuid(uuid)
            }

            fn uuid(self) -> Uuid {
                self.as_uuid()
            }
        }

        impl From<$id> for Value {
            fn from(id: $id) -> Self {
                Self::Sql(SqlValue::Bytes(id.as_uuid().as_bytes().to_vec()))
            }
        }

        impl From<&$id> for Value {
            fn from(id: &$id) -> Self {
                (*id).into()
            }
        }
    )+};
}

sql_ids!(
    ThreadId,
    RunId,
    EntryId,
    HarnessRequestId,
    TaskId,
    ProjectId
);

impl Value {
    /// A wake's `task_wakes.sequence` key: the empty blob for a task's result,
    /// which sorts before every continuation run's id.
    pub(crate) fn wake_sequence(run: Option<RunId>) -> Self {
        run.map_or_else(|| Self::Sql(SqlValue::Bytes(Vec::new())), Into::into)
    }
}

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        Self::Unsigned(value as u64)
    }
}

impl<T: Into<Self>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Sql(SqlValue::Null), Into::into)
    }
}

pub(crate) fn exec<const N: usize>(
    db: &Conn,
    statement: &str,
    args: [Value; N],
) -> Result<usize, Error> {
    let Rows::Count(count) = db.raw(statement, args, RawSqlRet::None)? else {
        return Err(Error::corrupt("workspace statement returned rows"));
    };
    usize::try_from(count).map_err(Error::corrupt)
}

pub(crate) fn rows<const N: usize>(
    db: &Conn,
    query: &str,
    args: [Value; N],
) -> Result<std::vec::IntoIter<Row>, Error> {
    let Rows::Stream(stream) = db.raw(query, args, RawSqlRet::Infer)? else {
        return Err(Error::corrupt("workspace query did not return rows"));
    };
    let values = tokio::runtime::Handle::current().block_on(stream.collect())?;
    values
        .into_iter()
        .map(|value| match value {
            SqlValue::Record(row) => Ok(Row(row.fields)),
            _ => Err(Error::corrupt("workspace query returned an invalid row")),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_iter)
}

pub(crate) fn row<const N: usize>(
    db: &Conn,
    query: &str,
    args: [Value; N],
) -> Result<Option<Row>, Error> {
    Ok(rows(db, query, args)?.next())
}

#[derive(Debug)]
pub(crate) struct Row(Vec<SqlValue>);

impl Row {
    fn take(&mut self, col: usize) -> SqlValue {
        std::mem::replace(&mut self.0[col], SqlValue::Null)
    }

    pub(crate) fn str(&mut self, col: usize) -> Result<String, Error> {
        self.opt_str(col)?.ok_or_else(|| invalid_column(col))
    }

    pub(crate) fn opt_str(&mut self, col: usize) -> Result<Option<String>, Error> {
        match self.take(col) {
            SqlValue::String(value) => Ok(Some(value)),
            SqlValue::Null => Ok(None),
            _ => Err(invalid_column(col)),
        }
    }

    pub(crate) fn i64(&self, col: usize) -> Result<i64, Error> {
        self.opt_i64(col)?.ok_or_else(|| invalid_column(col))
    }

    pub(crate) fn opt_i64(&self, col: usize) -> Result<Option<i64>, Error> {
        match self.0[col] {
            SqlValue::I64(value) => Ok(Some(value)),
            SqlValue::Null => Ok(None),
            _ => Err(invalid_column(col)),
        }
    }

    pub(crate) fn u64(&self, col: usize) -> Result<u64, Error> {
        self.opt_u64(col)?.ok_or_else(|| invalid_column(col))
    }

    pub(crate) fn opt_u64(&self, col: usize) -> Result<Option<u64>, Error> {
        match self.0[col] {
            SqlValue::I64(value) => u64::try_from(value)
                .map(Some)
                .map_err(|_| invalid_column(col)),
            SqlValue::Null => Ok(None),
            _ => Err(invalid_column(col)),
        }
    }

    pub(crate) fn id<T: Id>(&self, col: usize) -> Result<T, Error> {
        self.opt_id(col)?.ok_or_else(|| invalid_column(col))
    }

    pub(crate) fn opt_id<T: Id>(&self, col: usize) -> Result<Option<T>, Error> {
        match &self.0[col] {
            SqlValue::Bytes(bytes) => Uuid::from_slice(bytes)
                .map(|uuid| Some(T::from_uuid(uuid)))
                .map_err(|_| invalid_column(col)),
            SqlValue::Null => Ok(None),
            _ => Err(invalid_column(col)),
        }
    }

    pub(crate) fn flag(&self, col: usize) -> Result<bool, Error> {
        Ok(self.i64(col)? != 0)
    }
}

fn invalid_column(col: usize) -> Error {
    Error::corrupt(format_args!("unexpected SQLite value in column {col}"))
}
