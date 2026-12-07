//! Unsent thread and launch drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save increments the draft's revision,
//! which names that save's prompt exactly.

use sqlx::SqliteConnection;
use viz_protocol::{Draft, DraftBody, DraftId, DraftSummary, DraftTarget, Prompt, ThreadId};

use super::{
    StoredId, Workspace,
    store::{self, from_json, json},
};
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
    let __sqlx_arg58_0 = thread.stored();
    let id: Option<Vec<u8>> =
        sqlx::query_scalar!("SELECT id FROM drafts WHERE thread = ?1", __sqlx_arg58_0,)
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
    let __sqlx_arg59_0 = draft.stored();
    let row = sqlx::query!(
        "SELECT revision, prompt FROM drafts WHERE id = ?1",
        __sqlx_arg59_0,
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
    let __sqlx_arg60_0 = draft.stored();
    let row = sqlx::query_as!(
        DraftRow,
        "SELECT id, thread, launch, prompt, updated_at, revision FROM drafts WHERE id = ?1",
        __sqlx_arg60_0,
    )
    .fetch_optional(db)
    .await?;
    row.map(DraftRow::into_summary).transpose()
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
                        store::require_thread(tx, *thread).await?;
                        let replaced = thread_draft_id(tx, *thread)
                            .await?
                            .filter(|previous| *previous != draft.id);
                        if let Some(previous) = replaced {
                            sqlx::query("DELETE FROM drafts WHERE id = ?1")
                                .bind(previous.stored())
                                .execute(&mut **tx)
                                .await?;
                        }
                        (Some(*thread), None)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?)),
                };
                let __sqlx_arg61_0 = draft.id.stored();
                let __sqlx_arg61_1 = thread.map(StoredId::stored);
                let __sqlx_arg61_2 = launch;
                let __sqlx_arg61_3 = json(&draft.prompt)?;
                let __sqlx_arg61_4 = draft.updated_at;
                Ok(sqlx::query_scalar!(
                    "INSERT INTO drafts (id, thread, launch, prompt, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (id) DO UPDATE SET thread = excluded.thread,
                        launch = excluded.launch, prompt = excluded.prompt,
                        updated_at = excluded.updated_at, revision = revision + 1
                     RETURNING revision",
                    __sqlx_arg61_0,
                    __sqlx_arg61_1,
                    __sqlx_arg61_2,
                    __sqlx_arg61_3,
                    __sqlx_arg61_4,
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
                sqlx::query("DELETE FROM drafts WHERE id = ?1")
                    .bind(draft.stored())
                    .execute(&mut **tx)
                    .await?;
                Ok(())
            })
            .await
    }
}
