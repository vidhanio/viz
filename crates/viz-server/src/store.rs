//! Durable SQLite storage for the viz server.
//!
//! One `sqlx` pool over one WAL SQLite database. Queries use runtime `sqlx`
//! calls so no compile-time query metadata or database URL is required.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use sqlx::{
    FromRow, QueryBuilder, Sqlite, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, Entry, EntryCursor, EntryData, EntryId,
    OptionValue, Patch, Project, Prompt, SearchHit, ThreadId, ThreadRef, ThreadStatus,
    ThreadSummary, Timer, TimerId, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, Usage,
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTIONS: u32 = 4;

/// Failure from a [`Store`] operation.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The database file could not be opened.
    #[error("opening SQLite database at {path}")]
    Open {
        /// Database path that failed to open.
        path: PathBuf,
        /// Underlying `sqlx` failure.
        #[source]
        source: sqlx::Error,
    },
    /// The schema migrations could not be applied.
    #[error("applying SQLite migrations")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// A SQLite query failed.
    #[error("SQLite query failed")]
    Database(#[from] sqlx::Error),
    /// A stored JSON column could not be decoded or a value encoded.
    #[error("invalid stored JSON")]
    Json(#[from] serde_json::Error),
    /// A stored row violates an invariant of the domain types.
    #[error("corrupt stored record: {0}")]
    Corrupt(String),
    /// A thread lookup found no row.
    #[error("no thread {0}")]
    NoThread(ThreadId),
    /// A turn lookup found no row.
    #[error("no turn {0}")]
    NoTurn(TurnId),
    /// The operation is invalid for the requested input or state.
    #[error("invalid operation: {0}")]
    Invalid(String),
}

/// Input for creating a thread row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThread {
    /// Pre-minted thread identifier.
    pub id: ThreadId,
    /// Initial display title.
    pub title: String,
    /// Registered project path, if any.
    pub project: Option<String>,
    /// Working directory where the thread runs.
    pub cwd: String,
    /// Managed worktree path, if isolated.
    pub worktree: Option<String>,
    /// Selected harness identifier, if set.
    pub harness: Option<String>,
    /// Selected model identifier, if set.
    pub model: Option<String>,
    /// Desired session option overrides.
    pub options: BTreeMap<String, OptionValue>,
    /// Native ACP session to resume, if any.
    pub session_id: Option<String>,
    /// Parent thread reference when this is a subagent.
    pub parent: Option<ThreadRef>,
    /// Bot handle when this is a bot home thread.
    pub bot: Option<String>,
}

impl NewThread {
    /// Creates a new thread with fresh id, empty title, defaults, and empty
    /// options in `cwd`.
    #[must_use]
    pub fn new(cwd: impl Into<String>) -> Self {
        Self {
            id: ThreadId::new(),
            title: String::new(),
            project: None,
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
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::derive_partial_eq_without_eq,
    reason = "ThreadSummary carries f64 usage metrics"
)]
pub struct StoredThread {
    /// Protocol-facing summary including derived live status.
    pub summary: ThreadSummary,
    /// Desired session option overrides decoded from `options_json`.
    pub options: BTreeMap<String, OptionValue>,
    /// Native ACP session to resume, if any.
    pub session_id: Option<String>,
    /// Unix timestamp in milliseconds when the thread was created.
    pub created_at: i64,
}

/// Patch for updating thread metadata, mirroring `ThreadUpdate` plus the
/// persisted session id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadPatch {
    /// Replacement title (`None` leaves it unchanged).
    pub title: Option<String>,
    /// Replacement archive flag (`None` leaves it unchanged).
    pub archived: Option<bool>,
    /// Replacement unread flag (`None` leaves it unchanged).
    pub unread: Option<bool>,
    /// Patch for the selected harness identifier.
    pub harness: Patch<String>,
    /// Patch for the selected model identifier.
    pub model: Patch<String>,
    /// Replacement desired-options map (`None` leaves it unchanged).
    pub options: Option<BTreeMap<String, OptionValue>>,
    /// Patch for the native ACP session identifier.
    pub session_id: Patch<String>,
}

/// One page of transcript entries and the turn summaries they reference.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryPage {
    /// Entries ordered ascending by sequence number.
    pub entries: Vec<Entry>,
    /// Summaries for distinct turns referenced by `entries`, ordered by turn
    /// sequence.
    pub turns: Vec<TurnSummary>,
    /// Whether more entries exist beyond `entries` in the paging direction.
    pub has_more: bool,
}

/// Persisted subagent link owned by a parent thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLink {
    /// Parent thread that spawned the child.
    pub parent_id: ThreadId,
    /// Cross-environment child reference (`env` and `child_id`).
    pub child: ThreadRef,
    /// Optional idempotency key unique per parent.
    pub dedup_key: Option<String>,
    /// Display title of the child.
    pub title: String,
    /// Unix timestamp in milliseconds when the link was recorded.
    pub created_at: i64,
}

/// Input for scheduling a timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTimer {
    /// Owning bot handle.
    pub bot: String,
    /// Next trigger time as a Unix timestamp in milliseconds.
    pub due_at: i64,
    /// Optional cron expression for a recurring schedule.
    pub recurrence: Option<String>,
    /// Prompt delivered when the timer fires.
    pub prompt: String,
    /// Optional Discord channel identifier for replies.
    pub reply_to: Option<String>,
}

impl NewTimer {
    /// Creates a one-shot timer with no reply target.
    #[must_use]
    pub fn new(bot: impl Into<String>, due_at: i64, prompt: impl Into<String>) -> Self {
        Self {
            bot: bot.into(),
            due_at,
            recurrence: None,
            prompt: prompt.into(),
            reply_to: None,
        }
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
    ///
    /// # Errors
    ///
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

    /// Adds a project, or updates the name of the existing project at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn add_project(&self, path: &str, name: &str) -> Result<Project, StoreError> {
        let row = sqlx::query_as::<_, ProjectRow>(
            "INSERT INTO projects (path, name, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET name = excluded.name
             RETURNING path, name",
        )
        .bind(path)
        .bind(name)
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await?;
        Ok(row.into_project())
    }

    /// Removes the project at `path`, returning whether a row was deleted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn remove_project(&self, path: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM projects WHERE path = ?1")
            .bind(path)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists registered projects ordered by name and path.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn list_projects(&self) -> Result<Vec<Project>, StoreError> {
        let rows = sqlx::query_as::<_, ProjectRow>(
            "SELECT path, name FROM projects ORDER BY name ASC, path ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ProjectRow::into_project).collect())
    }

    /// Inserts a new thread row and returns its stored form.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if the insert violates a constraint or fails.
    pub async fn create_thread(&self, thread: NewThread) -> Result<StoredThread, StoreError> {
        let options_json = serde_json::to_string(&thread.options)?;
        let parent_env = thread.parent.as_ref().map(|parent| parent.env.as_str());
        let parent_id = thread
            .parent
            .as_ref()
            .map(|parent| parent.thread_id.as_str());
        let now = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO threads
             (id, title, project, cwd, worktree, harness, model, options_json, session_id,
              parent_env, parent_id, bot, archived, unread, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13, ?14)",
        )
        .bind(thread.id.as_str())
        .bind(&thread.title)
        .bind(thread.project.as_deref())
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
        .execute(&mut *tx)
        .await?;
        let row = fetch_thread(&mut tx, thread.id.as_str()).await?;
        tx.commit().await?;
        let row = row.ok_or_else(|| StoreError::Corrupt("inserted thread vanished".to_owned()))?;
        row.into_stored()
    }

    /// Fetches one thread by id, or `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn get_thread(&self, id: ThreadId) -> Result<Option<StoredThread>, StoreError> {
        let mut conn = self.pool.acquire().await?;
        let row = fetch_thread(&mut conn, id.as_str()).await?;
        row.map(ThreadRow::into_stored).transpose()
    }

    /// Lists all threads as summaries, most recently updated first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_threads(&self) -> Result<Vec<ThreadSummary>, StoreError> {
        let mut conn = self.pool.acquire().await?;
        let rows = fetch_threads(&mut conn, None).await?;
        rows.into_iter()
            .map(ThreadRow::into_summary)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Applies a metadata patch to a thread and returns its updated record.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database or encoding failure.
    pub async fn update_thread(
        &self,
        id: ThreadId,
        patch: ThreadPatch,
    ) -> Result<StoredThread, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = fetch_thread(&mut tx, id.as_str()).await?;
        let Some(row) = row else {
            return Err(StoreError::NoThread(id));
        };
        let title = patch.title.unwrap_or(row.title);
        let archived = patch.archived.unwrap_or(row.archived != 0);
        let unread = patch.unread.unwrap_or(row.unread != 0);
        let harness = apply_patch(row.harness, patch.harness);
        let model = apply_patch(row.model, patch.model);
        let session_id = apply_patch(row.session_id, patch.session_id);
        let options_json = match patch.options {
            Some(options) => serde_json::to_string(&options)?,
            None => row.options_json,
        };
        let now = now_ms();
        sqlx::query(
            "UPDATE threads SET title = ?1, harness = ?2, model = ?3, options_json = ?4,
             session_id = ?5, archived = ?6, unread = ?7, updated_at = ?8 WHERE id = ?9",
        )
        .bind(&title)
        .bind(harness.as_deref())
        .bind(model.as_deref())
        .bind(&options_json)
        .bind(session_id.as_deref())
        .bind(i64::from(archived))
        .bind(i64::from(unread))
        .bind(now)
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        let updated = fetch_thread(&mut tx, id.as_str()).await?;
        tx.commit().await?;
        let updated =
            updated.ok_or_else(|| StoreError::Corrupt("updated thread vanished".to_owned()))?;
        updated.into_stored()
    }

    /// Sets a thread's archive flag.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database failure.
    pub async fn archive_thread(
        &self,
        id: ThreadId,
        archived: bool,
    ) -> Result<StoredThread, StoreError> {
        self.update_thread(
            id,
            ThreadPatch {
                archived: Some(archived),
                ..ThreadPatch::default()
            },
        )
        .await
    }

    /// Permanently deletes a thread and everything cascading from it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_thread(&self, id: ThreadId) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM threads WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Moves a thread to a new working directory and optional project.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database or decoding failure.
    pub async fn move_thread(
        &self,
        id: ThreadId,
        cwd: &str,
        project: Option<&str>,
    ) -> Result<StoredThread, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = now_ms();
        let result =
            sqlx::query("UPDATE threads SET cwd = ?1, project = ?2, updated_at = ?3 WHERE id = ?4")
                .bind(cwd)
                .bind(project)
                .bind(now)
                .bind(id.as_str())
                .execute(&mut *tx)
                .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NoThread(id));
        }
        let row = fetch_thread(&mut tx, id.as_str()).await?;
        tx.commit().await?;
        let row = row.ok_or_else(|| StoreError::Corrupt("moved thread vanished".to_owned()))?;
        row.into_stored()
    }

    /// Queues a turn on `thread_id` and returns its summary.
    ///
    /// # Errors
    ///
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
        if !thread_exists(&mut tx, thread_id.as_str()).await? {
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
        .bind(turn_origin_text(origin))
        .bind(reply_to)
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await?;
        touch_thread(&mut tx, thread_id.as_str(), created_at).await?;
        tx.commit().await?;
        Ok(TurnSummary {
            id: turn_id,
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
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn start_next_turn(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<TurnSummary>, StoreError> {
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
             RETURNING seq, id, thread_id, status, prompt_json, origin, error, usage_json,
                       created_at, ended_at",
        )
        .bind(thread_id.as_str())
        .bind(thread_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        row.map(TurnRow::into_summary).transpose()
    }

    /// Finishes a running turn with a terminal outcome, optional error, and
    /// usage metrics.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NoTurn`] when the turn does not exist,
    /// [`StoreError::Invalid`] when the turn is not running or the error does
    /// not match the outcome, or another [`StoreError`] on database failure.
    pub async fn finish_turn(
        &self,
        id: TurnId,
        outcome: TurnOutcome,
        error: Option<&str>,
        usage: Option<&Usage>,
    ) -> Result<TurnSummary, StoreError> {
        validate_finish(outcome, error)?;
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let ended_at = now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query_as::<_, TurnRow>(
            "UPDATE turns SET status = ?1, error = ?2, usage_json = ?3, ended_at = ?4
             WHERE id = ?5 AND status = 'running'
             RETURNING seq, id, thread_id, status, prompt_json, origin, error, usage_json,
                       created_at, ended_at",
        )
        .bind(turn_status_text(outcome.status()))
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
        touch_thread(&mut tx, thread_id.as_str(), ended_at).await?;
        let summary = row.into_summary()?;
        tx.commit().await?;
        Ok(summary)
    }

    /// Lists every turn of a thread ordered ascending by sequence number.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_turns(&self, thread_id: ThreadId) -> Result<Vec<TurnSummary>, StoreError> {
        let rows = sqlx::query_as::<_, TurnRow>(
            "SELECT seq, id, thread_id, status, prompt_json, origin, error, usage_json,
                    created_at, ended_at
             FROM turns WHERE thread_id = ?1 ORDER BY seq ASC",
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
    ///
    /// # Errors
    ///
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
    ///
    /// Updating an existing id keeps its original `seq` and `created_at`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `id` belongs to another thread, or
    /// another [`StoreError`] on database or encoding failure.
    pub async fn upsert_entry(
        &self,
        thread_id: ThreadId,
        id: EntryId,
        turn_id: Option<TurnId>,
        data: EntryData,
    ) -> Result<Entry, StoreError> {
        let input = EntryInput {
            kind: entry_kind(&data),
            data_json: serde_json::to_string(&data)?,
            text: search_text(&data),
            thread_id,
            id,
            turn_id,
            data,
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing = sqlx::query_as::<_, EntryRow>(
            "SELECT seq, id, thread_id, turn_id, data_json, created_at
             FROM entries WHERE id = ?1",
        )
        .bind(input.id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let entry = match existing {
            Some(existing) => update_entry(&mut tx, input, existing).await?,
            None => insert_entry(&mut tx, input).await?,
        };
        tx.commit().await?;
        Ok(entry)
    }

    /// Reads one page of a thread's transcript with its referenced turn
    /// summaries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn read_entries(
        &self,
        thread_id: ThreadId,
        cursor: EntryCursor,
        limit: u32,
    ) -> Result<EntryPage, StoreError> {
        let limit = usize::try_from(limit)
            .map_err(|_error| StoreError::Invalid("page limit is too large".to_owned()))?;
        let mut tx = self.pool.begin().await?;
        let (entries, has_more) = match cursor {
            EntryCursor::Latest => {
                fetch_back_page(&mut tx, thread_id.as_str(), None, limit).await?
            }
            EntryCursor::Before { seq } => {
                fetch_back_page(&mut tx, thread_id.as_str(), Some(seq), limit).await?
            }
            EntryCursor::After { seq } => {
                fetch_forward_page(&mut tx, thread_id.as_str(), seq, limit).await?
            }
        };
        let turns = fetch_turns_for(&mut tx, &entries).await?;
        tx.commit().await?;
        Ok(EntryPage {
            entries,
            turns,
            has_more,
        })
    }

    /// Searches indexed transcript entries with FTS5.
    ///
    /// Query words are matched as quoted FTS terms; punctuation separates
    /// terms rather than becoming FTS syntax.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn search(
        &self,
        query: &str,
        thread_id: Option<ThreadId>,
        limit: u32,
    ) -> Result<Vec<SearchHit>, StoreError> {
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
            .map(|row| row.into_hit(&terms))
            .collect::<Result<Vec<_>, _>>()
    }

    /// Stores an attachment for a thread and returns its content reference.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when the base64 payload is invalid, or
    /// another [`StoreError`] on database failure.
    pub async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError> {
        let bytes = STANDARD
            .decode(&input.data_base64)
            .map_err(|error| StoreError::Invalid(format!("invalid attachment base64: {error}")))?;
        let digest = hex::encode(Sha256::digest(&bytes));
        sqlx::query(
            "INSERT INTO attachments (thread_id, digest, mime, name, data)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(thread_id, digest) DO UPDATE SET
                 mime = excluded.mime, name = excluded.name, data = excluded.data",
        )
        .bind(thread_id.as_str())
        .bind(&digest)
        .bind(&input.mime)
        .bind(&input.name)
        .bind(&bytes)
        .execute(&self.pool)
        .await?;
        let size = u64::try_from(bytes.len())
            .map_err(|_error| StoreError::Invalid("attachment size overflow".to_owned()))?;
        Ok(AttachmentRef {
            digest,
            name: input.name.clone(),
            mime: input.mime.clone(),
            size,
        })
    }

    /// Reads a stored attachment payload for a thread.
    ///
    /// # Errors
    ///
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
        row.map(|row| {
            let size = u64::try_from(row.data.len())
                .map_err(|_error| StoreError::Corrupt("attachment size overflow".to_owned()))?;
            Ok(AttachmentData {
                digest: digest.to_owned(),
                name: row.name,
                mime: row.mime,
                size,
                data_base64: STANDARD.encode(row.data),
            })
        })
        .transpose()
    }

    /// Adds a one-shot or recurring timer with a fresh id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn add_timer(&self, timer: NewTimer) -> Result<Timer, StoreError> {
        let id = TimerId::new();
        sqlx::query(
            "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(id.as_str())
        .bind(&timer.bot)
        .bind(timer.due_at)
        .bind(timer.recurrence.as_deref())
        .bind(&timer.prompt)
        .bind(timer.reply_to.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(Timer {
            id,
            bot: timer.bot,
            due_at: timer.due_at,
            recurrence: timer.recurrence,
            prompt: timer.prompt,
            reply_to: timer.reply_to,
        })
    }

    /// Lists timers ordered by due time, optionally filtered to one bot.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_timers(&self, bot: Option<&str>) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as::<_, TimerRow>(
            "SELECT id, bot, due_at, recurrence, prompt, reply_to
             FROM timers WHERE (?1 IS NULL OR bot = ?2) ORDER BY due_at ASC, id ASC",
        )
        .bind(bot)
        .bind(bot)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Deletes a timer, returning whether a row was removed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_timer(&self, id: TimerId) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM timers WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists timers due at or before `now_ms`, ordered by due time.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn due_timers(&self, now_ms: i64) -> Result<Vec<Timer>, StoreError> {
        let rows = sqlx::query_as::<_, TimerRow>(
            "SELECT id, bot, due_at, recurrence, prompt, reply_to
             FROM timers WHERE due_at <= ?1 ORDER BY due_at ASC, id ASC",
        )
        .bind(now_ms)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(TimerRow::into_timer).collect()
    }

    /// Records a subagent link, returning the existing row when
    /// `dedup_key` was already used by this parent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn add_child(
        &self,
        parent_id: ThreadId,
        child: ThreadRef,
        dedup_key: Option<&str>,
        title: &str,
    ) -> Result<ChildLink, StoreError> {
        if let Some(key) = dedup_key
            && let Some(existing) =
                fetch_child_by_dedup(&self.pool, parent_id.as_str(), key).await?
        {
            return existing.into_link();
        }
        let created_at = now_ms();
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
        .execute(&self.pool)
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(ChildLink {
                parent_id,
                child,
                dedup_key: dedup_key.map(str::to_owned),
                title: title.to_owned(),
                created_at,
            });
        }
        let existing = match dedup_key {
            Some(key) => fetch_child_by_dedup(&self.pool, parent_id.as_str(), key).await?,
            None => None,
        };
        let existing = match existing {
            Some(existing) => Some(existing),
            None => fetch_child_by_primary(&self.pool, parent_id.as_str(), &child).await?,
        };
        let existing = existing
            .ok_or_else(|| StoreError::Corrupt("conflicting child link vanished".to_owned()))?;
        existing.into_link()
    }

    /// Lists subagent links owned by `parent_id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn list_children(&self, parent_id: ThreadId) -> Result<Vec<ChildLink>, StoreError> {
        let rows = sqlx::query_as::<_, ChildRow>(
            "SELECT parent_id, env, child_id, dedup_key, title, created_at
             FROM children WHERE parent_id = ?1
             ORDER BY created_at ASC, env ASC, child_id ASC",
        )
        .bind(parent_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(ChildRow::into_link).collect()
    }
}

struct EntryInput {
    thread_id: ThreadId,
    id: EntryId,
    turn_id: Option<TurnId>,
    kind: &'static str,
    data_json: String,
    data: EntryData,
    text: Option<String>,
}

async fn update_entry(
    conn: &mut SqliteConnection,
    input: EntryInput,
    existing: EntryRow,
) -> Result<Entry, StoreError> {
    if existing.thread_id.as_str() != input.thread_id.as_str() {
        return Err(StoreError::Invalid(format!(
            "entry {} belongs to another thread",
            input.id
        )));
    }
    let old_data: EntryData = serde_json::from_str(&existing.data_json)?;
    let old_text = search_text(&old_data);
    let turn_key = input.turn_id.as_ref().map(TurnId::as_str);
    sqlx::query("UPDATE entries SET turn_id = ?1, kind = ?2, data_json = ?3 WHERE id = ?4")
        .bind(turn_key)
        .bind(input.kind)
        .bind(&input.data_json)
        .bind(input.id.as_str())
        .execute(&mut *conn)
        .await?;
    sync_entry_fts(
        conn,
        existing.seq,
        &existing.thread_id,
        old_text.as_deref(),
        input.text.as_deref(),
    )
    .await?;
    Ok(Entry {
        seq: existing.seq,
        id: input.id,
        thread_id: input.thread_id,
        turn_id: input.turn_id,
        data: input.data,
        created_at: existing.created_at,
    })
}

async fn insert_entry(conn: &mut SqliteConnection, input: EntryInput) -> Result<Entry, StoreError> {
    let created_at = now_ms();
    let turn_key = input.turn_id.as_ref().map(TurnId::as_str);
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO entries (id, thread_id, turn_id, kind, data_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING seq",
    )
    .bind(input.id.as_str())
    .bind(input.thread_id.as_str())
    .bind(turn_key)
    .bind(input.kind)
    .bind(&input.data_json)
    .bind(created_at)
    .fetch_one(&mut *conn)
    .await?;
    if let Some(text) = input.text.as_deref() {
        insert_fts(conn, seq, text, input.thread_id.as_str()).await?;
    }
    Ok(Entry {
        seq,
        id: input.id,
        thread_id: input.thread_id,
        turn_id: input.turn_id,
        data: input.data,
        created_at,
    })
}

const THREAD_SELECT: &str = "
SELECT t.id, t.title, t.project, t.cwd, t.worktree, t.harness, t.model, t.options_json,
       t.session_id, t.parent_env, t.parent_id, t.bot, t.archived, t.unread,
       t.created_at, t.updated_at,
       EXISTS (
           SELECT 1 FROM turns r WHERE r.thread_id = t.id AND r.status = 'running'
       ) AS running,
       (
           SELECT r.status FROM turns r
           WHERE r.thread_id = t.id
             AND r.status IN ('completed', 'failed', 'cancelled', 'interrupted')
           ORDER BY r.seq DESC LIMIT 1
       ) AS last_status
FROM threads t
WHERE (?1 IS NULL OR t.id = ?2)
ORDER BY t.updated_at DESC, t.id ASC";

async fn fetch_thread(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<ThreadRow>, StoreError> {
    let rows = fetch_threads(conn, Some(id)).await?;
    Ok(rows.into_iter().next())
}

async fn fetch_threads(
    conn: &mut SqliteConnection,
    id: Option<&str>,
) -> Result<Vec<ThreadRow>, StoreError> {
    sqlx::query_as::<_, ThreadRow>(THREAD_SELECT)
        .bind(id)
        .bind(id)
        .fetch_all(&mut *conn)
        .await
        .map_err(StoreError::from)
}

async fn thread_exists(conn: &mut SqliteConnection, id: &str) -> Result<bool, StoreError> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM threads WHERE id = ?1)")
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(StoreError::from)
}

async fn touch_thread(conn: &mut SqliteConnection, id: &str, at: i64) -> Result<(), StoreError> {
    sqlx::query("UPDATE threads SET updated_at = ?1 WHERE id = ?2")
        .bind(at)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn fetch_back_page(
    conn: &mut SqliteConnection,
    thread_id: &str,
    before: Option<i64>,
    limit: usize,
) -> Result<(Vec<Entry>, bool), StoreError> {
    let fetch_limit = i64::try_from(limit)
        .map_err(|_error| StoreError::Invalid("page limit is too large".to_owned()))?
        .saturating_add(1);
    let rows = sqlx::query_as::<_, EntryRow>(
        "SELECT seq, id, thread_id, turn_id, data_json, created_at
         FROM entries
         WHERE thread_id = ?1 AND (?2 IS NULL OR seq < ?2)
         ORDER BY seq DESC LIMIT ?3",
    )
    .bind(thread_id)
    .bind(before)
    .bind(fetch_limit)
    .fetch_all(&mut *conn)
    .await?;
    let mut entries = rows
        .into_iter()
        .map(EntryRow::into_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = entries.len() > limit;
    entries.truncate(limit);
    entries.reverse();
    Ok((entries, has_more))
}

async fn fetch_forward_page(
    conn: &mut SqliteConnection,
    thread_id: &str,
    after: i64,
    limit: usize,
) -> Result<(Vec<Entry>, bool), StoreError> {
    let fetch_limit = i64::try_from(limit)
        .map_err(|_error| StoreError::Invalid("page limit is too large".to_owned()))?
        .saturating_add(1);
    let rows = sqlx::query_as::<_, EntryRow>(
        "SELECT seq, id, thread_id, turn_id, data_json, created_at
         FROM entries
         WHERE thread_id = ?1 AND seq > ?2
         ORDER BY seq ASC LIMIT ?3",
    )
    .bind(thread_id)
    .bind(after)
    .bind(fetch_limit)
    .fetch_all(&mut *conn)
    .await?;
    let mut entries = rows
        .into_iter()
        .map(EntryRow::into_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = entries.len() > limit;
    entries.truncate(limit);
    Ok((entries, has_more))
}

async fn fetch_turns_for(
    conn: &mut SqliteConnection,
    entries: &[Entry],
) -> Result<Vec<TurnSummary>, StoreError> {
    let turn_ids: BTreeSet<TurnId> = entries
        .iter()
        .filter_map(|entry| entry.turn_id.clone())
        .collect();
    if turn_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder = QueryBuilder::<Sqlite>::new(
        "SELECT seq, id, thread_id, status, prompt_json, origin, error, usage_json,
                created_at, ended_at
         FROM turns WHERE id IN (",
    );
    let mut separated = builder.separated(", ");
    for turn_id in &turn_ids {
        separated.push_bind(turn_id.as_str());
    }
    separated.push_unseparated(") ORDER BY seq ASC");
    let rows = builder
        .build_query_as::<TurnRow>()
        .fetch_all(&mut *conn)
        .await?;
    rows.into_iter()
        .map(TurnRow::into_summary)
        .collect::<Result<Vec<_>, _>>()
}

async fn insert_fts(
    conn: &mut SqliteConnection,
    seq: i64,
    text: &str,
    thread_id: &str,
) -> Result<(), StoreError> {
    sqlx::query("INSERT INTO entries_fts (rowid, text, thread_id) VALUES (?1, ?2, ?3)")
        .bind(seq)
        .bind(text)
        .bind(thread_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn sync_entry_fts(
    conn: &mut SqliteConnection,
    seq: i64,
    thread_id: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<(), StoreError> {
    if old == new {
        return Ok(());
    }
    if let Some(old) = old {
        sqlx::query(
            "INSERT INTO entries_fts (entries_fts, rowid, text, thread_id)
             VALUES ('delete', ?1, ?2, ?3)",
        )
        .bind(seq)
        .bind(old)
        .bind(thread_id)
        .execute(&mut *conn)
        .await?;
    }
    if let Some(new) = new {
        insert_fts(conn, seq, new, thread_id).await?;
    }
    Ok(())
}

async fn fetch_child_by_dedup(
    pool: &SqlitePool,
    parent_id: &str,
    key: &str,
) -> Result<Option<ChildRow>, StoreError> {
    sqlx::query_as::<_, ChildRow>(
        "SELECT parent_id, env, child_id, dedup_key, title, created_at
         FROM children WHERE parent_id = ?1 AND dedup_key = ?2",
    )
    .bind(parent_id)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(StoreError::from)
}

async fn fetch_child_by_primary(
    pool: &SqlitePool,
    parent_id: &str,
    child: &ThreadRef,
) -> Result<Option<ChildRow>, StoreError> {
    sqlx::query_as::<_, ChildRow>(
        "SELECT parent_id, env, child_id, dedup_key, title, created_at
         FROM children WHERE parent_id = ?1 AND env = ?2 AND child_id = ?3",
    )
    .bind(parent_id)
    .bind(&child.env)
    .bind(child.thread_id.as_str())
    .fetch_optional(pool)
    .await
    .map_err(StoreError::from)
}

#[derive(Debug, FromRow)]
struct ProjectRow {
    path: String,
    name: String,
}

impl ProjectRow {
    fn into_project(self) -> Project {
        Project {
            path: self.path,
            name: self.name,
        }
    }
}

#[derive(Debug, FromRow)]
struct ThreadRow {
    id: String,
    title: String,
    project: Option<String>,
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
    running: i64,
    last_status: Option<String>,
}

impl ThreadRow {
    fn into_summary(self) -> Result<ThreadSummary, StoreError> {
        let id = parse_thread_id(&self.id)?;
        let parent = match (self.parent_env, self.parent_id) {
            (Some(env), Some(parent_id)) => Some(ThreadRef {
                env,
                thread_id: parse_thread_id(&parent_id)?,
            }),
            (None, None) => None,
            _ => {
                return Err(StoreError::Corrupt(
                    "thread parent reference is incomplete".to_owned(),
                ));
            }
        };
        let status = if self.running != 0 {
            ThreadStatus::Working
        } else if self.last_status.as_deref() == Some("failed") {
            ThreadStatus::Error
        } else {
            ThreadStatus::Idle
        };
        Ok(ThreadSummary {
            id,
            title: self.title,
            project: self.project,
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
        let options = serde_json::from_str::<BTreeMap<String, OptionValue>>(&self.options_json)?;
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
    error: Option<String>,
    usage_json: Option<String>,
    created_at: i64,
    ended_at: Option<i64>,
}

impl TurnRow {
    fn into_summary(self) -> Result<TurnSummary, StoreError> {
        let id = parse_turn_id(&self.id)?;
        let prompt: Prompt = serde_json::from_str(&self.prompt_json)?;
        let origin = parse_turn_origin(&self.origin)?;
        let usage = self
            .usage_json
            .as_deref()
            .map(serde_json::from_str::<Usage>)
            .transpose()?;
        Ok(TurnSummary {
            id,
            seq: self.seq,
            status: parse_turn_status(&self.status)?,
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
struct AttachmentRow {
    mime: String,
    name: String,
    data: Vec<u8>,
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
    fn into_hit(self, terms: &[String]) -> Result<SearchHit, StoreError> {
        let thread_id = parse_thread_id(&self.thread_id)?;
        let entry_id = EntryId::parse(&self.id)
            .map_err(|error| StoreError::Corrupt(format!("entry id {:?}: {error}", self.id)))?;
        let data: EntryData = serde_json::from_str(&self.data_json)?;
        let snippet = search_snippet(&searchable_text(&data), terms);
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

fn parse_thread_id(value: &str) -> Result<ThreadId, StoreError> {
    ThreadId::parse(value)
        .map_err(|error| StoreError::Corrupt(format!("thread id {value:?}: {error}")))
}

fn parse_turn_id(value: &str) -> Result<TurnId, StoreError> {
    TurnId::parse(value).map_err(|error| StoreError::Corrupt(format!("turn id {value:?}: {error}")))
}

const fn turn_status_text(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Queued => "queued",
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Interrupted => "interrupted",
    }
}

fn parse_turn_status(value: &str) -> Result<TurnStatus, StoreError> {
    match value {
        "queued" => Ok(TurnStatus::Queued),
        "running" => Ok(TurnStatus::Running),
        "completed" => Ok(TurnStatus::Completed),
        "failed" => Ok(TurnStatus::Failed),
        "cancelled" => Ok(TurnStatus::Cancelled),
        "interrupted" => Ok(TurnStatus::Interrupted),
        other => Err(StoreError::Corrupt(format!(
            "invalid turn status {other:?}"
        ))),
    }
}

const fn turn_origin_text(origin: TurnOrigin) -> &'static str {
    match origin {
        TurnOrigin::User => "user",
        TurnOrigin::Agent => "agent",
        TurnOrigin::Discord => "discord",
        TurnOrigin::Timer => "timer",
    }
}

fn parse_turn_origin(value: &str) -> Result<TurnOrigin, StoreError> {
    match value {
        "user" => Ok(TurnOrigin::User),
        "agent" => Ok(TurnOrigin::Agent),
        "discord" => Ok(TurnOrigin::Discord),
        "timer" => Ok(TurnOrigin::Timer),
        other => Err(StoreError::Corrupt(format!(
            "invalid turn origin {other:?}"
        ))),
    }
}

fn apply_patch(current: Option<String>, patch: Patch<String>) -> Option<String> {
    match patch {
        Patch::Unchanged => current,
        Patch::Clear => None,
        Patch::Set(value) => Some(value),
    }
}

fn validate_finish(outcome: TurnOutcome, error: Option<&str>) -> Result<(), StoreError> {
    match (outcome, error) {
        (TurnOutcome::Failed, None) => Err(StoreError::Invalid(
            "a failed turn requires an error".to_owned(),
        )),
        (outcome, Some(_)) if outcome != TurnOutcome::Failed => Err(StoreError::Invalid(
            "only a failed turn carries an error".to_owned(),
        )),
        _ => Ok(()),
    }
}

const fn entry_kind(data: &EntryData) -> &'static str {
    match data {
        EntryData::Prompt { .. } => "prompt",
        EntryData::Text { .. } => "text",
        EntryData::Thought { .. } => "thought",
        EntryData::Tool(_) => "tool",
        EntryData::Error { .. } => "error",
        EntryData::Compaction { .. } => "compaction",
        EntryData::TaskResult { .. } => "task_result",
    }
}

fn searchable_text(data: &EntryData) -> String {
    match data {
        EntryData::Prompt { text, .. } | EntryData::Text { text } | EntryData::Thought { text } => {
            text.clone()
        }
        EntryData::Tool(call) => {
            let mut parts = vec![call.title.as_str()];
            parts.extend(
                [
                    call.command.as_deref(),
                    call.path.as_deref(),
                    call.output.as_deref(),
                ]
                .into_iter()
                .flatten(),
            );
            if let Some(diff) = &call.diff {
                parts.push(diff.path.as_str());
                parts.push(diff.old_text.as_str());
                parts.push(diff.new_text.as_str());
            }
            parts
                .into_iter()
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
    if sanitized.trim().is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

fn search_terms(query: &str) -> Vec<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn search_snippet(text: &str, terms: &[String]) -> String {
    const MAX_CHARS: usize = 160;
    let flattened: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let lower = flattened.to_lowercase();
    let first_byte = terms
        .iter()
        .filter_map(|term| lower.find(term))
        .min()
        .unwrap_or(0);
    let first_char = if flattened.is_char_boundary(first_byte) {
        flattened[..first_byte].chars().count()
    } else {
        0
    };
    let start = first_char.saturating_sub(40);
    let total = flattened.chars().count();
    let end = (start + MAX_CHARS).min(total);
    let mut snippet: String = flattened
        .chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < total {
        snippet.push('…');
    }
    snippet
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
