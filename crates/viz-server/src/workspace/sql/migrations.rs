//! Establish the workspace schema and apply pending Toasty migrations.

use std::{path::Path, sync::Arc};

use toasty::{
    Db,
    migration::{MigrationFile, MigrationSet},
};
use toasty_driver_sqlite::{Sqlite, Synchronous};

use super::{BUSY_TIMEOUT, READ_POOL_SIZE, open_connection};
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

const MIGRATIONS: MigrationSet = MigrationSet::new(&[
    MigrationFile::new(
        19,
        "0019_baseline",
        include_str!("../../../migrations/0019_baseline.sql"),
    ),
    MigrationFile::new(
        20,
        "0020_entry_metadata",
        include_str!("../../../migrations/0020_entry_metadata.sql"),
    ),
    MigrationFile::new(
        21,
        "0021_entry_payloads",
        include_str!("../../../migrations/0021_entry_payloads.sql"),
    ),
    MigrationFile::new(
        22,
        "0022_drop_entries_inline_large",
        include_str!("../../../migrations/0022_drop_entries_inline_large.sql"),
    ),
    MigrationFile::new(
        23,
        "0023_drop_run_origin",
        include_str!("../../../migrations/0023_drop_run_origin.sql"),
    ),
]);

const REMOVE_INTEGRATIONS: MigrationSet = MigrationSet::new(&[MigrationFile::new(
    24,
    "0024_remove_integrations",
    include_str!("../../../migrations/0024_remove_integrations.sql"),
)]);

const TASK_SEQUENCE: MigrationSet = MigrationSet::new(&[MigrationFile::new(
    25,
    "0025_task_sequence",
    include_str!("../../../migrations/0025_task_sequence.sql"),
)]);

pub(super) async fn open(path: &Path) -> anyhow::Result<Db> {
    let driver = Sqlite::open(path)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .synchronous(Synchronous::Normal);
    let mut db = Db::builder()
        .models(toasty::models!(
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
        ))
        .max_pool_size(READ_POOL_SIZE)
        .build(driver)
        .await?;
    MIGRATIONS.apply(&db).await?;
    if !toasty::sql::query(
        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'thread_pulls'",
    )
    .exec(&mut db)
    .await?
    .is_empty()
    {
        let schema = Arc::clone(db.schema());
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_connection(path, schema, false)?;
            crate::workspace::store::migrate_prompt_links(&mut conn)?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
    }
    REMOVE_INTEGRATIONS.apply(&db).await?;
    TASK_SEQUENCE.apply(&db).await?;
    toasty::sql::query("PRAGMA journal_mode = WAL")
        .exec(&mut db)
        .await?;
    Ok(db)
}
