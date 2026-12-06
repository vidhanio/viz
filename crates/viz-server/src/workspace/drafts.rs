//! Unsent thread and launch drafts.
//!
//! The directory lists every draft without its prompt; an editor loads the
//! prompt when it opens the draft. Each save increments the draft's revision,
//! which names that save's prompt exactly.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{Draft, DraftBody, DraftId, DraftSummary, DraftTarget, Prompt, ThreadId};

use super::{
    Workspace,
    store::{self, from_json, json},
};
use crate::error::Error;

const SUMMARY: &str = "SELECT id, thread, launch, prompt, updated_at, revision FROM drafts";

fn summary_row(row: &Row<'_>) -> Result<DraftSummary, Error> {
    let target = match (row.get(1)?, row.get::<_, Option<String>>(2)?) {
        (Some(thread), _) => DraftTarget::Thread { thread },
        (None, Some(launch)) => DraftTarget::Launch(Box::new(from_json(&launch)?)),
        (None, None) => return Err(Error::corrupt("draft without a target")),
    };
    let prompt: Prompt = from_json(&row.get::<_, String>(3)?)?;
    Ok(DraftSummary {
        id: row.get(0)?,
        target,
        preview: prompt.preview(),
        updated_at: row.get(4)?,
        revision: row.get::<_, i64>(5)?.cast_unsigned(),
    })
}

pub(super) fn thread_draft_id(db: &Connection, thread: ThreadId) -> Result<Option<DraftId>, Error> {
    Ok(db
        .prepare_cached("SELECT id FROM drafts WHERE thread = ?1")?
        .query_row([thread], |row| row.get(0))
        .optional()?)
}

pub(super) fn read_draft(db: &Connection, draft: DraftId) -> Result<Option<DraftBody>, Error> {
    db.prepare_cached("SELECT revision, prompt FROM drafts WHERE id = ?1")?
        .query_row([draft], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .optional()?
        .map(|(revision, prompt)| {
            Ok(DraftBody {
                revision: revision.cast_unsigned(),
                prompt: from_json(&prompt)?,
            })
        })
        .transpose()
}

pub(super) fn summaries(db: &Connection) -> Result<Vec<DraftSummary>, Error> {
    let mut statement = db.prepare_cached(&format!("{SUMMARY} ORDER BY updated_at DESC"))?;
    let mut rows = statement.query([])?;
    let mut summaries = Vec::new();
    while let Some(row) = rows.next()? {
        summaries.push(summary_row(row)?);
    }
    Ok(summaries)
}

pub(super) fn summary(db: &Connection, draft: DraftId) -> Result<Option<DraftSummary>, Error> {
    db.prepare_cached(&format!("{SUMMARY} WHERE id = ?1"))?
        .query([draft])?
        .next()?
        .map(summary_row)
        .transpose()
}

impl Workspace {
    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<DraftBody>, Error> {
        self.db.read(move |db| read_draft(db, draft)).await
    }

    /// Saves a draft and returns the revision it committed. A thread keeps
    /// one draft, so saving another replaces it.
    pub(crate) async fn save_draft(&self, draft: Draft) -> Result<u64, Error> {
        self.db
            .write(move |tx| {
                let (thread, launch) = match &draft.target {
                    DraftTarget::Thread { thread } => {
                        store::require_thread(tx, *thread)?;
                        let replaced =
                            thread_draft_id(tx, *thread)?.filter(|previous| *previous != draft.id);
                        if let Some(previous) = replaced {
                            tx.execute("DELETE FROM drafts WHERE id = ?1", [previous])?;
                        }
                        (Some(*thread), None)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?)),
                };
                Ok(tx
                    .prepare_cached(
                        "INSERT INTO drafts (id, thread, launch, prompt, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT (id) DO UPDATE SET thread = excluded.thread,
                            launch = excluded.launch, prompt = excluded.prompt,
                            updated_at = excluded.updated_at, revision = revision + 1
                         RETURNING revision",
                    )?
                    .query_row(
                        params![
                            draft.id,
                            thread,
                            launch,
                            json(&draft.prompt)?,
                            draft.updated_at
                        ],
                        |row| row.get::<_, i64>(0),
                    )?
                    .cast_unsigned())
            })
            .await
    }

    pub(crate) async fn delete_draft(&self, draft: DraftId) -> Result<(), Error> {
        self.db
            .write(move |tx| {
                tx.execute("DELETE FROM drafts WHERE id = ?1", [draft])?;
                Ok(())
            })
            .await
    }
}
