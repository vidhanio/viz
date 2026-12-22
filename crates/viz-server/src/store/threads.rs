use std::path::Path;

use sqlx::SqliteConnection;
use viz_protocol::{Patch, Prompt, ThreadId, ThreadRef, ThreadSettings, ThreadSummary, TurnId};

use super::{
    Store, StoreError,
    attachments::put_attachments_conn,
    children::{ChildRow, insert_child},
    entries::copy_fork_entries,
    now_ms, parse_thread_id, thread_status,
    turns::insert_running_turn,
};

/// Input for creating a thread row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThread {
    pub id: ThreadId,
    pub title: String,
    pub repo: String,
    pub cwd: String,
    pub worktree: Option<String>,
    pub harness: Option<String>,
    pub settings: ThreadSettings,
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
            settings: ThreadSettings::default(),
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
    pub settings: Option<ThreadSettings>,
}

/// The committed result of a thread metadata update.
#[derive(Debug, Clone)]
pub struct ThreadUpdate {
    /// The updated thread row.
    pub thread: StoredThread,
    /// Whether the harness changed, which ends the harness session.
    pub harness_changed: bool,
}

/// Additional atomic work performed with thread creation.
#[derive(Debug, Clone)]
pub enum CreateKind {
    /// Ordinary thread creation.
    Thread,
    /// Local child creation that also inserts the parent link.
    Child { dedup_key: Option<String> },
    /// Fork creation that copies transcript entries and attachments.
    Fork {
        source: ThreadId,
        up_to_seq: Option<i64>,
    },
}

/// One transactional thread creation request.
#[derive(Debug, Clone)]
pub struct ThreadCreate {
    pub thread: NewThread,
    pub attachments: Vec<super::StoredAttachment>,
    pub prompt: Option<String>,
    pub turn_id: Option<TurnId>,
    pub origin: viz_protocol::TurnOrigin,
    pub kind: CreateKind,
}

/// Result of transactional thread creation.
#[derive(Debug)]
pub enum ThreadCreated {
    Created {
        thread: StoredThread,
        child: Option<super::ChildLink>,
    },
    Existing(StoredThread),
    ExistingChild(super::ChildLink),
}

impl Store {
    /// Creates a thread, its attachments, optional initial running turn,
    /// optional child link, or fork transcript in one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::NoThread`] when a required parent or fork source
    /// is missing, [`StoreError::Conflict`] on idempotency mismatches, or
    /// another [`StoreError`] on constraint or database failure.
    #[expect(
        clippy::too_many_lines,
        reason = "one transaction persists the thread, attachments, link, fork copy, and initial turn"
    )]
    pub async fn create_thread(&self, create: ThreadCreate) -> Result<ThreadCreated, StoreError> {
        let ThreadCreate {
            thread,
            attachments,
            prompt,
            turn_id,
            origin,
            kind,
        } = create;
        let parent =
            if matches!(kind, CreateKind::Child { .. }) {
                Some(thread.parent.clone().ok_or_else(|| {
                    StoreError::Invalid("child thread requires a parent".to_owned())
                })?)
            } else {
                None
            };
        let title = thread.title.clone();
        let thread_id = thread.id.clone();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let (
            Some(parent),
            CreateKind::Child {
                dedup_key: Some(key),
            },
        ) = (&parent, &kind)
        {
            let existing = sqlx::query_as!(
                ChildRow,
                "SELECT * FROM children WHERE parent_id = ? AND dedup_key = ?",
                parent.thread_id.as_str(),
                key
            )
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = existing {
                let link = row.into_link()?;
                tx.commit().await?;
                return Ok(ThreadCreated::ExistingChild(link));
            }
        }
        if let CreateKind::Fork { source, .. } = &kind
            && fetch_thread_row(&mut tx, source.as_str()).await?.is_none()
        {
            return Err(StoreError::NoThread(source.clone()));
        }
        if let Some(existing) = fetch_thread_row(&mut tx, thread_id.as_str()).await? {
            if !matches!(kind, CreateKind::Thread) {
                return Err(StoreError::Conflict(format!(
                    "thread {thread_id} already exists"
                )));
            }
            let stored = existing.into_stored()?;
            if stored.summary.parent != thread.parent {
                return Err(StoreError::Conflict(format!(
                    "thread {thread_id} already exists with a different parent"
                )));
            }
            if let Some(turn_id) = turn_id.as_ref() {
                let exists: i64 = sqlx::query_scalar!(
                    "SELECT EXISTS(SELECT 1 FROM turns WHERE id = ? AND thread_id = ?)",
                    turn_id.as_str(),
                    thread_id.as_str()
                )
                .fetch_one(&mut *tx)
                .await?;
                if exists == 0 {
                    return Err(StoreError::Conflict(format!(
                        "thread {thread_id} exists without initial turn {turn_id}"
                    )));
                }
            } else if prompt.is_some() {
                return Err(StoreError::Conflict(format!(
                    "thread {thread_id} already exists without a verifiable initial turn"
                )));
            }
            tx.commit().await?;
            return Ok(ThreadCreated::Existing(stored));
        }
        if let Some(parent) = &parent {
            let exists: i64 = sqlx::query_scalar!(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?)",
                parent.thread_id.as_str()
            )
            .fetch_one(&mut *tx)
            .await?;
            if exists == 0 {
                return Err(StoreError::NoThread(parent.thread_id.clone()));
            }
        }
        let _inserted = insert_thread(&mut tx, thread).await?;
        let references = put_attachments_conn(&mut tx, thread_id.clone(), &attachments).await?;
        let child = match kind {
            CreateKind::Child { dedup_key } => {
                let parent = parent.as_ref().ok_or_else(|| {
                    StoreError::Invalid("child thread requires a parent".to_owned())
                })?;
                let row = insert_child(
                    &mut tx,
                    &parent.thread_id,
                    &ThreadRef {
                        env: parent.env.clone(),
                        thread_id: thread_id.clone(),
                    },
                    dedup_key.as_deref(),
                    &title,
                )
                .await?
                .ok_or_else(|| StoreError::Conflict("child link already exists".to_owned()))?;
                Some(row.into_link()?)
            }
            CreateKind::Fork { source, up_to_seq } => {
                copy_fork_entries(&mut tx, &source, &thread_id, up_to_seq).await?;
                None
            }
            CreateKind::Thread => None,
        };
        if let Some(text) = prompt {
            insert_running_turn(
                &mut tx,
                thread_id.clone(),
                Prompt {
                    text,
                    attachments: references,
                },
                origin,
                None,
                turn_id,
            )
            .await?;
        }
        let row = fetch_thread_row(&mut tx, thread_id.as_str())
            .await?
            .ok_or_else(|| StoreError::NoThread(thread_id.clone()))?;
        tx.commit().await?;
        Ok(ThreadCreated::Created {
            thread: row.into_stored()?,
            child,
        })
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
        let rows = sqlx::query_as!(
            ThreadRow,
            "SELECT t.*, EXISTS (SELECT 1 FROM turns r WHERE r.thread_id = t.id AND r.status = 'running') AS \"running!: i64\", (SELECT r.status FROM turns r WHERE r.thread_id = t.id AND r.status IN ('completed', 'failed', 'cancelled', 'interrupted') ORDER BY r.seq DESC LIMIT 1) AS \"last_status?: String\" FROM threads t ORDER BY t.updated_at DESC, t.id ASC"
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(ThreadRow::into_summary).collect()
    }

    /// Applies a metadata patch to a thread and returns its updated record.
    /// # Errors
    /// Returns [`StoreError::NoThread`] when `id` does not exist, or another
    /// [`StoreError`] on database or encoding failure.
    #[expect(
        clippy::too_many_lines,
        reason = "metadata and the harness-switch session reset stay in one transaction"
    )]
    pub async fn update_thread(
        &self,
        id: ThreadId,
        patch: ThreadPatch,
    ) -> Result<ThreadUpdate, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = fetch_thread_row(&mut tx, id.as_str()).await? else {
            return Err(StoreError::NoThread(id));
        };
        let settings = match patch.settings {
            Some(settings) => SettingsColumns::new(&settings)?,
            None => current.settings_columns(),
        };
        let title = patch.title.unwrap_or(current.title);
        let archived = patch.archived.unwrap_or(current.archived != 0);
        let unread = patch.unread.unwrap_or(current.unread != 0);
        let harness = patch.harness.apply(current.harness.clone());
        let harness_changed = harness != current.harness;
        if harness_changed {
            // The stored session belongs to the old harness, which may still
            // be running or about to run a turn.
            let pending: i64 = sqlx::query_scalar!(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE thread_id = ? AND status = 'running')",
                id.as_str()
            )
            .fetch_one(&mut *tx)
            .await?;
            if pending != 0 {
                return Err(StoreError::Conflict(
                    "cannot switch harness while the thread is active".to_owned(),
                ));
            }
        }
        let session_id = if harness_changed {
            None
        } else {
            current.session_id.clone()
        };
        sqlx::query!(
            "UPDATE threads SET title = ?, harness = ?, model = ?, thinking = ?,
             options_json = ?, session_id = ?, archived = ?, unread = ?,
             updated_at = CASE
                 WHEN title IS NOT ? OR harness IS NOT ? OR model IS NOT ? OR thinking IS NOT ?
                   OR options_json IS NOT ?
                   OR session_id IS NOT ? OR archived IS NOT ?
                 THEN ? ELSE updated_at
             END
             WHERE id = ?",
            &title,
            harness.as_deref(),
            settings.model,
            settings.thinking,
            settings.options_json,
            session_id.as_deref(),
            i64::from(archived),
            i64::from(unread),
            &title,
            harness.as_deref(),
            settings.model,
            settings.thinking,
            settings.options_json,
            session_id.as_deref(),
            i64::from(archived),
            now_ms(),
            id.as_str()
        )
        .execute(&mut *tx)
        .await?;
        let row = fetch_thread_row(&mut tx, id.as_str())
            .await?
            .ok_or_else(|| StoreError::NoThread(id.clone()))?;
        let stored = row.into_stored()?;
        tx.commit().await?;
        Ok(ThreadUpdate {
            thread: stored,
            harness_changed,
        })
    }

    /// Permanently deletes a thread and everything cascading from it.
    /// # Errors
    /// Returns [`StoreError`] on database failure.
    pub async fn delete_thread(&self, id: ThreadId) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query!("DELETE FROM children WHERE child_id = ?", id.as_str())
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query!("DELETE FROM threads WHERE id = ?", id.as_str())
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
            return Err(StoreError::Conflict(
                "thread owning a managed worktree cannot move out of it".to_owned(),
            ));
        }
        let session_id = if current.cwd == cwd {
            current.session_id
        } else {
            None
        };
        sqlx::query!(
            "UPDATE threads SET cwd = ?, repo = ?, session_id = ?, updated_at = ?
             WHERE id = ?",
            cwd,
            repo,
            session_id,
            now_ms(),
            id.as_str()
        )
        .execute(&mut *tx)
        .await?;
        let row = fetch_thread_row(&mut tx, id.as_str())
            .await?
            .ok_or_else(|| StoreError::NoThread(id.clone()))?;
        let stored = row.into_stored()?;
        tx.commit().await?;
        Ok(stored)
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
        let result = sqlx::query!(
            "UPDATE threads SET session_id = ? WHERE id = ?",
            session_id,
            thread_id.as_str()
        )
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
        let result = sqlx::query!(
            "UPDATE threads SET title = ?, updated_at = ? WHERE id = ? AND title = ''",
            title,
            now_ms(),
            thread_id.as_str()
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}

async fn insert_thread(
    conn: &mut SqliteConnection,
    thread: NewThread,
) -> Result<ThreadRow, StoreError> {
    let settings = SettingsColumns::new(&thread.settings)?;
    let parent_env = thread.parent.as_ref().map(|parent| parent.env.as_str());
    let parent_id = thread
        .parent
        .as_ref()
        .map(|parent| parent.thread_id.as_str());
    let now = now_ms();
    sqlx::query!(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, thinking, options_json,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?)",
        thread.id.as_str(),
        &thread.title,
        &thread.repo,
        &thread.cwd,
        thread.worktree.as_deref(),
        thread.harness.as_deref(),
        settings.model,
        settings.thinking,
        settings.options_json,
        thread.session_id.as_deref(),
        parent_env,
        parent_id,
        thread.bot.as_deref(),
        now,
        now
    )
    .execute(&mut *conn)
    .await?;
    let row = fetch_thread_row(conn, thread.id.as_str())
        .await?
        .ok_or_else(|| StoreError::NoThread(thread.id))?;
    Ok(row)
}

async fn fetch_thread_row(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<ThreadRow>, StoreError> {
    sqlx::query_as!(
        ThreadRow,
        "SELECT t.*, EXISTS (SELECT 1 FROM turns r WHERE r.thread_id = t.id AND r.status = 'running') AS \"running!: i64\", (SELECT r.status FROM turns r WHERE r.thread_id = t.id AND r.status IN ('completed', 'failed', 'cancelled', 'interrupted') ORDER BY r.seq DESC LIMIT 1) AS \"last_status?: String\" FROM threads t WHERE t.id = ?",
        id
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(StoreError::from)
}

pub(super) async fn touch_thread(
    conn: &mut SqliteConnection,
    id: &str,
    at: i64,
) -> Result<u64, StoreError> {
    let result = sqlx::query!("UPDATE threads SET updated_at = ? WHERE id = ?", at, id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected())
}

pub(super) async fn mark_thread_unread_conn(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<(), StoreError> {
    let _ = sqlx::query!("UPDATE threads SET unread = 1 WHERE id = ?", id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The `threads` columns that hold a [`ThreadSettings`].
#[derive(Debug)]
struct SettingsColumns {
    model: Option<String>,
    thinking: Option<String>,
    options_json: String,
}

impl SettingsColumns {
    fn new(settings: &ThreadSettings) -> Result<Self, StoreError> {
        Ok(Self {
            model: settings.model.clone(),
            thinking: settings.thinking.clone(),
            options_json: serde_json::to_string(&settings.options)?,
        })
    }

    fn into_settings(self) -> Result<ThreadSettings, StoreError> {
        Ok(ThreadSettings {
            model: self.model,
            thinking: self.thinking,
            options: serde_json::from_str(&self.options_json)?,
        })
    }
}

#[derive(Debug)]
struct ThreadRow {
    id: String,
    title: String,
    repo: String,
    cwd: String,
    worktree: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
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
    fn settings_columns(&self) -> SettingsColumns {
        SettingsColumns {
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            options_json: self.options_json.clone(),
        }
    }

    fn into_summary(self) -> Result<ThreadSummary, StoreError> {
        let status = thread_status(self.running, self.last_status.as_deref());
        let settings = self.settings_columns().into_settings()?;
        let id = parse_thread_id(&self.id)?;
        let parent = parse_parent(self.parent_env, self.parent_id)?;
        Ok(ThreadSummary {
            id,
            title: self.title,
            repo: self.repo,
            cwd: self.cwd,
            worktree: self.worktree,
            harness: self.harness,
            settings,
            parent,
            bot: self.bot,
            archived: self.archived != 0,
            unread: self.unread != 0,
            status,
            updated_at: self.updated_at,
        })
    }

    fn into_stored(self) -> Result<StoredThread, StoreError> {
        let session_id = self.session_id.clone();
        let created_at = self.created_at;
        let summary = self.into_summary()?;
        Ok(StoredThread {
            summary,
            session_id,
            created_at,
        })
    }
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
