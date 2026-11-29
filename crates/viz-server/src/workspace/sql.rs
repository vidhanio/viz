//! Workspace database access through Toasty on a dedicated SQLite runtime.
//!
//! Toasty's connection pool spawns each connection's worker (`ConnectionTask`)
//! with `tokio::spawn` inside `deadpool`'s `Manager::create`, and
//! `toasty-driver-sqlite` executes synchronous `rusqlite` calls directly inside
//! those tasks. Running Toasty against the RPC/ACP Tokio runtime would block
//! RPC and ACP worker threads on SQLite disk I/O and lock waits.
//!
//! To keep SQLite I/O completely off the RPC/ACP runtime without an extra
//! per-statement `spawn_blocking` hop or driver wrapper, [`Database`] owns a
//! dedicated multi-threaded Tokio runtime (`READ_POOL_SIZE + 1` threads named
//! `viz-sqlite`) and two separate [`toasty::Db`] pools:
//!
//! - a single-connection read-write pool (`max_pool_size = 1`) owned
//!   exclusively by a bounded, serialized writer task running on the SQLite
//!   runtime;
//! - a `query_only = ON` WAL reader pool (`max_pool_size = READ_POOL_SIZE`)
//!   dispatched onto the SQLite runtime so lazy connection creation and every
//!   `ConnectionTask` always land on SQLite threads and readers can never
//!   starve the writer pool.
//!
//! Every write transaction commits on `Ok` and awaits an explicit rollback on
//! `Err` before returning its connection, preventing Toasty's fire-and-forget
//! `Drop` rollback from racing the next transaction.

mod migrations;

pub(super) const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

use std::{any::Any, future::Future, panic::AssertUnwindSafe, path::PathBuf, time::Duration};

use anyhow::Context as _;
use futures_util::{FutureExt as _, future::BoxFuture};
use parking_lot::Mutex;
use tokio::{
    runtime::Handle,
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    task::JoinHandle,
};

use crate::error::Error;

const READ_POOL_SIZE: usize = 4;
const WRITE_QUEUE_CAPACITY: usize = 64;

type WriteJob = Box<dyn FnOnce(toasty::Db) -> BoxFuture<'static, ()> + Send>;

fn abort_writer(payload: &(dyn Any + Send)) -> ! {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    tracing::error!(
        panic = %message,
        "workspace writer panicked; aborting to recover SQLite state"
    );
    std::process::abort()
}

/// Cancelling startup can drop the runtime inside an async caller.
struct SqliteRuntime(Option<tokio::runtime::Runtime>);

impl Drop for SqliteRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Concurrent WAL snapshots and a serialized write queue hosted on a dedicated
/// SQLite Tokio runtime.
#[derive(Debug)]
pub(crate) struct Database {
    writer: Mutex<Option<mpsc::Sender<WriteJob>>>,
    writer_task: AsyncMutex<Option<JoinHandle<()>>>,
    readers_db: Mutex<Option<toasty::Db>>,
    sqlite_handle: Handle,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl Drop for Database {
    fn drop(&mut self) {
        self.writer.lock().take();
        self.readers_db.lock().take();
        let runtime = self.runtime.lock().take();
        if let Some(runtime) = runtime {
            runtime.shutdown_background();
        }
    }
}

impl Database {
    pub(super) async fn open(path: PathBuf) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(READ_POOL_SIZE + 1)
            .thread_name("viz-sqlite")
            .enable_time()
            .build()
            .context("starting SQLite runtime")?;
        let sqlite_handle = runtime.handle().clone();
        let mut runtime = SqliteRuntime(Some(runtime));
        let (writer_db, readers_db) = sqlite_handle
            .spawn(async move { migrations::open(&path).await })
            .await
            .context("SQLite initialization task failed")??;
        let (writer_tx, mut inbox) = mpsc::channel::<WriteJob>(WRITE_QUEUE_CAPACITY);
        let writer_task = sqlite_handle.spawn(async move {
            while let Some(job) = inbox.recv().await {
                if let Err(payload) = AssertUnwindSafe(async { job(writer_db.clone()).await })
                    .catch_unwind()
                    .await
                {
                    abort_writer(&*payload);
                }
            }
        });
        Ok(Self {
            writer: Mutex::new(Some(writer_tx)),
            writer_task: AsyncMutex::new(Some(writer_task)),
            readers_db: Mutex::new(Some(readers_db)),
            sqlite_handle,
            runtime: Mutex::new(runtime.0.take()),
        })
    }

    /// Drains queued writes, joins the writer loop, and shuts down the
    /// dedicated SQLite runtime cleanly.
    pub(crate) async fn shutdown(&self) {
        self.writer.lock().take();
        let writer = self.writer_task.lock().await.take();
        if let Some(handle) = writer
            && let Err(error) = handle.await
            && error.is_panic()
        {
            abort_writer(&*error.into_panic());
        }
        self.readers_db.lock().take();
        let runtime = self.runtime.lock().take();
        if let Some(runtime) = runtime {
            let _ = tokio::task::spawn_blocking(move || {
                runtime.shutdown_timeout(Duration::from_secs(5));
            })
            .await;
        }
    }

    /// Runs typed reads on the dedicated SQLite runtime's `query_only` reader
    /// pool.
    pub(crate) async fn orm_read<T: Send + 'static>(
        &self,
        operation: impl for<'a> FnOnce(&'a mut toasty::Db) -> BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        let mut db = self.readers_db.lock().clone().ok_or(Error::WriterStopped)?;
        match self
            .sqlite_handle
            .spawn(async move { operation(&mut db).await })
            .await
        {
            Ok(result) => result,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(Error::WriterStopped),
        }
    }

    /// Reads related values from the same committed SQLite snapshot, rolling
    /// back explicitly on `Err` before returning the connection to the pool.
    pub(crate) async fn orm_snapshot<T: Send + 'static>(
        &self,
        operation: impl for<'a, 'db> FnOnce(
            &'a mut toasty::Transaction<'db>,
        ) -> BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        self.orm_read(move |db| {
            Box::pin(async move {
                {
                    let mut tx = db.transaction().await?;
                    match operation(&mut tx).await {
                        Ok(value) => {
                            tx.commit().await?;
                            Ok(value)
                        }
                        Err(error) => {
                            if let Err(rollback) = tx.rollback().await {
                                tracing::error!(%rollback, "rolling back workspace read snapshot");
                            }
                            Err(error)
                        }
                    }
                }
            })
        })
        .await
    }

    /// Runs a typed write to completion on the serialized writer task once
    /// accepted into the bounded queue.
    pub(crate) async fn orm_write<T, F>(
        &self,
        operation: impl FnOnce(toasty::Db) -> F + Send + 'static,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        let sender = self.writer.lock().clone().ok_or(Error::WriterStopped)?;
        let (reply, result) = oneshot::channel();
        sender
            .send(Box::new(move |db| {
                Box::pin(async move {
                    let work: BoxFuture<'static, Result<T, Error>> = Box::pin(operation(db));
                    let _ = reply.send(super::notifications::capture_revision(work).await);
                })
            }))
            .await
            .map_err(|_| Error::WriterStopped)?;
        let (result, revision) = result.await.map_err(|_| Error::WriterStopped)?;
        if let Some(revision) = revision {
            super::notifications::record_revision(revision);
        }
        result
    }

    /// Runs a typed mutation on the serialized write path, committing on
    /// `Ok` and awaiting rollback on `Err`.
    pub(crate) async fn orm_write_tx<T: Send + 'static>(
        &self,
        operation: impl for<'a, 'db> FnOnce(
            &'a mut toasty::Transaction<'db>,
        ) -> BoxFuture<'a, Result<T, Error>>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        self.orm_write(async move |mut db| {
            orm_transaction(&mut db, async |tx| operation(tx).await).await
        })
        .await
    }
}

/// Executes `operation` in a write transaction, committing on `Ok` and
/// awaiting an explicit rollback on `Err` so the SQLite write lock is released
/// before the connection returns to the pool. The writer queue serializes
/// reads and writes even before a deferred transaction takes the write lock.
pub(crate) async fn orm_transaction<T>(
    db: &mut toasty::Db,
    operation: impl AsyncFnOnce(&mut toasty::Transaction<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut tx = db.transaction().await?;
    match operation(&mut tx).await {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            if let Err(rollback) = tx.rollback().await {
                tracing::error!(%rollback, "rolling back workspace write transaction");
            }
            Err(error)
        }
    }
}
