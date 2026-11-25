//! Establish the workspace schema and apply pending Toasty migrations.

use std::path::Path;

use anyhow::{bail, ensure};
use toasty::{
    Db,
    migration::{MigrationFile, MigrationSet},
    stmt::Value,
};
use toasty_driver_sqlite::{Sqlite, Synchronous};

use super::{BUSY_TIMEOUT, READ_POOL_SIZE};
use crate::workspace::drafts::StoredDraft;

/// The last schema version tracked by SQLite's user version.
const BASELINE_VERSION: u64 = 19;
const MIGRATIONS: MigrationSet = MigrationSet::new(&[MigrationFile::new(
    BASELINE_VERSION,
    "0019_baseline",
    include_str!("../../../migrations/0019_baseline.sql"),
)]);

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
    check_baseline(&mut db).await?;
    MIGRATIONS.apply(&db).await?;
    toasty::sql::query("PRAGMA journal_mode = WAL")
        .exec(&mut db)
        .await?;
    Ok(db)
}

/// Fresh databases and the two versions with the current layout can use the
/// baseline. Older versions require a release with the historical upgrades.
async fn check_baseline(db: &mut Db) -> anyhow::Result<()> {
    let rows = toasty::sql::query(
        "SELECT user_version, EXISTS(
            SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'
            AND name <> '__toasty_migrations'
        ) FROM pragma_user_version",
    )
    .exec(db)
    .await?;
    let [Value::Record(metadata)] = rows.as_slice() else {
        bail!("could not read workspace schema metadata");
    };
    let [Value::I64(version), Value::I64(populated)] = metadata.as_slice() else {
        bail!("invalid workspace schema metadata");
    };
    let version = u64::try_from(*version)?;
    ensure!(
        version <= BASELINE_VERSION,
        "workspace schema version {version} is newer than this build supports"
    );
    ensure!(
        (version == 0 && *populated == 0) || (18..=BASELINE_VERSION).contains(&version),
        "workspace schema version {version} requires an upgrade with an earlier build of viz"
    );
    Ok(())
}
