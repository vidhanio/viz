//! Establish the workspace schema and apply pending Toasty migrations.

use std::path::Path;

use toasty::Db;
use toasty_driver_sqlite::{Sqlite, Synchronous};

use super::{BUSY_TIMEOUT, READ_POOL_SIZE};
use crate::{
    tasks::store::{StoppedTaskRun, StoredFollowUp, StoredTask, StoredWake},
    workspace::{
        admission::{StoredTaskReceipt, StoredTaskRetraction},
        attachments::{StoredBlob, StoredThreadAttachment},
        drafts::StoredDraft,
        fork::StoredFork,
        harnesses::StoredHarnessStatus,
        reconcile::{StoredBlobRelease, StoredWorktreeRelease},
        runs::StoredRun,
        sessions::StoredCatalog,
        store::{
            SearchEntry, StoredEntry, StoredProject, StoredProjectAccess, StoredRequest,
            StoredThread,
        },
        thread::StoredLaunch,
    },
};

fn models() -> toasty::ModelSet {
    toasty::models!(
        StoredDraft,
        StoredProject,
        StoredThread,
        StoredRun,
        StoredBlob,
        StoredThreadAttachment,
        StoredTask,
        StoppedTaskRun,
        StoredEntry,
        StoredFollowUp,
        StoredRequest,
        StoredProjectAccess,
        StoredHarnessStatus,
        StoredCatalog,
        StoredTaskReceipt,
        StoredTaskRetraction,
        StoredLaunch,
        StoredFork,
        StoredWorktreeRelease,
        StoredWake,
        StoredBlobRelease,
        SearchEntry
    )
}

fn sqlite_driver(path: &Path, read_only: bool) -> Sqlite {
    let driver = Sqlite::open(path)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .synchronous(Synchronous::Normal);
    if read_only {
        driver.pragma("query_only", "ON")
    } else {
        driver
    }
}

/// Opens separate writer (`max_pool_size = 1`) and `query_only` reader
/// (`max_pool_size = READ_POOL_SIZE`) Toasty databases on the caller's
/// dedicated SQLite Tokio runtime and applies pending migrations.
pub(super) async fn open(path: &Path) -> anyhow::Result<(Db, Db)> {
    let mut writer = Db::builder()
        .models(models())
        .max_pool_size(1)
        .pool_health_check_interval(None)
        .build(sqlite_driver(path, false))
        .await?;
    toasty::embed_migrations!("toasty").apply(&writer).await?;
    toasty::sql::query("PRAGMA journal_mode = WAL")
        .exec(&mut writer)
        .await?;
    let readers = Db::builder()
        .models(models())
        .max_pool_size(READ_POOL_SIZE)
        .pool_health_check_interval(None)
        .build(sqlite_driver(path, true))
        .await?;
    Ok((writer, readers))
}
