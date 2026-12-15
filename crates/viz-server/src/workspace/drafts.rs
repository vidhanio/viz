//! Unsent thread drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save takes a new workspace-wide
//! revision, which names that save's prompt exactly, and an editor's save or
//! deletion applies only to the revision it was based on.

use sqlx::SqliteConnection;
use viz_protocol::{
    DeleteDraft, Draft, DraftBody, DraftId, DraftSummary, DraftWritten, Prompt, SaveDraft, ThreadId,
};

use super::{
    StoredId, Workspace, blobs,
    columns::{PromptOwner, StoredPrompt},
    db::Tx,
    now, threads,
};
use crate::error::Error;

#[derive(Debug, sqlx::FromRow)]
struct DraftRow {
    id: Vec<u8>,
    prompt_json: String,
    updated_at: i64,
    revision: i64,
}

impl DraftRow {
    fn into_summary(self) -> Result<DraftSummary, Error> {
        let id = DraftId::from_stored(&self.id)?;
        let prompt = StoredPrompt::decode(&self.prompt_json)?;
        Ok(DraftSummary {
            id,
            preview: prompt.preview(),
            updated_at: self.updated_at,
            revision: self.revision.cast_unsigned(),
        })
    }
}

pub(super) async fn read_draft(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftBody>, Error> {
    let draft_key = draft.stored();
    let row = sqlx::query!(
        "SELECT revision, prompt_json FROM drafts WHERE id = ?1",
        draft_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(DraftBody {
        revision: row.revision.cast_unsigned(),
        prompt: StoredPrompt::decode(&row.prompt_json)?,
    }))
}

pub(super) async fn summaries(db: &mut SqliteConnection) -> Result<Vec<DraftSummary>, Error> {
    let rows = sqlx::query_as!(
        DraftRow,
        "SELECT id, prompt_json, updated_at, revision
         FROM drafts ORDER BY updated_at DESC",
    )
    .fetch_all(&mut *db)
    .await?;
    rows.into_iter().map(DraftRow::into_summary).collect()
}

pub(super) async fn summary(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftSummary>, Error> {
    let draft_key = draft.stored();
    let row = sqlx::query_as!(
        DraftRow,
        "SELECT id, prompt_json, updated_at, revision
         FROM drafts WHERE id = ?1",
        draft_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    row.map(DraftRow::into_summary).transpose()
}

/// Writes `draft` at a new revision, replacing any earlier save, and returns
/// the revision.
pub(in crate::workspace) async fn write(tx: &mut Tx, draft: &Draft) -> Result<i64, Error> {
    let draft_key = draft.id.stored();
    let prompt = StoredPrompt::of(&draft.prompt)?;
    sqlx::query!("DELETE FROM drafts WHERE id = ?1", draft_key)
        .execute(&mut **tx)
        .await?;
    let revision = sqlx::query_scalar!(
        "INSERT INTO drafts (id, prompt_json, updated_at) VALUES (?1, ?2, ?3) RETURNING revision as \"revision!\"",
        draft_key,
        prompt.json(),
        draft.updated_at,
    )
    .fetch_one(&mut **tx)
    .await?;
    tx.dirty.draft(draft.id);
    prompt.pin(tx, PromptOwner::Draft(draft.id)).await?;
    Ok(revision)
}

/// Deletes `draft`, returning whether it existed.
pub(super) async fn delete(tx: &mut Tx, draft: DraftId) -> Result<bool, Error> {
    let draft_key = draft.stored();
    let deleted = sqlx::query!("DELETE FROM drafts WHERE id = ?1", draft_key)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if deleted != 0 {
        tx.dirty.draft(draft);
    }
    Ok(deleted != 0)
}

/// The revision `draft` is saved at, if it exists.
async fn revision(db: &mut SqliteConnection, draft: DraftId) -> Result<Option<u64>, Error> {
    let draft_key = draft.stored();
    let revision: Option<i64> =
        sqlx::query_scalar!("SELECT revision FROM drafts WHERE id = ?1", draft_key)
            .fetch_optional(db)
            .await?;
    Ok(revision.map(i64::cast_unsigned))
}

/// Appends `prompt` to `thread`'s composer draft ([`DraftId::for_thread`]),
/// creating it if absent.
pub(super) async fn append_to_thread(
    tx: &mut Tx,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<(), Error> {
    if prompt.is_blank() {
        return Ok(());
    }
    let draft = DraftId::for_thread(thread);
    let merged = match read_draft(tx, draft).await? {
        Some(saved) => {
            let mut merged = saved.prompt;
            merged.append(prompt);
            merged
        }
        None => prompt.clone(),
    };
    write(
        tx,
        &Draft {
            id: draft,
            prompt: merged,
            updated_at: now(),
        },
    )
    .await?;
    Ok(())
}

impl Workspace {
    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<DraftBody>, Error> {
        self.db
            .read(async move |db| read_draft(db, draft).await)
            .await
    }

    /// Saves a draft if it is still at the revision the caller expects. A
    /// thread's draft is the one with [`DraftId::for_thread`]. Every
    /// attachment it references must be a stored blob, checked in the same
    /// transaction, so a saved draft never names bytes that are gone.
    pub(crate) async fn save_draft(
        &self,
        save: SaveDraft,
    ) -> Result<viz_protocol::Revisioned<DraftWritten>, Error> {
        let SaveDraft {
            draft,
            expected_revision,
        } = save;
        self.db
            .write_revisioned(move |mut tx| async move {
                threads::require_thread(&mut tx, ThreadId::from_uuid(draft.id.as_uuid())).await?;
                blobs::validate_prompt(&mut tx, &draft.prompt).await?;
                let current = revision(&mut tx, draft.id).await?;
                if current != expected_revision {
                    return tx.commit(DraftWritten::Conflict { revision: current });
                }
                let revision = write(&mut tx, &draft).await?;
                tx.commit(DraftWritten::Saved {
                    revision: revision.cast_unsigned(),
                })
            })
            .await
    }

    /// Deletes a draft if it is still at the revision the caller expects. A
    /// draft that is already gone counts as deleted.
    pub(crate) async fn delete_draft(
        &self,
        delete: DeleteDraft,
    ) -> Result<viz_protocol::Revisioned<DraftWritten>, Error> {
        self.db
            .write_revisioned(move |mut tx| async move {
                match revision(&mut tx, delete.draft).await? {
                    None => return tx.commit(DraftWritten::Deleted),
                    Some(current) if current != delete.expected_revision => {
                        return tx.commit(DraftWritten::Conflict {
                            revision: Some(current),
                        });
                    }
                    Some(_) => {}
                }
                self::delete(&mut tx, delete.draft).await?;
                tx.commit(DraftWritten::Deleted)
            })
            .await
    }
}
