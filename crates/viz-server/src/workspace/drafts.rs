//! Unsent drafts: one per existing thread, any number for threads not yet
//! launched. Each save or delete is a workspace delta, so every client's
//! sidebar and composer follow.

use viz_protocol::{Draft, DraftId, DraftLaunch, DraftTarget, ThreadId};

use super::{
    Workspace,
    notifications::EntityChange,
    sql::{Conn, Row, exec, row, rows},
    store::{self, from_json, json},
};
use crate::error::Error;

const COLUMNS: &str = "id, thread, launch, prompt, updated_at";

impl Workspace {
    pub(crate) async fn list_drafts(&self) -> Result<Vec<Draft>, Error> {
        self.db
            .read(|db| {
                rows(
                    db,
                    &format!("SELECT {COLUMNS} FROM drafts ORDER BY updated_at DESC"),
                    [],
                )?
                .map(|mut row| decode(&mut row))
                .collect()
            })
            .await
    }

    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<Draft>, Error> {
        self.db
            .read(move |db| {
                row(
                    db,
                    &format!("SELECT {COLUMNS} FROM drafts WHERE id = ?1"),
                    [draft.into()],
                )?
                .map(|mut row| decode(&mut row))
                .transpose()
            })
            .await
    }

    pub(crate) async fn save_draft(&self, draft: Draft) -> Result<(), Error> {
        let id = draft.id;
        let replaced = self
            .db
            .write_tx(move |tx| {
                let (thread, launch) = match &draft.target {
                    DraftTarget::Thread { thread } => {
                        store::require(tx, *thread)?;
                        (Some(*thread), None)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?)),
                };
                let replaced = match thread {
                    Some(thread) => replace_thread_draft(tx, thread, draft.id)?,
                    None => Vec::new(),
                };
                exec(
                    tx,
                    "INSERT INTO drafts (id, thread, launch, prompt, updated_at)
                    VALUES (?1, ?2, ?3, ?4, ?5)
                    ON CONFLICT(id) DO UPDATE SET thread = excluded.thread,
                        launch = excluded.launch, prompt = excluded.prompt,
                        updated_at = excluded.updated_at",
                    [
                        draft.id.into(),
                        thread.into(),
                        launch.into(),
                        json(&draft.prompt)?.into(),
                        draft.updated_at.into(),
                    ],
                )?;
                Ok(replaced)
            })
            .await?;
        for draft in replaced {
            self.emit_entity(EntityChange::DraftRemoved(draft));
        }
        self.emit_entity(EntityChange::DraftUpsert(id));
        Ok(())
    }

    pub(crate) async fn delete_draft(&self, draft: DraftId) -> Result<(), Error> {
        self.db
            .write(move |db| {
                exec(db, "DELETE FROM drafts WHERE id = ?1", [draft.into()])?;
                Ok(())
            })
            .await?;
        self.emit_entity(EntityChange::DraftRemoved(draft));
        Ok(())
    }
}

/// Deletes `thread`'s draft unless it is `keep`, returning what it removed.
fn replace_thread_draft(db: &Conn, thread: ThreadId, keep: DraftId) -> Result<Vec<DraftId>, Error> {
    let removed = rows(
        db,
        "SELECT id FROM drafts WHERE thread = ?1 AND id <> ?2",
        [thread.into(), keep.into()],
    )?
    .map(|row| row.id(0))
    .collect::<Result<Vec<DraftId>, Error>>()?;
    exec(
        db,
        "DELETE FROM drafts WHERE thread = ?1 AND id <> ?2",
        [thread.into(), keep.into()],
    )?;
    Ok(removed)
}

fn decode(row: &mut Row) -> Result<Draft, Error> {
    let target = match (row.opt_id::<ThreadId>(1)?, row.opt_str(2)?) {
        (Some(thread), _) => DraftTarget::Thread { thread },
        (None, Some(launch)) => DraftTarget::Launch(Box::new(from_json::<DraftLaunch>(&launch)?)),
        (None, None) => return Err(Error::corrupt("draft without a target")),
    };
    Ok(Draft {
        id: row.id(0)?,
        target,
        prompt: from_json(&row.str(3)?)?,
        updated_at: row.i64(4)?,
    })
}
