//! Subagent links owned by parent threads.

use sqlx::SqliteConnection;
use viz_protocol::{ThreadId, ThreadRef};

use super::{Store, StoreError, now_ms, parse_thread_id};

/// Persisted subagent link owned by a parent thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLink {
    pub parent_id: ThreadId,
    pub child: ThreadRef,
    pub dedup_key: Option<String>,
    pub title: String,
    pub created_at: i64,
}

impl Store {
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
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let inserted = insert_child(&mut tx, &parent_id, &child, dedup_key, title).await?;
        if let Some(row) = inserted {
            let link = row.into_link()?;
            tx.commit().await?;
            return Ok(link);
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
        let rows = sqlx::query_as!(
            ChildRow,
            "SELECT * FROM children WHERE parent_id = ?
             ORDER BY created_at ASC, env ASC, child_id ASC",
            parent_id.as_str()
        )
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
        let row = sqlx::query_as!(
            ChildRow,
            "SELECT * FROM children WHERE parent_id = ? AND dedup_key = ?",
            parent_id.as_str(),
            dedup_key
        )
        .fetch_optional(&self.pool)
        .await?;
        row.map(ChildRow::into_link).transpose()
    }

    /// Finds the subagent link that owns child thread `child_id`, if any.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn child_link(&self, child_id: ThreadId) -> Result<Option<ChildLink>, StoreError> {
        let row = sqlx::query_as!(
            ChildRow,
            "SELECT * FROM children WHERE child_id = ?
             ORDER BY created_at ASC LIMIT 1",
            child_id.as_str()
        )
        .fetch_optional(&self.pool)
        .await?;
        row.map(ChildRow::into_link).transpose()
    }
}

pub(super) async fn insert_child(
    conn: &mut SqliteConnection,
    parent_id: &ThreadId,
    child: &ThreadRef,
    dedup_key: Option<&str>,
    title: &str,
) -> Result<Option<ChildRow>, StoreError> {
    sqlx::query_as!(
        ChildRow,
        "INSERT INTO children (parent_id, env, child_id, dedup_key, title, created_at)
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING RETURNING *",
        parent_id.as_str(),
        &child.env,
        child.thread_id.as_str(),
        dedup_key,
        title,
        now_ms()
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(StoreError::from)
}

async fn fetch_child(
    conn: &mut SqliteConnection,
    parent_id: &ThreadId,
    child: &ThreadRef,
    dedup_key: Option<&str>,
) -> Result<ChildRow, StoreError> {
    sqlx::query_as!(
        ChildRow,
        "SELECT * FROM children
         WHERE parent_id = ?
           AND ((env = ? AND child_id = ?) OR dedup_key = ?)
         ORDER BY (env = ? AND child_id = ?) DESC
         LIMIT 1",
        parent_id.as_str(),
        &child.env,
        child.thread_id.as_str(),
        dedup_key,
        &child.env,
        child.thread_id.as_str()
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(StoreError::from)
}

#[derive(Debug)]
pub(super) struct ChildRow {
    pub(super) parent_id: String,
    pub(super) env: String,
    pub(super) child_id: String,
    pub(super) dedup_key: Option<String>,
    pub(super) title: String,
    pub(super) created_at: i64,
}

impl ChildRow {
    pub(super) fn into_link(self) -> Result<ChildLink, StoreError> {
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
