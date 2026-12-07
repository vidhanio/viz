//! Unsent thread and launch drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save increments the draft's revision,
//! which names that save's prompt exactly.

use sqlx::SqliteConnection;
use viz_protocol::{Draft, DraftBody, DraftId, DraftSummary, DraftTarget, Prompt, ThreadId};

use super::{StoredId, Workspace, from_json, json, now, threads};
use crate::error::Error;

#[derive(Debug, sqlx::FromRow)]
struct DraftRow {
    id: Vec<u8>,
    thread: Option<Vec<u8>>,
    launch: Option<String>,
    prompt: String,
    updated_at: i64,
    revision: i64,
}

impl DraftRow {
    fn into_summary(self) -> Result<DraftSummary, Error> {
        let target = match (self.thread, self.launch) {
            (Some(thread), _) => DraftTarget::Thread {
                thread: ThreadId::from_stored(&thread)?,
            },
            (None, Some(launch)) => DraftTarget::Launch(Box::new(from_json(&launch)?)),
            (None, None) => return Err(Error::corrupt("draft without a target")),
        };
        let prompt: Prompt = from_json(&self.prompt)?;
        Ok(DraftSummary {
            id: DraftId::from_stored(&self.id)?,
            target,
            preview: prompt.preview(),
            updated_at: self.updated_at,
            revision: self.revision.cast_unsigned(),
        })
    }
}

pub(super) async fn thread_draft_id(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<DraftId>, Error> {
    let thread_key = thread.stored();
    let id: Option<Vec<u8>> =
        sqlx::query_scalar!("SELECT id FROM drafts WHERE thread = ?1", thread_key,)
            .fetch_optional(db)
            .await?;
    match id {
        Some(id) => Ok(Some(DraftId::from_stored(&id)?)),
        None => Ok(None),
    }
}

pub(super) async fn read_draft(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftBody>, Error> {
    let draft_key = draft.stored();
    let row = sqlx::query!(
        "SELECT revision, prompt FROM drafts WHERE id = ?1",
        draft_key,
    )
    .fetch_optional(db)
    .await?;
    row.map(|row| {
        Ok(DraftBody {
            revision: row.revision.cast_unsigned(),
            prompt: from_json(&row.prompt)?,
        })
    })
    .transpose()
}

pub(super) async fn summaries(db: &mut SqliteConnection) -> Result<Vec<DraftSummary>, Error> {
    let rows = sqlx::query_as!(
        DraftRow,
        "SELECT id, thread, launch, prompt, updated_at, revision FROM drafts
         ORDER BY updated_at DESC",
    )
    .fetch_all(db)
    .await?;
    rows.into_iter().map(DraftRow::into_summary).collect()
}

pub(super) async fn summary(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftSummary>, Error> {
    let draft_key_2 = draft.stored();
    let row = sqlx::query_as!(
        DraftRow,
        "SELECT id, thread, launch, prompt, updated_at, revision FROM drafts WHERE id = ?1",
        draft_key_2,
    )
    .fetch_optional(db)
    .await?;
    row.map(DraftRow::into_summary).transpose()
}

/// Appends `prompt` to `thread`'s server draft, creating one if absent.
pub(super) async fn append_to_thread(
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<(), Error> {
    if prompt.is_blank() {
        return Ok(());
    }
    let thread_key = thread.stored();
    let updated_at = now();
    let existing = sqlx::query!(
        "SELECT id, prompt FROM drafts WHERE thread = ?1",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    if let Some(row) = existing {
        let mut merged: Prompt = from_json(&row.prompt)?;
        merged.append(prompt);
        let prompt_json = json(&merged)?;
        sqlx::query!(
            "UPDATE drafts SET prompt = ?2, updated_at = ?3, revision = revision + 1
             WHERE id = ?1",
            row.id,
            prompt_json,
            updated_at,
        )
        .execute(&mut *db)
        .await?;
    } else {
        let draft_key = DraftId::new().stored();
        let prompt_json = json(prompt)?;
        sqlx::query!(
            "INSERT INTO drafts (id, thread, prompt, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            draft_key,
            thread_key,
            prompt_json,
            updated_at,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

impl Workspace {
    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<DraftBody>, Error> {
        self.db
            .read(async move |db| read_draft(db, draft).await)
            .await
    }

    /// Saves a draft and returns the revision it committed. A thread keeps
    /// one draft, so saving another replaces it.
    pub(crate) async fn save_draft(&self, draft: Draft) -> Result<u64, Error> {
        self.db
            .write(async move |tx| {
                let (thread, launch) = match &draft.target {
                    DraftTarget::Thread { thread } => {
                        threads::require_thread(tx, *thread).await?;
                        let replaced = thread_draft_id(tx, *thread)
                            .await?
                            .filter(|previous| *previous != draft.id);
                        if let Some(previous) = replaced {
                            let previous_key = previous.stored();
                            sqlx::query!("DELETE FROM drafts WHERE id = ?1", previous_key)
                                .execute(&mut **tx)
                                .await?;
                        }
                        (Some(*thread), None)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?)),
                };
                let draft_key_3 = draft.id.stored();
                let thread_key_2 = thread.map(StoredId::stored);
                let launch_value = launch;
                let draft_prompt_json = json(&draft.prompt)?;
                let draft_updated_at = draft.updated_at;
                Ok(sqlx::query_scalar!(
                    "INSERT INTO drafts (id, thread, launch, prompt, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (id) DO UPDATE SET thread = excluded.thread,
                        launch = excluded.launch, prompt = excluded.prompt,
                        updated_at = excluded.updated_at, revision = revision + 1
                     RETURNING revision",
                    draft_key_3,
                    thread_key_2,
                    launch_value,
                    draft_prompt_json,
                    draft_updated_at,
                )
                .fetch_one(&mut **tx)
                .await?
                .cast_unsigned())
            })
            .await
    }

    pub(crate) async fn delete_draft(&self, draft: DraftId) -> Result<(), Error> {
        self.db
            .write(async move |tx| {
                let draft_key = draft.stored();
                sqlx::query!("DELETE FROM drafts WHERE id = ?1", draft_key)
                    .execute(&mut **tx)
                    .await?;
                Ok(())
            })
            .await
    }
}
