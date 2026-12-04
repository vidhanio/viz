//! Unsent thread and launch drafts.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{Draft, DraftId, DraftTarget, ThreadId};

use super::{
    Workspace,
    store::{self, from_json, json},
};
use crate::error::Error;

type Raw = (DraftId, Option<ThreadId>, Option<String>, String, i64);

fn raw(row: &Row<'_>) -> rusqlite::Result<Raw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn decode((id, thread, launch, prompt, updated_at): Raw) -> Result<Draft, Error> {
    let target = match (thread, launch) {
        (Some(thread), _) => DraftTarget::Thread { thread },
        (None, Some(launch)) => DraftTarget::Launch(Box::new(from_json(&launch)?)),
        (None, None) => return Err(Error::corrupt("draft without a target")),
    };
    Ok(Draft {
        id,
        target,
        prompt: from_json(&prompt)?,
        updated_at,
    })
}

pub(super) fn thread_draft_id(db: &Connection, thread: ThreadId) -> Result<Option<DraftId>, Error> {
    Ok(db
        .prepare_cached("SELECT id FROM drafts WHERE thread = ?1")?
        .query_row([thread], |row| row.get(0))
        .optional()?)
}

pub(super) fn read_draft(db: &Connection, draft: DraftId) -> Result<Option<Draft>, Error> {
    db.prepare_cached("SELECT id, thread, launch, prompt, updated_at FROM drafts WHERE id = ?1")?
        .query_row([draft], raw)
        .optional()?
        .map(decode)
        .transpose()
}

impl Workspace {
    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<Draft>, Error> {
        self.db.read(move |db| read_draft(db, draft)).await
    }

    /// Saves a draft. A thread keeps one draft, so saving another replaces it.
    pub(crate) async fn save_draft(&self, draft: Draft) -> Result<(), Error> {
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
                tx.execute(
                    "INSERT INTO drafts (id, thread, launch, prompt, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (id) DO UPDATE SET thread = excluded.thread,
                        launch = excluded.launch, prompt = excluded.prompt,
                        updated_at = excluded.updated_at",
                    params![
                        draft.id,
                        thread,
                        launch,
                        json(&draft.prompt)?,
                        draft.updated_at
                    ],
                )?;
                Ok(())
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

fn summary_row(row: &Row<'_>) -> rusqlite::Result<viz_protocol::DraftSummary> {
    Ok(viz_protocol::DraftSummary {
        id: row.get(0)?,
        thread: row.get(1)?,
        updated_at: row.get(2)?,
    })
}

pub(super) fn summaries(db: &Connection) -> Result<Vec<viz_protocol::DraftSummary>, Error> {
    Ok(db
        .prepare_cached("SELECT id, thread, updated_at FROM drafts ORDER BY updated_at DESC")?
        .query_map([], summary_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn summary(
    db: &Connection,
    draft: DraftId,
) -> Result<Option<viz_protocol::DraftSummary>, Error> {
    Ok(db
        .prepare_cached("SELECT id, thread, updated_at FROM drafts WHERE id = ?1")?
        .query_row([draft], summary_row)
        .optional()?)
}
