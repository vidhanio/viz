//! Establish the workspace schema and apply pending Toasty migrations.

use std::path::Path;

use toasty::{
    Db,
    migration::{MigrationFile, MigrationSet},
};
use toasty_driver_sqlite::{Sqlite, Synchronous};

use super::{BUSY_TIMEOUT, READ_POOL_SIZE};
use crate::workspace::drafts::StoredDraft;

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

pub(super) async fn open(path: &Path) -> anyhow::Result<Db> {
    let driver = Sqlite::open(path)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .synchronous(Synchronous::Normal);
    let mut db = Db::builder()
        .models(toasty::models!(StoredDraft))
        .max_pool_size(READ_POOL_SIZE)
        .build(driver)
        .await?;
    MIGRATIONS.apply(&db).await?;
    toasty::sql::query("PRAGMA journal_mode = WAL")
        .exec(&mut db)
        .await?;
    Ok(db)
}
