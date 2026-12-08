//! Unsent thread and launch drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save takes a new workspace-wide
//! revision, which names that save's prompt exactly, and an editor's save or
//! deletion applies only to the revision it was based on.

use std::collections::BTreeMap;

use sqlx::SqliteConnection;
use viz_protocol::{
    DeleteDraft, Draft, DraftBody, DraftId, DraftLaunch, DraftSummary, DraftTarget, DraftWritten,
    OptionValue, Prompt, SaveDraft, ThreadId,
};

use super::{
    StoredId, Workspace, blobs,
    columns::{OptionValueColumns, PlacementColumns},
    now, prompts, threads,
};
use crate::error::Error;

#[derive(Debug, sqlx::FromRow)]
struct DraftRow {
    id: Vec<u8>,
    target: String,
    thread: Option<Vec<u8>>,
    prompt_text: String,
    launch_project: Option<String>,
    launch_worktree: Option<String>,
    launch_worktree_base: Option<String>,
    launch_worktree_branch: Option<String>,
    launch_worktree_path: Option<String>,
    launch_harness: Option<String>,
    launch_model: Option<String>,
    launch_thinking: Option<String>,
    launch_remote_base: Option<i64>,
    updated_at: i64,
    revision: i64,
}

impl DraftRow {
    async fn into_summary(self, db: &mut SqliteConnection) -> Result<DraftSummary, Error> {
        let id = DraftId::from_stored(&self.id)?;
        let target = match (self.target.as_str(), self.thread, self.launch_remote_base) {
            ("thread", Some(thread), None) => DraftTarget::Thread {
                thread: ThreadId::from_stored(&thread)?,
            },
            ("launch", None, Some(remote_base)) => DraftTarget::Launch(Box::new(DraftLaunch {
                placement: PlacementColumns {
                    project: self.launch_project,
                    worktree: self.launch_worktree,
                    worktree_base: self.launch_worktree_base,
                    worktree_branch: self.launch_worktree_branch,
                    worktree_path: self.launch_worktree_path,
                    harness: self.launch_harness,
                    model: self.launch_model,
                    thinking: self.launch_thinking,
                }
                .into_placement()?,
                remote_base: remote_base != 0,
                options: launch_options(db, id).await?,
            })),
            _ => return Err(Error::corrupt("a draft's target is malformed")),
        };
        let prompt = prompts::draft_prompt(db, id, self.prompt_text).await?;
        Ok(DraftSummary {
            id,
            target,
            preview: prompt.preview(),
            updated_at: self.updated_at,
            revision: self.revision.cast_unsigned(),
        })
    }
}

async fn launch_options(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<BTreeMap<String, OptionValue>, Error> {
    let draft_key = draft.stored();
    sqlx::query!(
        "SELECT option, value_select, value_boolean FROM draft_launch_options WHERE draft = ?1",
        draft_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok((
            row.option,
            OptionValueColumns::decode(row.value_select, row.value_boolean)?,
        ))
    })
    .collect()
}

pub(super) async fn read_draft(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftBody>, Error> {
    let draft_key = draft.stored();
    let row = sqlx::query!(
        "SELECT revision, prompt_text FROM drafts WHERE id = ?1",
        draft_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(DraftBody {
        revision: row.revision.cast_unsigned(),
        prompt: prompts::draft_prompt(db, draft, row.prompt_text).await?,
    }))
}

pub(super) async fn summaries(db: &mut SqliteConnection) -> Result<Vec<DraftSummary>, Error> {
    let rows = sqlx::query_as!(
        DraftRow,
        "SELECT id, target, thread, prompt_text, launch_project, launch_worktree,
                launch_worktree_base, launch_worktree_branch, launch_worktree_path,
                launch_harness, launch_model, launch_thinking, launch_remote_base, updated_at,
                revision
         FROM drafts ORDER BY updated_at DESC",
    )
    .fetch_all(&mut *db)
    .await?;
    let mut summaries = Vec::with_capacity(rows.len());
    for row in rows {
        summaries.push(row.into_summary(db).await?);
    }
    Ok(summaries)
}

pub(super) async fn summary(
    db: &mut SqliteConnection,
    draft: DraftId,
) -> Result<Option<DraftSummary>, Error> {
    let draft_key = draft.stored();
    let row = sqlx::query_as!(
        DraftRow,
        "SELECT id, target, thread, prompt_text, launch_project, launch_worktree,
                launch_worktree_base, launch_worktree_branch, launch_worktree_path,
                launch_harness, launch_model, launch_thinking, launch_remote_base, updated_at,
                revision
         FROM drafts WHERE id = ?1",
        draft_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    match row {
        Some(row) => Ok(Some(row.into_summary(db).await?)),
        None => Ok(None),
    }
}

/// Writes `draft` at a new revision, replacing any earlier save, and returns
/// the revision.
async fn write(db: &mut SqliteConnection, draft: &Draft) -> Result<i64, Error> {
    let draft_key = draft.id.stored();
    sqlx::query!("DELETE FROM drafts WHERE id = ?1", draft_key)
        .execute(&mut *db)
        .await?;
    let (target, thread, launch) = match &draft.target {
        DraftTarget::Thread { thread } => ("thread", Some(thread.stored()), None),
        DraftTarget::Launch(launch) => ("launch", None, Some(launch.as_ref())),
    };
    let placement = launch
        .map(|launch| PlacementColumns::of(&launch.placement))
        .unwrap_or_default();
    let remote_base = launch.map(|launch| launch.remote_base);
    let revision = sqlx::query_scalar!(
        "INSERT INTO drafts (id, target, thread, prompt_text, launch_project, launch_worktree,
            launch_worktree_base, launch_worktree_branch, launch_worktree_path, launch_harness,
            launch_model, launch_thinking, launch_remote_base, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         RETURNING revision",
        draft_key,
        target,
        thread,
        draft.prompt.text,
        placement.project,
        placement.worktree,
        placement.worktree_base,
        placement.worktree_branch,
        placement.worktree_path,
        placement.harness,
        placement.model,
        placement.thinking,
        remote_base,
        draft.updated_at,
    )
    .fetch_one(&mut *db)
    .await?;
    prompts::save_draft_refs(db, draft.id, &draft.prompt).await?;
    for (option, value) in launch.into_iter().flat_map(|launch| &launch.options) {
        let value = OptionValueColumns::of(value);
        sqlx::query!(
            "INSERT INTO draft_launch_options (draft, option, value_select, value_boolean)
             VALUES (?1, ?2, ?3, ?4)",
            draft_key,
            option,
            value.select,
            value.boolean,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(revision)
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
    let draft = DraftId::for_thread(thread);
    let merged = match read_draft(db, draft).await? {
        Some(saved) => {
            let mut merged = saved.prompt;
            merged.append(prompt);
            merged
        }
        None => prompt.clone(),
    };
    write(
        db,
        &Draft {
            id: draft,
            target: DraftTarget::Thread { thread },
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
            .write_revisioned(async move |tx| {
                if let DraftTarget::Thread { thread } = &draft.target {
                    if draft.id != DraftId::for_thread(*thread) {
                        return Err(Error::invalid(format!(
                            "thread {thread}'s draft is {}",
                            DraftId::for_thread(*thread)
                        )));
                    }
                    threads::require_thread(tx, *thread).await?;
                }
                blobs::validate_prompt(tx, &draft.prompt).await?;
                let current = revision(tx, draft.id).await?;
                if current != expected_revision {
                    return Ok(DraftWritten::Conflict { revision: current });
                }
                let revision = write(tx, &draft).await?;
                Ok(DraftWritten::Saved {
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
            .write_revisioned(async move |tx| {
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
