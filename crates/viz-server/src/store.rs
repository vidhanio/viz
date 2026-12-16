//! Durable SQLite storage for the viz server.
//!
//! One `sqlx` pool over one WAL SQLite database. Queries use runtime `sqlx`
//! calls so no compile-time query metadata or database URL is required.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use sqlx::{
    FromRow, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, Entry, EntryCursor, EntryData, EntryId,
    MAX_ATTACHMENT_BYTES, OptionValue, Patch, PermissionPolicy, Prompt, SearchHit, ThreadId,
    ThreadRef, ThreadStatus, ThreadSummary, Timer, TimerId, TurnId, TurnOrigin, TurnOutcome,
    TurnStatus, TurnSummary, Usage, WaitOutcome,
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
}

/// Input for creating a thread row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThread {
    pub id: ThreadId,
    pub title: String,
    pub repo: String,
    pub cwd: String,
    pub worktree: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub options: BTreeMap<String, OptionValue>,
    pub permissions: Option<PermissionPolicy>,
    pub session_id: Option<String>,
    pub parent: Option<ThreadRef>,
    pub bot: Option<String>,
}

impl NewThread {
    #[must_use]
    pub fn new(cwd: impl Into<String>, repo: impl Into<String>) -> Self {
        Self {
            id: ThreadId::new(),
            title: String::new(),
            repo: repo.into(),
            cwd: cwd.into(),
            worktree: None,
            harness: None,
            model: None,
            options: BTreeMap::new(),
            permissions: None,
            session_id: None,
            parent: None,
            bot: None,
        }
    }
}

/// All persisted fields of a thread, with its computed summary status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredThread {
    pub summary: ThreadSummary,
    pub options: BTreeMap<String, OptionValue>,
    pub permissions: PermissionPolicy,
    pub session_id: Option<String>,
    pub created_at: i64,
}

/// Patch for updating thread metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadPatch {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub unread: Option<bool>,
    pub harness: Patch<String>,
    pub model: Patch<String>,
    pub options: Option<BTreeMap<String, OptionValue>>,
    pub permissions: Option<PermissionPolicy>,
}

/// The committed result of a thread metadata update.
#[derive(Debug, Clone)]
pub struct ThreadUpdate {
    /// The updated thread row.
    pub thread: StoredThread,
    /// Whether execution settings changed and invalidated the session.
    pub execution_changed: bool,
}

/// One page of transcript entries and the turn summaries they reference.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryPage {
    pub entries: Vec<Entry>,
    pub turns: Vec<TurnSummary>,
    pub has_more: bool,
}

/// Validated raw attachment contents, before or after storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAttachment {
    pub digest: String,
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// A running turn claimed by [`Store::start_next_turn`], including its
/// persisted Discord routing target.
#[derive(Debug, Clone, PartialEq)]
pub struct StartedTurn {
    pub summary: TurnSummary,
    pub reply_to: Option<String>,
}

/// Terminal completion reported when finishing a running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCompletion {
    Completed,
    Failed {
        /// Error message stored on the turn.
        error: String,
    },
    Cancelled,
    Interrupted,
}

/// Persisted subagent link owned by a parent thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLink {
    pub parent_id: ThreadId,
    pub child: ThreadRef,
    pub dedup_key: Option<String>,
    pub title: String,
    pub created_at: i64,
}

/// Result of atomically creating a local child thread, link, and initial turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildCreate {
    /// The parent's dedup key already links an existing child.
    Existing(ChildLink),
    /// A child thread, link, and queued turn were committed together.
    Created(ChildLink),
}

/// Current state when waiting for one specific turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnWait {
    /// No matching turn exists on the thread.
    Missing,
    /// The turn is queued or still running.
    Active,
    /// The turn reached a terminal status.
    Finished(WaitOutcome),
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
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// Inserts a new thread row and returns its stored form.
    /// # Errors
    /// Returns [`StoreError`] if the insert violates a constraint or fails.
    pub async fn create_thread(&self, thread: NewThread) -> Result<StoredThread, StoreError> {
        let mut conn = self.pool.acquire().await?;
        insert_thread(&mut conn, thread).await?.into_stored()
    }

    /// Atomically creates a local child thread, its parent link, and the
    /// child's initial queued turn. An existing dedup key returns the existing
    /// link without creating anything.
    ///
    /// # Errors
    /// Returns [`StoreError::NoThread`] when the parent does not exist, or
    /// another [`StoreError`] on constraint or database failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "one atomic creation carries the link and initial prompt"
    )]
    pub async fn create_child_thread(
        &self,
        thread: NewThread,
        parent_id: ThreadId,
        child_env: &str,
        link_title: &str,
        dedup_key: Option<&str>,
        prompt: Prompt,
        turn_id: Option<TurnId>,
    ) -> Result<ChildCreate, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(key) = dedup_key {
            let row = sqlx::query_as::<_, ChildRow>(
                "SELECT * FROM children WHERE parent_id = ?1 AND dedup_key = ?2",
            )
            .bind(parent_id.as_str())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = row {
                let link = row.into_link()?;
                tx.commit().await?;
                return Ok(ChildCreate::Existing(link));
            }
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)")
            .bind(parent_id.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if !exists {
            return Err(StoreError::NoThread(parent_id));
        }
        let stored = insert_thread(&mut tx, thread).await?.into_stored()?;
        let link = ChildLink {
            parent_id,
            child: ThreadRef {
                env: child_env.to_owned(),
                thread_id: stored.summary.id.clone(),
            },
            dedup_key: dedup_key.map(str::to_owned),
            title: link_title.to_owned(),
            created_at: now_ms(),
        };
        sqlx::query(
            "INSERT INTO children (parent_id, env, child_id, dedup_key, title, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(link.parent_id.as_str())
        .bind(&link.child.env)
        .bind(link.child.thread_id.as_str())
        .bind(dedup_key)
        .bind(&link.title)
        .bind(link.created_at)
        .execute(&mut *tx)
        .await?;
        insert_turn(
            &mut tx,
            stored.summary.id,
            prompt,
            TurnOrigin::Agent,
            None,
            turn_id,
        )
        .await?;
        tx.commit().await?;
        Ok(ChildCreate::Created(link))
    }

    /// Inserts a new thread row and copies the source transcript through
    /// `up_to_seq` with fresh entry ids and referenced attachments in one
    /// transaction.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when `source` does not exist, or
    /// another [`StoreError`] on database or encoding failure.
    pub async fn fork_thread(
        &self,
        source: ThreadId,
        thread: NewThread,
        up_to_seq: Option<i64>,
    ) -> Result<StoredThread, StoreError> {
        let thread_id = thread.id.clone();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if fetch_thread_rows(&mut tx, source.as_str()).await?.is_none() {
            return Err(StoreError::NoThread(source));
        }
        let row = insert_thread(&mut tx, thread).await?;
        let entries = sqlx::query_as::<_, EntryRow>(
            "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
             WHERE thread_id = ?1 AND (?2 IS NULL OR seq <= ?2) ORDER BY seq ASC",
        )
        .bind(source.as_str())
        .bind(up_to_seq)
        .fetch_all(&mut *tx)
        .await?;
        let mut attachments = Vec::new();
        for entry in entries {
            let data: EntryData = serde_json::from_str(&entry.data_json)?;
            remember_attachments(&data, &mut attachments);
            let entry_id = EntryId::new();
            let seq: i64 = sqlx::query_scalar(
                "INSERT INTO entries (id, thread_id, turn_id, data_json, created_at)
                 VALUES (?1, ?2, NULL, ?3, ?4) RETURNING seq",
            )
            .bind(entry_id.as_str())
            .bind(thread_id.as_str())
            .bind(&entry.data_json)
            .bind(entry.created_at)
            .fetch_one(&mut *tx)
            .await?;
            let text = search_text(&data);
            replace_entry_fts(&mut tx, seq, text.as_deref()).await?;
        }
        for digest in &attachments {
            sqlx::query(
                "INSERT OR IGNORE INTO attachments (thread_id, digest, mime, name, data)
                 SELECT ?1, digest, mime, name, data FROM attachments
                 WHERE thread_id = ?2 AND digest = ?3",
            )
            .bind(thread_id.as_str())
            .bind(source.as_str())
            .bind(digest)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        row.into_stored()
    }

    /// Fetches one thread by id, or `None` when it does not exist.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn get_thread(&self, id: ThreadId) -> Result<Option<StoredThread>, StoreError> {
        let mut conn = self.pool.acquire().await?;
        let row = fetch_thread_row(&mut conn, id.as_str()).await?;
        row.map(ThreadRow::into_stored).transpose()
    }

    /// Lists all threads as summaries, most recently updated first.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_threads(&self) -> Result<Vec<ThreadSummary>, StoreError> {
        let rows = sqlx::query_as::<_, ThreadRow>(LIST_THREADS_SQL)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(ThreadRow::into_summary)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Applies a metadata patch to a thread and returns its updated record.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database or encoding failure.
    #[expect(
        clippy::too_many_lines,
        reason = "metadata and session invalidation stay in one transaction"
    )]
    pub async fn update_thread(
        &self,
        id: ThreadId,
        patch: ThreadPatch,
    ) -> Result<ThreadUpdate, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_thread_rows(&mut tx, id.as_str()).await? else {
            return Err(StoreError::NoThread(id));
        };
        let title = patch.title.unwrap_or(current.title);
        let archived = patch.archived.unwrap_or(current.archived != 0);
        let unread = patch.unread.unwrap_or(current.unread != 0);
        let harness = patch.harness.apply(current.harness.clone());
        let model = patch.model.apply(current.model.clone());
        let options_json = match patch.options {
            Some(options) => serde_json::to_string(&options)?,
            None => current.options_json.clone(),
        };
        let execution_changed = harness != current.harness
            || model != current.model
            || options_json != current.options_json;
        if execution_changed {
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id = ?1
                 AND status IN ('running', 'queued'))",
            )
            .bind(id.as_str())
            .fetch_one(&mut *tx)
            .await?;
            if pending {
                return Err(StoreError::Invalid(
                    "thread is active or has queued turns".to_owned(),
                ));
            }
        }
        let session_id = if execution_changed {
            None
        } else {
            current.session_id.clone()
        };
        let permissions = patch
            .permissions
            .unwrap_or(enum_from_sql(&current.permissions)?);
        let permissions_text = enum_text(&permissions)?;
        sqlx::query(
            "UPDATE threads SET title = ?1, harness = ?2, model = ?3, options_json = ?4,
             permissions = ?5, session_id = ?6, archived = ?7, unread = ?8,
             updated_at = CASE
                 WHEN title IS NOT ?1 OR harness IS NOT ?2 OR model IS NOT ?3
                   OR options_json IS NOT ?4 OR permissions IS NOT ?5
                   OR session_id IS NOT ?6 OR archived IS NOT ?7
                 THEN ?9 ELSE updated_at
             END
             WHERE id = ?10",
        )
        .bind(&title)
        .bind(harness.as_deref())
        .bind(model.as_deref())
        .bind(&options_json)
        .bind(&permissions_text)
        .bind(session_id.as_deref())
        .bind(i64::from(archived))
        .bind(i64::from(unread))
        .bind(now_ms())
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        let row = fetch_thread_row(&mut tx, id.as_str()).await?;
        let row = row.ok_or_else(|| StoreError::Corrupt("updated thread vanished".to_owned()))?;
        let stored = row.into_stored()?;
        tx.commit().await?;
        Ok(ThreadUpdate {
            thread: stored,
            execution_changed,
        })
    }

    /// Permanently deletes a thread and everything cascading from it.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_thread(&self, id: ThreadId) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM children WHERE child_id = ?1")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query("DELETE FROM threads WHERE id = ?1")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Moves a thread to a new working directory and derived repository key.
    /// A thread owning a managed worktree cannot move out of it.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when `id` does not exist,
    /// [`StoreError::Invalid`] when moving out of an owned worktree, or another
    /// [`StoreError`] on database or decoding failure.
    pub async fn move_thread(
        &self,
        id: ThreadId,
        cwd: &str,
        repo: &str,
    ) -> Result<StoredThread, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_thread_row(&mut tx, id.as_str()).await? else {
            return Err(StoreError::NoThread(id));
        };
        if let Some(worktree) = current.worktree.as_deref()
            && !Path::new(cwd).starts_with(worktree)
        {
            return Err(StoreError::Invalid(
                "thread owning a managed worktree cannot move out of it".to_owned(),
            ));
        }
        let session_id = if current.cwd == cwd {
            current.session_id
        } else {
            None
        };
        sqlx::query(
            "UPDATE threads SET cwd = ?1, repo = ?2, session_id = ?3, updated_at = ?4
             WHERE id = ?5",
        )
        .bind(cwd)
        .bind(repo)
        .bind(session_id)
        .bind(now_ms())
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        let row = fetch_thread_row(&mut tx, id.as_str()).await?;
        let row = row.ok_or_else(|| StoreError::Corrupt("moved thread vanished".to_owned()))?;
        let stored = row.into_stored()?;
        tx.commit().await?;
        Ok(stored)
    }

    /// Queues a turn on `thread_id` and returns its summary.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when the thread does not exist, or
    /// another [`StoreError`] on database or encoding failure.
    pub async fn enqueue_turn(
        &self,
        thread_id: ThreadId,
        prompt: Prompt,
        origin: TurnOrigin,
        reply_to: Option<&str>,
    ) -> Result<TurnSummary, StoreError> {
        self.enqueue_turn_with_id(thread_id, prompt, origin, reply_to, None)
            .await
    }

    /// Queues a turn with an optional preallocated identifier.
    /// # Errors
    /// Returns [`StoreError`] on database or encoding failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "the preallocated turn id is part of the queued turn fact"
    )]
    pub async fn enqueue_turn_with_id(
        &self,
        thread_id: ThreadId,
        prompt: Prompt,
        origin: TurnOrigin,
        reply_to: Option<&str>,
        turn_id: Option<TurnId>,
    ) -> Result<TurnSummary, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let summary = insert_turn(&mut tx, thread_id, prompt, origin, reply_to, turn_id).await?;
        tx.commit().await?;
        Ok(summary)
    }

    /// Starts the oldest queued turn of `thread_id` when no turn is running.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn start_next_turn(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<StartedTurn>, StoreError> {
        let row = sqlx::query_as::<_, TurnRow>(
            "UPDATE turns SET status = 'running'
             WHERE seq = (
                 SELECT seq FROM turns
                 WHERE thread_id = ?1 AND status = 'queued'
                 ORDER BY seq ASC LIMIT 1
             )
             AND NOT EXISTS (
                 SELECT 1 FROM turns WHERE thread_id = ?2 AND status = 'running'
             )
             RETURNING *",
        )
        .bind(thread_id.as_str())
        .bind(thread_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let reply_to = row.reply_to.clone();
        let summary = row.into_summary()?;
        Ok(Some(StartedTurn { summary, reply_to }))
    }

    /// Finishes a running turn with its terminal completion and usage metrics.
    /// # Errors
    /// Returns [`StoreError::NoTurn`] when the turn does not exist,
    /// [`StoreError::Invalid`] when the turn is not running, or another
    /// [`StoreError`] on database failure.
    pub async fn finish_turn(
        &self,
        id: TurnId,
        completion: TurnCompletion,
        usage: Option<&Usage>,
    ) -> Result<TurnSummary, StoreError> {
        let (status, error) = match &completion {
            TurnCompletion::Completed => (TurnStatus::Completed, None),
            TurnCompletion::Failed { error } => (TurnStatus::Failed, Some(error.as_str())),
            TurnCompletion::Cancelled => (TurnStatus::Cancelled, None),
            TurnCompletion::Interrupted => (TurnStatus::Interrupted, None),
        };
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let ended_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as::<_, TurnRow>(
            "UPDATE turns SET status = ?1, error = ?2, usage_json = ?3, ended_at = ?4
             WHERE id = ?5 AND status = 'running'
             RETURNING *",
        )
        .bind(enum_text(&status)?)
        .bind(error)
        .bind(usage_json.as_deref())
        .bind(ended_at)
        .bind(id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM turns WHERE id = ?1")
                    .bind(id.as_str())
                    .fetch_optional(&mut *tx)
                    .await?;
            return match status {
                Some(status) => Err(StoreError::Invalid(format!(
                    "turn {id} is {status}, not running"
                ))),
                None => Err(StoreError::NoTurn(id)),
            };
        };
        let thread_id = parse_thread_id(&row.thread_id)?;
        let _ = touch_thread(&mut tx, thread_id.as_str(), ended_at).await?;
        let summary = row.into_summary()?;
        tx.commit().await?;
        Ok(summary)
    }

    /// Lists the running and queued turns of a thread ordered by sequence.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn active_turns(&self, thread_id: ThreadId) -> Result<Vec<TurnSummary>, StoreError> {
        let rows = sqlx::query_as::<_, TurnRow>(
            "SELECT * FROM turns
             WHERE thread_id = ?1 AND status IN ('running', 'queued')
             ORDER BY seq ASC",
        )
        .bind(thread_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(TurnRow::into_summary)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Cancels a queued turn of `thread_id` before it starts running.
    /// # Errors
    /// Returns [`StoreError::NoTurn`] when the turn does not belong to the
    /// thread, [`StoreError::Invalid`] when it is not queued, or another
    /// [`StoreError`] on database failure.
    pub async fn cancel_queued(
        &self,
        thread_id: ThreadId,
        id: TurnId,
    ) -> Result<TurnSummary, StoreError> {
        let ended_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as::<_, TurnRow>(
            "UPDATE turns SET status = 'cancelled', ended_at = ?1
             WHERE id = ?2 AND thread_id = ?3 AND status = 'queued'
             RETURNING *",
        )
        .bind(ended_at)
        .bind(id.as_str())
        .bind(thread_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = row {
            let _ = touch_thread(&mut tx, thread_id.as_str(), ended_at).await?;
            let summary = row.into_summary()?;
            tx.commit().await?;
            return Ok(summary);
        }
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM turns WHERE id = ?1 AND thread_id = ?2")
                .bind(id.as_str())
                .bind(thread_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        match status {
            Some(status) => Err(StoreError::Invalid(format!(
                "turn {id} is {status}, not queued"
            ))),
            None => Err(StoreError::NoTurn(id)),
        }
    }

    /// Lists every turn of a thread ordered ascending by sequence number.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_turns(&self, thread_id: ThreadId) -> Result<Vec<TurnSummary>, StoreError> {
        let rows = sqlx::query_as::<_, TurnRow>(
            "SELECT * FROM turns WHERE thread_id = ?1 ORDER BY seq ASC",
        )
        .bind(thread_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(TurnRow::into_summary)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Marks every running turn as interrupted at startup, returning how many
    /// rows changed.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn mark_running_interrupted(&self) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE turns SET status = 'interrupted', ended_at = ?1 WHERE status = 'running'",
        )
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Inserts or updates an entry by id and keeps the FTS index in sync.
    /// Updating an existing id keeps its original `seq`, `created_at`, and
    /// turn association; its turn association is immutable.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `id` belongs to another thread,
    /// changes its turn association, or names a turn of another thread, or
    /// another [`StoreError`] on database or encoding failure.
    pub async fn upsert_entry(
        &self,
        thread_id: ThreadId,
        id: EntryId,
        turn_id: Option<TurnId>,
        data: EntryData,
    ) -> Result<Entry, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let entry = upsert_entry_conn(&mut tx, thread_id, id, turn_id, data).await?;
        tx.commit().await?;
        Ok(entry)
    }

    /// Inserts a `TaskResult` entry and queues its wakeup turn in one
    /// transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] on constraint or database failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "one transaction records the result and wakeup prompt"
    )]
    pub async fn record_child_finished(
        &self,
        parent_id: ThreadId,
        child: ThreadRef,
        title: &str,
        outcome: TurnOutcome,
        summary: String,
        wakeup: String,
    ) -> Result<(Entry, TurnSummary), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let turn = insert_turn(
            &mut tx,
            parent_id.clone(),
            Prompt {
                text: wakeup,
                attachments: Vec::new(),
            },
            TurnOrigin::Agent,
            None,
            None,
        )
        .await?;
        let entry = upsert_entry_conn(
            &mut tx,
            parent_id,
            EntryId::new(),
            None,
            EntryData::TaskResult {
                child,
                title: title.to_owned(),
                status: outcome,
                summary,
            },
        )
        .await?;
        tx.commit().await?;
        Ok((entry, turn))
    }

    /// Reads one bounded page of a thread's transcript with its referenced
    /// turn summaries.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `limit` is zero or exceeds
    /// [`MAX_PAGE_SIZE`], or another [`StoreError`] on database or decoding
    /// failure.
    pub async fn read_entries(
        &self,
        thread_id: ThreadId,
        cursor: EntryCursor,
        limit: u32,
    ) -> Result<EntryPage, StoreError> {
        let limit = validated_limit(limit)?;
        let fetch_limit = i64::from(limit) + 1;
        let mut tx = self.pool.begin().await?;
        let rows = match cursor {
            EntryCursor::Latest => {
                sqlx::query_as::<_, EntryRow>(
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ?1 ORDER BY seq DESC LIMIT ?2",
                )
                .bind(thread_id.as_str())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await?
            }
            EntryCursor::Before { seq } => {
                sqlx::query_as::<_, EntryRow>(
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3",
                )
                .bind(thread_id.as_str())
                .bind(seq)
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await?
            }
            EntryCursor::After { seq } => {
                sqlx::query_as::<_, EntryRow>(
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
                )
                .bind(thread_id.as_str())
                .bind(seq)
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let (entries, has_more) = page_entries(rows, cursor, limit)?;
        let turns = fetch_turns_for(&mut tx, &thread_id, &entries).await?;
        tx.commit().await?;
        Ok(EntryPage {
            entries,
            turns,
            has_more,
        })
    }

    /// Lists every entry of a thread ordered ascending by sequence number.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn read_all_entries(&self, thread_id: ThreadId) -> Result<Vec<Entry>, StoreError> {
        let rows = sqlx::query_as::<_, EntryRow>(
            "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
             WHERE thread_id = ?1 ORDER BY seq ASC",
        )
        .bind(thread_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(EntryRow::into_entry).collect()
    }

    /// Lists distinct threads that still have queued turns.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn queued_threads(&self) -> Result<Vec<ThreadId>, StoreError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT thread_id FROM turns WHERE status = 'queued' ORDER BY thread_id",
        )
        .fetch_all(&self.pool)
        .await?;
        ids.iter().map(|id| parse_thread_id(id)).collect()
    }

    /// Whether a thread has a running or queued turn.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn has_pending_turns(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id = ?1
             AND status IN ('running', 'queued'))",
        )
        .bind(thread_id.as_str())
        .fetch_one(&self.pool)
        .await?;
        Ok(exists)
    }

    /// Whether a thread has a queued turn.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn has_queued_turns(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id = ?1 AND status = 'queued')",
        )
        .bind(thread_id.as_str())
        .fetch_one(&self.pool)
        .await?;
        Ok(exists)
    }

    /// Inserts the durable prompt entry that starts `turn_id`.
    /// # Errors
    /// Returns [`StoreError`] on database or encoding failure.
    pub async fn upsert_prompt_entry(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        prompt: &Prompt,
        origin: TurnOrigin,
    ) -> Result<Entry, StoreError> {
        let data = EntryData::Prompt {
            text: prompt.text.clone(),
            attachments: prompt.attachments.clone(),
            origin,
        };
        self.upsert_entry(thread_id, EntryId::new(), Some(turn_id), data)
            .await
    }

    /// Records a thread's native session id without touching other metadata.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when the thread is missing, or another
    /// [`StoreError`] on database failure.
    pub async fn set_session_id(
        &self,
        thread_id: ThreadId,
        session_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("UPDATE threads SET session_id = ?1 WHERE id = ?2")
            .bind(session_id)
            .bind(thread_id.as_str())
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NoThread(thread_id));
        }
        Ok(())
    }

    /// Sets the title only when the thread still has no title.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn set_title_if_empty(
        &self,
        thread_id: ThreadId,
        title: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE threads SET title = ?1, updated_at = ?2 WHERE id = ?3 AND title = ''",
        )
        .bind(title)
        .bind(now_ms())
        .bind(thread_id.as_str())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Plain-text transcript seed for a fresh session, skipping `skip` turn.
    /// Excludes thoughts and tool output; includes prompts, answers,
    /// compactions, errors, and task results.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn transcript_seed(
        &self,
        thread_id: ThreadId,
        skip: Option<&TurnId>,
    ) -> Result<Option<String>, StoreError> {
        let entries = self.read_all_entries(thread_id).await?;
        let lines: Vec<String> = entries
            .iter()
            .filter(|entry| entry.turn_id.as_ref() != skip)
            .filter_map(|entry| seed_line(&entry.data))
            .collect();
        Ok((!lines.is_empty()).then(|| lines.join("\n\n")))
    }

    /// Latest executed terminal turn outcome and final assistant text block.
    /// Queued cancellations that never started are skipped; an empty thread
    /// reports a completed outcome with no answer.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn last_outcome(&self, thread_id: ThreadId) -> Result<WaitOutcome, StoreError> {
        let turn = sqlx::query_as::<_, TurnRow>(
            "SELECT * FROM turns t
             WHERE t.thread_id = ?1
               AND t.status IN ('completed', 'failed', 'cancelled', 'interrupted')
               AND (t.status <> 'cancelled'
                    OR EXISTS (SELECT 1 FROM entries e WHERE e.turn_id = t.id))
             ORDER BY t.seq DESC LIMIT 1",
        )
        .bind(thread_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let Some(turn) = turn else {
            return Ok(WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                answer: None,
                error: None,
            });
        };
        let summary = turn.into_summary()?;
        let answer = final_answer(&self.pool, summary.id.as_str()).await?;
        Ok(WaitOutcome::Completed {
            status: summary.status.outcome().unwrap_or(TurnOutcome::Completed),
            answer,
            error: summary.error,
        })
    }

    /// Resolves one turn's terminal outcome, or reports that it is missing or
    /// still active.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn turn_wait(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<TurnWait, StoreError> {
        let row =
            sqlx::query_as::<_, TurnRow>("SELECT * FROM turns WHERE id = ?1 AND thread_id = ?2")
                .bind(turn_id.as_str())
                .bind(thread_id.as_str())
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Ok(TurnWait::Missing);
        };
        let summary = row.into_summary()?;
        let Some(status) = summary.status.outcome() else {
            return Ok(TurnWait::Active);
        };
        let answer = final_answer(&self.pool, summary.id.as_str()).await?;
        Ok(TurnWait::Finished(WaitOutcome::Completed {
            status,
            answer,
            error: summary.error,
        }))
    }

    /// Searches indexed transcript entries with FTS5.
    /// Query words are matched as quoted FTS terms; punctuation separates
    /// terms rather than becoming FTS syntax.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `limit` is zero or exceeds
    /// [`MAX_PAGE_SIZE`], or another [`StoreError`] on database or decoding
    /// failure.
    pub async fn search(
        &self,
        query: &str,
        thread_id: Option<ThreadId>,
        limit: u32,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let limit = validated_limit(limit)?;
        let terms = search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let match_query = terms
            .iter()
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" ");
        let thread_key = thread_id.as_ref().map(ThreadId::as_str);
        let rows = sqlx::query_as::<_, SearchRow>(
            "SELECT entries.id, entries.seq, entries.thread_id, threads.title AS thread_title,
                    entries.created_at, entries.data_json
             FROM entries_fts
             JOIN entries ON entries.seq = entries_fts.rowid
             JOIN threads ON threads.id = entries.thread_id
             WHERE entries_fts MATCH ?1 AND (?2 IS NULL OR entries.thread_id = ?3)
             ORDER BY bm25(entries_fts), entries.seq DESC
             LIMIT ?4",
        )
        .bind(&match_query)
        .bind(thread_key)
        .bind(thread_key)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(SearchRow::into_hit)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Decodes and validates an attachment batch before any thread exists.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when a payload is invalid base64 or
    /// exceeds [`MAX_ATTACHMENT_BYTES`].
    pub fn validate_attachments(
        inputs: &[AttachmentInput],
    ) -> Result<Vec<StoredAttachment>, StoreError> {
        inputs
            .iter()
            .map(|input| {
                if input.data_base64.len() > max_attachment_encoded_bytes() {
                    return Err(attachment_too_large());
                }
                let bytes = STANDARD.decode(&input.data_base64).map_err(|error| {
                    StoreError::Invalid(format!("invalid attachment base64: {error}"))
                })?;
                let size = u64::try_from(bytes.len())
                    .map_err(|_error| StoreError::Invalid("attachment size overflow".to_owned()))?;
                if size > MAX_ATTACHMENT_BYTES {
                    return Err(attachment_too_large());
                }
                Ok(StoredAttachment {
                    digest: hex::encode(Sha256::digest(&bytes)),
                    name: input.name.clone(),
                    mime: input.mime.clone(),
                    data: bytes,
                })
            })
            .collect()
    }

    /// Stores a validated attachment batch for a thread and returns their
    /// content references. The first metadata stored for a digest wins.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn put_attachments(
        &self,
        thread_id: ThreadId,
        attachments: &[StoredAttachment],
    ) -> Result<Vec<AttachmentRef>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut references = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            let _ = sqlx::query(
                "INSERT OR IGNORE INTO attachments (thread_id, digest, mime, name, data)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(thread_id.as_str())
            .bind(&attachment.digest)
            .bind(&attachment.mime)
            .bind(&attachment.name)
            .bind(&attachment.data)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query_as::<_, AttachmentRefRow>(
                "SELECT mime, name, length(data) AS size FROM attachments
                 WHERE thread_id = ?1 AND digest = ?2",
            )
            .bind(thread_id.as_str())
            .bind(&attachment.digest)
            .fetch_one(&mut *tx)
            .await?;
            references.push(AttachmentRef {
                digest: attachment.digest.clone(),
                name: row.name,
                mime: row.mime,
                size: u64::try_from(row.size).map_err(|_error| {
                    StoreError::Corrupt("attachment size is negative".to_owned())
                })?,
            });
        }
        tx.commit().await?;
        Ok(references)
    }

    /// Reads a stored attachment payload for a thread.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn get_attachment(
        &self,
        thread_id: ThreadId,
        digest: &str,
    ) -> Result<Option<AttachmentData>, StoreError> {
        let row = sqlx::query_as::<_, AttachmentRow>(
            "SELECT mime, name, data FROM attachments WHERE thread_id = ?1 AND digest = ?2",
        )
        .bind(thread_id.as_str())
        .bind(digest)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let size = u64::try_from(row.data.len())
            .map_err(|_error| StoreError::Corrupt("attachment size overflow".to_owned()))?;
        Ok(Some(AttachmentData {
            digest: digest.to_owned(),
            name: row.name,
            mime: row.mime,
            size,
            data_base64: STANDARD.encode(row.data),
        }))
    }

    /// Loads the raw stored attachments referenced by a prompt.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when an attachment is missing, or
    /// another [`StoreError`] on database failure.
    pub async fn attachments(
        &self,
        thread_id: ThreadId,
        refs: &[AttachmentRef],
    ) -> Result<Vec<StoredAttachment>, StoreError> {
        let mut contents = Vec::with_capacity(refs.len());
        for reference in refs {
            let row = sqlx::query_as::<_, AttachmentRow>(
                "SELECT mime, name, data FROM attachments
                 WHERE thread_id = ?1 AND digest = ?2",
            )
            .bind(thread_id.as_str())
            .bind(&reference.digest)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| {
                StoreError::Invalid(format!("attachment {} is missing", reference.digest))
            })?;
            contents.push(StoredAttachment {
                digest: reference.digest.clone(),
                name: row.name,
                mime: row.mime,
                data: row.data,
            });
        }
        Ok(contents)
    }

    /// Inserts a timer row or replaces the row with the same id.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn upsert_timer(&self, timer: Timer) -> Result<Timer, StoreError> {
        sqlx::query(
            "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 bot = excluded.bot,
                 due_at = excluded.due_at,
                 recurrence = excluded.recurrence,
                 prompt = excluded.prompt,
                 reply_to = excluded.reply_to",
        )
        .bind(timer.id.as_str())
        .bind(&timer.bot)
        .bind(timer.due_at)
        .bind(timer.recurrence.as_deref())
        .bind(&timer.prompt)
        .bind(timer.reply_to.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(timer)
    }

    /// Lists timers ordered by due time, optionally filtered to one bot.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_timers(&self, bot: Option<&str>) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as::<_, TimerRow>(
            "SELECT * FROM timers WHERE (?1 IS NULL OR bot = ?2) ORDER BY due_at ASC, id ASC",
        )
        .bind(bot)
        .bind(bot)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Deletes a timer, returning whether a row was removed.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_timer(&self, id: TimerId) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM timers WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists timers due at or before `now_ms`, ordered by due time.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn due_timers(&self, now_ms: i64) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as::<_, TimerRow>(
            "SELECT * FROM timers WHERE due_at <= ?1 ORDER BY due_at ASC, id ASC",
        )
        .bind(now_ms)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Conditionally advances or deletes a due timer.
    ///
    /// Returns whether the timer still had the observed `due_at`.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn advance_timer(
        &self,
        timer: &Timer,
        next_due_at: Option<i64>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let changed = consume_timer(&mut tx, timer, next_due_at).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Consumes the observed due timer and queues its turn in one transaction.
    ///
    /// The timer is deleted when `next_due_at` is `None`, otherwise its
    /// `due_at` is advanced. Both match the observed `due_at`, so a cancelled
    /// or already-consumed timer returns `None` without inserting a turn.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database or encoding failure.
    pub async fn fire_timer(
        &self,
        thread_id: ThreadId,
        timer: &Timer,
        next_due_at: Option<i64>,
    ) -> Result<Option<TurnSummary>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !consume_timer(&mut tx, timer, next_due_at).await? {
            tx.commit().await?;
            return Ok(None);
        }
        let prompt = Prompt {
            text: timer.prompt.clone(),
            attachments: Vec::new(),
        };
        let summary = insert_turn(
            &mut tx,
            thread_id,
            prompt,
            TurnOrigin::Timer,
            timer.reply_to.as_deref(),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(summary))
    }

    /// Records a subagent link, returning the existing row when the dedup key
    /// was already used by this parent.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when the child identity conflicts with
    /// a different stored dedup key, or another [`StoreError`] on database or
    /// decoding failure.
    pub async fn add_child(
        &self,
        parent_id: ThreadId,
        child: ThreadRef,
        dedup_key: Option<&str>,
        title: &str,
    ) -> Result<ChildLink, StoreError> {
        let created_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let inserted = sqlx::query(
            "INSERT INTO children (parent_id, env, child_id, dedup_key, title, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        )
        .bind(parent_id.as_str())
        .bind(&child.env)
        .bind(child.thread_id.as_str())
        .bind(dedup_key)
        .bind(title)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 1 {
            tx.commit().await?;
            return Ok(ChildLink {
                parent_id,
                child,
                dedup_key: dedup_key.map(str::to_owned),
                title: title.to_owned(),
                created_at,
            });
        }
        let existing = fetch_child(&mut tx, &parent_id, &child, dedup_key).await?;
        if existing.env == child.env
            && existing.child_id == child.thread_id.as_str()
            && existing.dedup_key.as_deref() != dedup_key
        {
            return Err(StoreError::Invalid(format!(
                "child {} already has a different dedup key",
                child.thread_id
            )));
        }
        let link = existing.into_link()?;
        tx.commit().await?;
        Ok(link)
    }

    /// Lists subagent links owned by `parent_id`, oldest first.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_children(&self, parent_id: ThreadId) -> Result<Vec<ChildLink>, StoreError> {
        let rows = sqlx::query_as::<_, ChildRow>(
            "SELECT * FROM children WHERE parent_id = ?1
             ORDER BY created_at ASC, env ASC, child_id ASC",
        )
        .bind(parent_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(ChildRow::into_link).collect()
    }

    /// Finds the subagent link recorded under `parent_id`'s `dedup_key`.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn find_child_by_key(
        &self,
        parent_id: ThreadId,
        dedup_key: &str,
    ) -> Result<Option<ChildLink>, StoreError> {
        let row = sqlx::query_as::<_, ChildRow>(
            "SELECT * FROM children WHERE parent_id = ?1 AND dedup_key = ?2",
        )
        .bind(parent_id.as_str())
        .bind(dedup_key)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ChildRow::into_link).transpose()
    }

    /// Finds the subagent link that owns child thread `child_id`, if any.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn child_link(&self, child_id: ThreadId) -> Result<Option<ChildLink>, StoreError> {
        let row = sqlx::query_as::<_, ChildRow>(
            "SELECT * FROM children WHERE child_id = ?1
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(child_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        row.map(ChildRow::into_link).transpose()
    }
}

macro_rules! thread_row_select {
    ($tail:literal) => {
        concat!(
            "SELECT t.*, ",
            "EXISTS (SELECT 1 FROM turns r WHERE r.thread_id = t.id AND r.status = 'running') AS running, ",
            "(SELECT r.status FROM turns r WHERE r.thread_id = t.id ",
            "AND r.status IN ('completed', 'failed', 'cancelled', 'interrupted') ",
            "AND (r.status <> 'cancelled' OR EXISTS (SELECT 1 FROM entries e WHERE e.turn_id = r.id)) ",
            "ORDER BY r.seq DESC LIMIT 1) AS last_status FROM threads t ",
            $tail
        )
    };
}

const THREAD_BY_ID_SQL: &str = thread_row_select!("WHERE t.id = ?1");
const LIST_THREADS_SQL: &str = thread_row_select!("ORDER BY t.updated_at DESC, t.id ASC");
const THREAD_METADATA_BY_ID_SQL: &str = "SELECT * FROM threads WHERE id = ?1";

async fn insert_thread(
    conn: &mut SqliteConnection,
    thread: NewThread,
) -> Result<ThreadRow, StoreError> {
    let options_json = serde_json::to_string(&thread.options)?;
    let permissions = enum_text(&thread.permissions.unwrap_or_default())?;
    let parent_env = thread.parent.as_ref().map(|parent| parent.env.as_str());
    let parent_id = thread
        .parent
        .as_ref()
        .map(|parent| parent.thread_id.as_str());
    let now = now_ms();
    let row = sqlx::query_as::<_, ThreadRow>(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, 0, ?14, ?15)
         RETURNING *",
    )
    .bind(thread.id.as_str())
    .bind(&thread.title)
    .bind(&thread.repo)
    .bind(&thread.cwd)
    .bind(thread.worktree.as_deref())
    .bind(thread.harness.as_deref())
    .bind(thread.model.as_deref())
    .bind(&options_json)
    .bind(&permissions)
    .bind(thread.session_id.as_deref())
    .bind(parent_env)
    .bind(parent_id)
    .bind(thread.bot.as_deref())
    .bind(now)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

async fn fetch_thread_rows(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<ThreadRow>, StoreError> {
    sqlx::query_as::<_, ThreadRow>(THREAD_METADATA_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(StoreError::from)
}

async fn fetch_thread_row(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<ThreadRow>, StoreError> {
    sqlx::query_as::<_, ThreadRow>(THREAD_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(StoreError::from)
}

async fn touch_thread(conn: &mut SqliteConnection, id: &str, at: i64) -> Result<u64, StoreError> {
    let result = sqlx::query("UPDATE threads SET updated_at = ?1 WHERE id = ?2")
        .bind(at)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

async fn replace_entry_fts(
    conn: &mut SqliteConnection,
    seq: i64,
    text: Option<&str>,
) -> Result<(), StoreError> {
    let sql = if text.is_some() {
        "INSERT OR REPLACE INTO entries_fts (rowid, text) VALUES (?1, ?2)"
    } else {
        "DELETE FROM entries_fts WHERE rowid = ?1"
    };
    let mut query = sqlx::query(sql).bind(seq);
    if let Some(text) = text {
        query = query.bind(text);
    }
    query.execute(&mut *conn).await?;
    Ok(())
}

fn validated_limit(limit: u32) -> Result<u32, StoreError> {
    if limit == 0 || limit > MAX_PAGE_SIZE {
        return Err(StoreError::Invalid(format!(
            "limit must be between 1 and {MAX_PAGE_SIZE}, got {limit}"
        )));
    }
    Ok(limit)
}

fn page_entries(
    rows: Vec<EntryRow>,
    cursor: EntryCursor,
    limit: u32,
) -> Result<(Vec<Entry>, bool), StoreError> {
    let mut entries = rows
        .into_iter()
        .map(EntryRow::into_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = entries.len() > limit;
    entries.truncate(limit);
    if matches!(cursor, EntryCursor::Latest | EntryCursor::Before { .. }) {
        entries.reverse();
    }
    Ok((entries, has_more))
}

async fn upsert_entry_conn(
    conn: &mut SqliteConnection,
    thread_id: ThreadId,
    id: EntryId,
    turn_id: Option<TurnId>,
    data: EntryData,
) -> Result<Entry, StoreError> {
    let data_json = serde_json::to_string(&data)?;
    let text = search_text(&data);
    let turn_key = turn_id.as_ref().map(TurnId::as_str);
    let row = sqlx::query_as::<_, EntryStamp>(
        "INSERT INTO entries (id, thread_id, turn_id, data_json, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5
         WHERE ?3 IS NULL OR EXISTS (
             SELECT 1 FROM turns WHERE id = ?3 AND thread_id = ?2
         )
         ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json
         WHERE entries.thread_id = excluded.thread_id
           AND entries.turn_id IS excluded.turn_id
         RETURNING seq, created_at",
    )
    .bind(id.as_str())
    .bind(thread_id.as_str())
    .bind(turn_key)
    .bind(&data_json)
    .bind(now_ms())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(stamp) = row else {
        return Err(StoreError::Invalid(format!(
            "entry {id} conflicts with its thread or turn ownership"
        )));
    };
    replace_entry_fts(conn, stamp.seq, text.as_deref()).await?;
    Ok(Entry {
        seq: stamp.seq,
        id,
        thread_id,
        turn_id,
        data,
        created_at: stamp.created_at,
    })
}

async fn final_answer(pool: &SqlitePool, turn_id: &str) -> Result<Option<String>, StoreError> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT data_json FROM entries WHERE turn_id = ?1 ORDER BY seq DESC")
            .bind(turn_id)
            .fetch_all(pool)
            .await?;
    for json in rows {
        if let EntryData::Text { text } = serde_json::from_str::<EntryData>(&json)? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "persisting a turn carries its identity, thread, prompt, and origin"
)]
async fn insert_turn(
    conn: &mut SqliteConnection,
    thread_id: ThreadId,
    prompt: Prompt,
    origin: TurnOrigin,
    reply_to: Option<&str>,
    turn_id: Option<TurnId>,
) -> Result<TurnSummary, StoreError> {
    let prompt_json = serde_json::to_string(&prompt)?;
    let turn_id = turn_id.unwrap_or_default();
    let created_at = now_ms();
    if touch_thread(conn, thread_id.as_str(), created_at).await? == 0 {
        return Err(StoreError::NoThread(thread_id));
    }
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO turns
         (id, thread_id, status, prompt_json, origin, reply_to, created_at)
         VALUES (?1, ?2, 'queued', ?3, ?4, ?5, ?6)
         RETURNING seq",
    )
    .bind(turn_id.as_str())
    .bind(thread_id.as_str())
    .bind(&prompt_json)
    .bind(enum_text(&origin)?)
    .bind(reply_to)
    .bind(created_at)
    .fetch_one(&mut *conn)
    .await?;
    Ok(TurnSummary {
        id: turn_id,
        thread_id,
        seq,
        status: TurnStatus::Queued,
        prompt,
        origin,
        error: None,
        usage: None,
        created_at,
        ended_at: None,
    })
}

async fn consume_timer(
    conn: &mut SqliteConnection,
    timer: &Timer,
    next_due_at: Option<i64>,
) -> Result<bool, StoreError> {
    let result = match next_due_at {
        Some(due_at) => {
            sqlx::query("UPDATE timers SET due_at = ?1 WHERE id = ?2 AND due_at = ?3")
                .bind(due_at)
                .bind(timer.id.as_str())
                .bind(timer.due_at)
                .execute(&mut *conn)
                .await?
        }
        None => {
            sqlx::query("DELETE FROM timers WHERE id = ?1 AND due_at = ?2")
                .bind(timer.id.as_str())
                .bind(timer.due_at)
                .execute(&mut *conn)
                .await?
        }
    };
    Ok(result.rows_affected() == 1)
}

async fn fetch_turns_for(
    conn: &mut SqliteConnection,
    thread_id: &ThreadId,
    entries: &[Entry],
) -> Result<Vec<TurnSummary>, StoreError> {
    let (Some(first), Some(last)) = (entries.first(), entries.last()) else {
        return Ok(Vec::new());
    };
    let rows = sqlx::query_as::<_, TurnRow>(
        "SELECT * FROM turns
         WHERE id IN (
             SELECT turn_id FROM entries
             WHERE thread_id = ?1 AND seq BETWEEN ?2 AND ?3
         )
         ORDER BY seq ASC",
    )
    .bind(thread_id.as_str())
    .bind(first.seq)
    .bind(last.seq)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(TurnRow::into_summary)
        .collect::<Result<Vec<_>, _>>()
}

async fn fetch_child(
    conn: &mut SqliteConnection,
    parent_id: &ThreadId,
    child: &ThreadRef,
    dedup_key: Option<&str>,
) -> Result<ChildRow, StoreError> {
    sqlx::query_as::<_, ChildRow>(
        "SELECT * FROM children
         WHERE parent_id = ?1
           AND ((env = ?2 AND child_id = ?3) OR dedup_key = ?4)
         ORDER BY (env = ?2 AND child_id = ?3) DESC
         LIMIT 1",
    )
    .bind(parent_id.as_str())
    .bind(&child.env)
    .bind(child.thread_id.as_str())
    .bind(dedup_key)
    .fetch_one(&mut *conn)
    .await
    .map_err(StoreError::from)
}

fn attachment_too_large() -> StoreError {
    StoreError::Invalid(format!(
        "attachment exceeds {MAX_ATTACHMENT_BYTES}-byte limit"
    ))
}

fn max_attachment_encoded_bytes() -> usize {
    usize::try_from(MAX_ATTACHMENT_BYTES).map_or(usize::MAX, |bytes| bytes.div_ceil(3) * 4)
}

#[derive(Debug, FromRow)]
struct ThreadRow {
    id: String,
    title: String,
    repo: String,
    cwd: String,
    worktree: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    options_json: String,
    permissions: String,
    session_id: Option<String>,
    parent_env: Option<String>,
    parent_id: Option<String>,
    bot: Option<String>,
    archived: i64,
    unread: i64,
    created_at: i64,
    updated_at: i64,
    #[sqlx(default)]
    running: i64,
    #[sqlx(default)]
    last_status: Option<String>,
}

impl ThreadRow {
    fn status(&self) -> ThreadStatus {
        if self.running != 0 {
            ThreadStatus::Working
        } else if matches!(self.last_status.as_deref(), Some("failed")) {
            ThreadStatus::Error
        } else {
            ThreadStatus::Idle
        }
    }

    fn into_summary(self) -> Result<ThreadSummary, StoreError> {
        let status = self.status();
        let id = parse_thread_id(&self.id)?;
        let parent = parse_parent(self.parent_env, self.parent_id)?;
        Ok(ThreadSummary {
            id,
            title: self.title,
            repo: self.repo,
            cwd: self.cwd,
            worktree: self.worktree,
            harness: self.harness,
            model: self.model,
            parent,
            bot: self.bot,
            archived: self.archived != 0,
            unread: self.unread != 0,
            status,
            updated_at: self.updated_at,
        })
    }

    fn into_stored(self) -> Result<StoredThread, StoreError> {
        let options = serde_json::from_str(&self.options_json)?;
        let permissions = enum_from_sql(&self.permissions)?;
        let session_id = self.session_id.clone();
        let created_at = self.created_at;
        let summary = self.into_summary()?;
        Ok(StoredThread {
            summary,
            options,
            permissions,
            session_id,
            created_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct TurnRow {
    seq: i64,
    id: String,
    thread_id: String,
    status: String,
    prompt_json: String,
    origin: String,
    reply_to: Option<String>,
    error: Option<String>,
    usage_json: Option<String>,
    created_at: i64,
    ended_at: Option<i64>,
}

impl TurnRow {
    fn into_summary(self) -> Result<TurnSummary, StoreError> {
        let id = parse_turn_id(&self.id)?;
        let thread_id = parse_thread_id(&self.thread_id)?;
        let prompt: Prompt = serde_json::from_str(&self.prompt_json)?;
        let origin: TurnOrigin = enum_from_sql(&self.origin)?;
        let usage = self
            .usage_json
            .as_deref()
            .map(serde_json::from_str::<Usage>)
            .transpose()?;
        Ok(TurnSummary {
            id,
            thread_id,
            seq: self.seq,
            status: enum_from_sql(&self.status)?,
            prompt,
            origin,
            error: self.error,
            usage,
            created_at: self.created_at,
            ended_at: self.ended_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct EntryRow {
    seq: i64,
    id: String,
    thread_id: String,
    turn_id: Option<String>,
    data_json: String,
    created_at: i64,
}

impl EntryRow {
    fn into_entry(self) -> Result<Entry, StoreError> {
        let id = EntryId::parse(&self.id)
            .map_err(|error| StoreError::Corrupt(format!("entry id {:?}: {error}", self.id)))?;
        let thread_id = parse_thread_id(&self.thread_id)?;
        let turn_id = self.turn_id.as_deref().map(parse_turn_id).transpose()?;
        let data: EntryData = serde_json::from_str(&self.data_json)?;
        Ok(Entry {
            seq: self.seq,
            id,
            thread_id,
            turn_id,
            data,
            created_at: self.created_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct EntryStamp {
    seq: i64,
    created_at: i64,
}

#[derive(Debug, FromRow)]
struct AttachmentRow {
    mime: String,
    name: String,
    data: Vec<u8>,
}

#[derive(Debug, FromRow)]
struct AttachmentRefRow {
    mime: String,
    name: String,
    size: i64,
}

#[derive(Debug, FromRow)]
struct SearchRow {
    id: String,
    seq: i64,
    thread_id: String,
    thread_title: String,
    created_at: i64,
    data_json: String,
}

impl SearchRow {
    fn into_hit(self) -> Result<SearchHit, StoreError> {
        let thread_id = parse_thread_id(&self.thread_id)?;
        let entry_id = EntryId::parse(&self.id)
            .map_err(|error| StoreError::Corrupt(format!("entry id {:?}: {error}", self.id)))?;
        let data: EntryData = serde_json::from_str(&self.data_json)?;
        let snippet = excerpt(&searchable_text(&data));
        Ok(SearchHit {
            thread_id,
            entry_id,
            entry_seq: self.seq,
            thread_title: self.thread_title,
            snippet,
            created_at: self.created_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct TimerRow {
    id: String,
    bot: String,
    due_at: i64,
    recurrence: Option<String>,
    prompt: String,
    reply_to: Option<String>,
}

impl TimerRow {
    fn into_timer(self) -> Result<Timer, StoreError> {
        let id = TimerId::parse(&self.id)
            .map_err(|error| StoreError::Corrupt(format!("timer id {:?}: {error}", self.id)))?;
        Ok(Timer {
            id,
            bot: self.bot,
            due_at: self.due_at,
            recurrence: self.recurrence,
            prompt: self.prompt,
            reply_to: self.reply_to,
        })
    }
}

#[derive(Debug, FromRow)]
struct ChildRow {
    parent_id: String,
    env: String,
    child_id: String,
    dedup_key: Option<String>,
    title: String,
    created_at: i64,
}

impl ChildRow {
    fn into_link(self) -> Result<ChildLink, StoreError> {
        let parent_id = parse_thread_id(&self.parent_id)?;
        let child_id = parse_thread_id(&self.child_id)?;
        Ok(ChildLink {
            parent_id,
            child: ThreadRef {
                env: self.env,
                thread_id: child_id,
            },
            dedup_key: self.dedup_key,
            title: self.title,
            created_at: self.created_at,
        })
    }
}

fn parse_thread_id(value: &str) -> Result<ThreadId, StoreError> {
    ThreadId::parse(value)
        .map_err(|error| StoreError::Corrupt(format!("thread id {value:?}: {error}")))
}

fn parse_parent(
    parent_env: Option<String>,
    parent_id: Option<String>,
) -> Result<Option<ThreadRef>, StoreError> {
    match (parent_env, parent_id) {
        (Some(env), Some(parent_id)) => Ok(Some(ThreadRef {
            env,
            thread_id: parse_thread_id(&parent_id)?,
        })),
        (None, None) => Ok(None),
        _ => Err(StoreError::Corrupt(
            "thread parent reference is incomplete".to_owned(),
        )),
    }
}

fn parse_turn_id(value: &str) -> Result<TurnId, StoreError> {
    TurnId::parse(value).map_err(|error| StoreError::Corrupt(format!("turn id {value:?}: {error}")))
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

fn remember_attachments(data: &EntryData, into: &mut Vec<String>) {
    let EntryData::Prompt { attachments, .. } = data else {
        return;
    };
    for attachment in attachments {
        if !into.contains(&attachment.digest) {
            into.push(attachment.digest.clone());
        }
    }
}

fn seed_line(data: &EntryData) -> Option<String> {
    match data {
        EntryData::Prompt { text, .. } => Some(format!("user: {text}")),
        EntryData::Text { text } => Some(format!("assistant: {text}")),
        EntryData::Compaction { summary } => Some(format!("compaction: {summary}")),
        EntryData::Error { message } => Some(format!("error: {message}")),
        EntryData::TaskResult {
            title,
            status,
            summary,
            ..
        } => Some(format!("task {title} ({status:?}): {summary}")),
        EntryData::Thought { .. } | EntryData::Tool(_) => None,
    }
}

fn searchable_text(data: &EntryData) -> String {
    match data {
        EntryData::Prompt { text, .. } | EntryData::Text { text } | EntryData::Thought { text } => {
            text.clone()
        }
        EntryData::Tool(call) => {
            let fields = [
                Some(call.title.as_str()),
                call.command.as_deref(),
                call.path.as_deref(),
                call.output.as_deref(),
            ];
            let diff = call.diff.as_ref().map(|diff| {
                [
                    diff.path.as_str(),
                    diff.old_text.as_str(),
                    diff.new_text.as_str(),
                ]
            });
            fields
                .into_iter()
                .flatten()
                .chain(diff.into_iter().flatten())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        EntryData::Error { message } => message.clone(),
        EntryData::Compaction { summary } => summary.clone(),
        EntryData::TaskResult { title, summary, .. } => format!("{title}\n{summary}"),
    }
}

fn search_text(data: &EntryData) -> Option<String> {
    let sanitized = searchable_text(data).replace(['\0', '\u{1}', '\u{2}'], " ");
    (!sanitized.trim().is_empty()).then_some(sanitized)
}

fn search_terms(query: &str) -> Vec<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Bounded best-effort excerpt of an entry's searchable text.
///
/// Contentless FTS5 tables cannot return matched text via `snippet()`, so this
/// flattens control characters and keeps a leading window without re-tokenizing
/// the query. Matches past the window intentionally keep the leading excerpt.
fn excerpt(text: &str) -> String {
    const MAX_CHARS: usize = 160;
    let flattened: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut excerpt: String = flattened.chars().take(MAX_CHARS).collect();
    if flattened.chars().nth(MAX_CHARS).is_some() {
        excerpt.push('…');
    }
    excerpt
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
