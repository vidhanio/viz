//! Durable SQLite storage for the viz server.
//!
//! One `sqlx` pool over one WAL SQLite database. Statements are checked at
//! compile time against the migrations; offline query metadata lives in the
//! committed `.sqlx/` directory (rebuild with `just db-prepare`).

use std::{
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use viz_protocol::{ThreadId, ThreadStatus, TurnId};

mod attachments;
mod children;
mod entries;
mod search;
mod text;
mod threads;
mod timers;
mod turns;

pub use self::{
    attachments::StoredAttachment,
    children::ChildLink,
    threads::{CreateKind, NewThread, StoredThread, ThreadCreate, ThreadCreated, ThreadPatch},
    turns::{NewTurn, StartedTurn, TurnCompletion, TurnStart, TurnWait},
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTIONS: u32 = 4;

/// Maximum nonzero page size accepted by [`Store::read_entries`] and
/// [`Store::search`].
pub const MAX_PAGE_SIZE: u32 = 200;

/// Failure from a [`Store`] operation.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("opening SQLite database at {path}")]
    Open {
        /// Database path that failed to open.
        path: PathBuf,
        /// Underlying `sqlx` failure.
        #[source]
        source: sqlx::Error,
    },
    #[error("applying SQLite migrations")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(
        "state database at {path} does not match this viz's schema — a newer database schema may require a newer viz, so upgrade viz; a pre-migration backup is preserved next to the database when a migration ran ({directory})"
    )]
    SchemaMismatch {
        /// The incompatible database file.
        path: PathBuf,
        /// The state directory that contains it.
        directory: PathBuf,
    },
    #[error("SQLite query failed")]
    Database(#[from] sqlx::Error),
    #[error("invalid stored JSON")]
    Json(#[from] serde_json::Error),
    #[error("corrupt stored record: {0}")]
    Corrupt(String),
    #[error("no thread {0}")]
    NoThread(ThreadId),
    #[error("no turn {0}")]
    NoTurn(TurnId),
    #[error("invalid operation: {0}")]
    Invalid(String),
    #[error("conflict: {0}")]
    Conflict(String),
}

impl StoreError {
    fn schema_mismatch(path: &Path) -> Self {
        Self::SchemaMismatch {
            path: path.to_owned(),
            directory: path.parent().unwrap_or(path).to_owned(),
        }
    }

    const fn is_schema_mismatch(error: &sqlx::migrate::MigrateError) -> bool {
        matches!(
            error,
            sqlx::migrate::MigrateError::VersionMissing(_)
                | sqlx::migrate::MigrateError::VersionMismatch(_)
                | sqlx::migrate::MigrateError::VersionNotPresent(_)
                | sqlx::migrate::MigrateError::VersionTooOld(..)
                | sqlx::migrate::MigrateError::VersionTooNew(..)
        )
    }
}

/// A store wrapping one `sqlx` SQLite pool.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Opens the SQLite database at `path`, creating it when absent, and
    /// applies the schema migrations.
    /// # Errors
    /// Returns [`StoreError`] if the database cannot be opened or migrated.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        Self::migrate(path).await?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .max_connections(CONNECTIONS)
            .connect_with(options)
            .await
            .map_err(|source| StoreError::Open {
                path: path.to_owned(),
                source,
            })?;
        Ok(Self { pool })
    }

    /// Applies migrations on a dedicated single connection with foreign key
    /// enforcement disabled, before the runtime pool opens with enforcement
    /// enabled.
    async fn migrate(path: &Path) -> Result<(), StoreError> {
        let existing_nonempty = tokio::fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(false)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|source| StoreError::Open {
                path: path.to_owned(),
                source,
            })?;
        let result = Self::apply_migrations(path, &pool, existing_nonempty).await;
        pool.close().await;
        result
    }

    async fn apply_migrations(
        path: &Path,
        pool: &SqlitePool,
        existing_nonempty: bool,
    ) -> Result<(), StoreError> {
        if existing_nonempty {
            Self::backup_before_migration(path, pool).await?;
        }
        if let Err(error) = sqlx::migrate!("./migrations").run(pool).await {
            if StoreError::is_schema_mismatch(&error) {
                return Err(StoreError::schema_mismatch(path));
            }
            return Err(StoreError::Migrate(error));
        }
        // `PRAGMA foreign_key_check` must report no violations after migrating.
        let violations: i64 = sqlx::query_scalar!("SELECT COUNT(*) FROM pragma_foreign_key_check")
            .fetch_one(pool)
            .await?;
        if violations != 0 {
            return Err(StoreError::Corrupt(format!(
                "database at {} has {violations} foreign key violation(s) after migration",
                path.display()
            )));
        }
        Ok(())
    }

    async fn backup_before_migration(path: &Path, pool: &SqlitePool) -> Result<(), StoreError> {
        let migrator = sqlx::migrate!("./migrations");
        let applied: Vec<i64> =
            sqlx::query_scalar!("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(pool)
                .await
                .map_or_else(
                    |_| Vec::new(),
                    |versions| versions.into_iter().flatten().collect(),
                );
        let Some(version) = migrator
            .iter()
            .filter(|migration| !applied.contains(&migration.version))
            .map(|migration| migration.version)
            .max()
        else {
            return Ok(());
        };
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".pre-migrate-v{version}.bak"));
        let backup = PathBuf::from(name);
        if backup.exists() {
            return Ok(());
        }
        let backup_text = backup.to_string_lossy().into_owned();
        let _ = sqlx::query!("VACUUM INTO ?", &backup_text)
            .execute(pool)
            .await?;
        tracing::info!(
            database = %path.display(),
            backup = %backup.display(),
            version,
            "backed up SQLite database before applying migrations"
        );
        Ok(())
    }
}

fn validated_limit(limit: u32) -> Result<u32, StoreError> {
    if limit == 0 || limit > MAX_PAGE_SIZE {
        return Err(StoreError::Invalid(format!(
            "limit must be between 1 and {MAX_PAGE_SIZE}, got {limit}"
        )));
    }
    Ok(limit)
}

fn parse_id<T: FromStr>(value: &str, kind: &str) -> Result<T, StoreError>
where
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|error| StoreError::Corrupt(format!("{kind} id {value:?}: {error}")))
}

fn parse_thread_id(value: &str) -> Result<ThreadId, StoreError> {
    parse_id(value, "thread")
}

fn parse_turn_id(value: &str) -> Result<TurnId, StoreError> {
    parse_id(value, "turn")
}

fn enum_text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Corrupt("enum value did not encode as text".to_owned()))
}

fn enum_from_sql<T: DeserializeOwned>(value: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(|error| StoreError::Corrupt(format!("invalid stored enum {value:?}: {error}")))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn thread_status(running: i64, last_status: Option<&str>) -> ThreadStatus {
    if running != 0 {
        ThreadStatus::Working
    } else if matches!(last_status, Some("failed")) {
        ThreadStatus::Error
    } else {
        ThreadStatus::Idle
    }
}
