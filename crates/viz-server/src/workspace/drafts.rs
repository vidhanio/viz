//! Unsent thread and launch drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save takes a new workspace-wide
//! revision, which names that save's prompt exactly, and an editor's save or
//! deletion applies only to the revision it was based on.

use sqlx::SqliteConnection;
use viz_protocol::{
    DeleteDraft, DraftBody, DraftId, DraftSummary, DraftTarget, DraftWritten, Prompt, SaveDraft,
    ThreadId,
};

use super::{StoredId, Workspace, blobs, from_json, json, now, threads};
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

/// Takes the next workspace-wide draft revision.
async fn next_revision(db: &mut SqliteConnection) -> Result<i64, Error> {
    Ok(
        sqlx::query_scalar!("UPDATE draft_revisions SET last = last + 1 RETURNING last")
            .fetch_one(db)
            .await?,
    )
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
    db: &mut SqliteConnection,
    thread: ThreadId,
    prompt: &Prompt,
) -> Result<(), Error> {
    if prompt.is_blank() {
        return Ok(());
    }
    let draft_key = DraftId::for_thread(thread).stored();
    let thread_key = thread.stored();
    let updated_at = now();
    let existing: Option<String> =
        sqlx::query_scalar!("SELECT prompt FROM drafts WHERE id = ?1", draft_key)
            .fetch_optional(&mut *db)
            .await?;
    let merged = match existing {
        Some(saved) => {
            let mut merged: Prompt = from_json(&saved)?;
            merged.append(prompt);
            merged
        }
        None => prompt.clone(),
    };
    let prompt_json = json(&merged)?;
    let revision = next_revision(db).await?;
    sqlx::query!(
        "INSERT INTO drafts (id, thread, prompt, updated_at, revision)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (id) DO UPDATE SET prompt = excluded.prompt,
            updated_at = excluded.updated_at, revision = excluded.revision",
        draft_key,
        thread_key,
        prompt_json,
        updated_at,
        revision,
    )
    .execute(&mut *db)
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
    pub(crate) async fn save_draft(&self, save: SaveDraft) -> Result<DraftWritten, Error> {
        let SaveDraft {
            draft,
            expected_revision,
        } = save;
        self.db
            .write(async move |tx| {
                let (thread, launch) = match &draft.target {
                    DraftTarget::Thread { thread } => {
                        if draft.id != DraftId::for_thread(*thread) {
                            return Err(Error::invalid(format!(
                                "thread {thread}'s draft is {}",
                                DraftId::for_thread(*thread)
                            )));
                        }
                        threads::require_thread(tx, *thread).await?;
                        (Some(*thread), None)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?)),
                };
                blobs::validate_prompt(tx, &draft.prompt).await?;
                let current = revision(tx, draft.id).await?;
                if current != expected_revision {
                    return Ok(DraftWritten::Conflict { revision: current });
                }
                let revision = next_revision(tx).await?;
                let draft_key = draft.id.stored();
                let thread_key = thread.map(StoredId::stored);
                let prompt_json = json(&draft.prompt)?;
                let updated_at = draft.updated_at;
                sqlx::query!(
                    "INSERT INTO drafts (id, thread, launch, prompt, updated_at, revision)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (id) DO UPDATE SET thread = excluded.thread,
                        launch = excluded.launch, prompt = excluded.prompt,
                        updated_at = excluded.updated_at, revision = excluded.revision",
                    draft_key,
                    thread_key,
                    launch,
                    prompt_json,
                    updated_at,
                    revision,
                )
                .execute(&mut **tx)
                .await?;
                Ok(DraftWritten::Saved {
                    revision: revision.cast_unsigned(),
                })
            })
            .await
    }

    /// Deletes a draft if it is still at the revision the caller expects. A
    /// draft that is already gone counts as deleted.
    pub(crate) async fn delete_draft(&self, delete: DeleteDraft) -> Result<DraftWritten, Error> {
        self.db
            .write(async move |tx| {
                match revision(tx, delete.draft).await? {
                    None => return Ok(DraftWritten::Deleted),
                    Some(current) if current != delete.expected_revision => {
                        return Ok(DraftWritten::Conflict {
                            revision: Some(current),
                        });
                    }
                    Some(_) => {}
                }
                let draft_key = delete.draft.stored();
                sqlx::query!("DELETE FROM drafts WHERE id = ?1", draft_key)
                    .execute(&mut **tx)
                    .await?;
                Ok(DraftWritten::Deleted)
            })
            .await
    }
}
