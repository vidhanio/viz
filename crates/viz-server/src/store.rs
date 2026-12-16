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
    MAX_ATTACHMENT_BYTES, OptionValue, Patch, Prompt, SearchHit, ThreadId, ThreadRef, ThreadStatus,
    ThreadSummary, Timer, TimerId, TurnId, TurnOrigin, TurnStatus, TurnSummary, Usage,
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
    pub session_id: Option<String>,
    pub created_at: i64,
}

/// Patch for updating thread metadata, mirroring `ThreadUpdate` plus the
/// persisted session id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadPatch {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub unread: Option<bool>,
    pub harness: Patch<String>,
    pub model: Patch<String>,
    pub options: Option<BTreeMap<String, OptionValue>>,
    pub session_id: Patch<String>,
}

/// One page of transcript entries and the turn summaries they reference.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryPage {
    pub entries: Vec<Entry>,
    pub turns: Vec<TurnSummary>,
    pub has_more: bool,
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
        let options_json = serde_json::to_string(&thread.options)?;
        let parent_env = thread.parent.as_ref().map(|parent| parent.env.as_str());
        let parent_id = thread
            .parent
            .as_ref()
            .map(|parent| parent.thread_id.as_str());
        let now = now_ms();
        let thread = sqlx::query_as::<_, ThreadRow>(
            "INSERT INTO threads
             (id, title, repo, cwd, worktree, harness, model, options_json, session_id,
              parent_env, parent_id, bot, archived, unread, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13, ?14)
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
        .bind(thread.session_id.as_deref())
        .bind(parent_env)
        .bind(parent_id)
        .bind(thread.bot.as_deref())
        .bind(now)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        thread.into_stored()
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
    pub async fn update_thread(
        &self,
        id: ThreadId,
        patch: ThreadPatch,
    ) -> Result<StoredThread, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_thread_rows(&mut tx, id.as_str()).await? else {
            return Err(StoreError::NoThread(id));
        };
        let title = patch.title.unwrap_or(current.title);
        let archived = patch.archived.unwrap_or(current.archived != 0);
        let unread = patch.unread.unwrap_or(current.unread != 0);
        let harness = apply_patch(current.harness, patch.harness);
        let model = apply_patch(current.model, patch.model);
        let session_id = apply_patch(current.session_id, patch.session_id);
        let options_json = match patch.options {
            Some(options) => serde_json::to_string(&options)?,
            None => current.options_json,
        };
        sqlx::query(
            "UPDATE threads SET title = ?1, harness = ?2, model = ?3, options_json = ?4,
             session_id = ?5, archived = ?6, unread = ?7,
             updated_at = CASE
                 WHEN title IS NOT ?1 OR harness IS NOT ?2 OR model IS NOT ?3
                   OR options_json IS NOT ?4 OR session_id IS NOT ?5 OR archived IS NOT ?6
                 THEN ?8 ELSE updated_at
             END
             WHERE id = ?9",
        )
        .bind(&title)
        .bind(harness.as_deref())
        .bind(model.as_deref())
        .bind(&options_json)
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
        Ok(stored)
    }

    /// Permanently deletes a thread and everything cascading from it.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_thread(&self, id: ThreadId) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM threads WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Moves a thread to a new working directory and derived repository key.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database or decoding failure.
    pub async fn move_thread(
        &self,
        id: ThreadId,
        cwd: &str,
        repo: &str,
    ) -> Result<StoredThread, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result =
            sqlx::query("UPDATE threads SET cwd = ?1, repo = ?2, updated_at = ?3 WHERE id = ?4")
                .bind(cwd)
                .bind(repo)
                .bind(now_ms())
                .bind(id.as_str())
                .execute(&mut *tx)
                .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NoThread(id));
        }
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
        let prompt_json = serde_json::to_string(&prompt)?;
        let turn_id = TurnId::new();
        let created_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if touch_thread(&mut tx, thread_id.as_str(), created_at).await? == 0 {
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
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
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

    /// Cancels a queued turn of `thread_id` before it starts executing.
    /// # Errors
    /// Returns [`StoreError::NoTurn`] when `id` is not a turn of `thread_id`,
    /// [`StoreError::Invalid`] when the turn is not queued, or another
    /// [`StoreError`] on database failure.
    pub async fn cancel_queued_turn(
        &self,
        thread_id: ThreadId,
        id: TurnId,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM turns WHERE id = ?1 AND thread_id = ?2")
                .bind(id.as_str())
                .bind(thread_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        match status.as_deref() {
            None => return Err(StoreError::NoTurn(id)),
            Some("queued") => {}
            Some(status) => {
                return Err(StoreError::Invalid(format!(
                    "turn {id} is {status}, not queued"
                )));
            }
        }
        let now = now_ms();
        sqlx::query("UPDATE turns SET status = 'cancelled', ended_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        let _ = touch_thread(&mut tx, thread_id.as_str(), now).await?;
        tx.commit().await?;
        Ok(())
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
        let data_json = serde_json::to_string(&data)?;
        let text = search_text(&data);
        let turn_key = turn_id.as_ref().map(TurnId::as_str);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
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
        .fetch_optional(&mut *tx)
        .await?;
        let Some(stamp) = row else {
            return Err(StoreError::Invalid(format!(
                "entry {id} conflicts with its thread or turn ownership"
            )));
        };
        replace_entry_fts(&mut tx, stamp.seq, text.as_deref()).await?;
        tx.commit().await?;
        Ok(Entry {
            seq: stamp.seq,
            id,
            thread_id,
            turn_id,
            data,
            created_at: stamp.created_at,
        })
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

    /// Stores an attachment for a thread and returns its content reference.
    /// The first metadata stored for a thread and digest wins.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when the payload is invalid base64 or
    /// exceeds [`MAX_ATTACHMENT_BYTES`], or another [`StoreError`] on database
    /// failure.
    pub async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError> {
        if input.data_base64.len() > max_attachment_encoded_bytes() {
            return Err(attachment_too_large());
        }
        let bytes = STANDARD
            .decode(&input.data_base64)
            .map_err(|error| StoreError::Invalid(format!("invalid attachment base64: {error}")))?;
        let size = u64::try_from(bytes.len())
            .map_err(|_error| StoreError::Invalid("attachment size overflow".to_owned()))?;
        if size > MAX_ATTACHMENT_BYTES {
            return Err(attachment_too_large());
        }
        let digest = hex::encode(Sha256::digest(&bytes));
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO attachments (thread_id, digest, mime, name, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(thread_id.as_str())
        .bind(&digest)
        .bind(&input.mime)
        .bind(&input.name)
        .bind(&bytes)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query_as::<_, AttachmentRefRow>(
            "SELECT mime, name, length(data) AS size FROM attachments
             WHERE thread_id = ?1 AND digest = ?2",
        )
        .bind(thread_id.as_str())
        .bind(&digest)
        .fetch_one(&self.pool)
        .await?;
        Ok(AttachmentRef {
            digest,
            name: row.name,
            mime: row.mime,
            size: u64::try_from(row.size)
                .map_err(|_error| StoreError::Corrupt("attachment size is negative".to_owned()))?,
        })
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

    /// Adds a timer row.
    ///
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn add_timer(&self, timer: Timer) -> Result<Timer, StoreError> {
        sqlx::query(
            "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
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
}

macro_rules! thread_row_select {
    ($tail:literal) => {
        concat!(
            "SELECT t.*, ",
            "EXISTS (SELECT 1 FROM turns r WHERE r.thread_id = t.id AND r.status = 'running') AS running, ",
            "(SELECT r.status FROM turns r WHERE r.thread_id = t.id ",
            "AND r.status IN ('completed', 'failed', 'cancelled', 'interrupted') ",
            "ORDER BY r.seq DESC LIMIT 1) AS last_status FROM threads t ",
            $tail
        )
    };
}

const THREAD_BY_ID_SQL: &str = thread_row_select!("WHERE t.id = ?1");
const LIST_THREADS_SQL: &str = thread_row_select!("ORDER BY t.updated_at DESC, t.id ASC");
const THREAD_METADATA_BY_ID_SQL: &str = "SELECT * FROM threads WHERE id = ?1";

fn apply_patch(current: Option<String>, patch: Patch<String>) -> Option<String> {
    match patch {
        Patch::Unchanged => current,
        Patch::Clear => None,
        Patch::Set(value) => Some(value),
    }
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
        let session_id = self.session_id.clone();
        let created_at = self.created_at;
        let summary = self.into_summary()?;
        Ok(StoredThread {
            summary,
            options,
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
