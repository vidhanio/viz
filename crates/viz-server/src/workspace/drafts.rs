//! Typed storage for unsent thread and launch drafts.

use toasty::Model;
use toasty_core::driver::operation::TransactionMode;
use uuid::Uuid;
use viz_protocol::{Draft, DraftId, DraftTarget, ThreadId};

use super::{
    Workspace,
    notifications::EntityChange,
    store::{from_json, json},
};
use crate::error::Error;

#[derive(Debug, Model)]
#[table = "drafts"]
pub(super) struct StoredDraft {
    #[key]
    id: Vec<u8>,
    #[unique]
    thread: Option<Vec<u8>>,
    launch: Option<String>,
    prompt: String,
    updated_at: i64,
}

impl Workspace {
    pub(crate) async fn list_drafts(&self) -> Result<Vec<Draft>, Error> {
        self.db
            .orm_read(async |db| {
                StoredDraft::all()
                    .order_by(StoredDraft::fields().updated_at().desc())
                    .exec(db)
                    .await?
                    .into_iter()
                    .map(decode)
                    .collect()
            })
            .await
    }

    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<Draft>, Error> {
        self.db
            .orm_read(async move |db| {
                StoredDraft::filter_by_id(draft.as_uuid().as_bytes().to_vec())
                    .first()
                    .exec(db)
                    .await?
                    .map(decode)
                    .transpose()
            })
            .await
    }

    pub(crate) async fn save_draft(&self, draft: Draft) -> Result<(), Error> {
        let id = draft.id;
        let replaced = self
            .db
            .orm_write(async move |db| {
                let mut tx = db
                    .transaction_builder()
                    .mode(TransactionMode::Immediate)
                    .begin()
                    .await?;
                let (thread, launch, replaced) = match &draft.target {
                    DraftTarget::Thread { thread } => {
                        let key = thread.as_uuid().as_bytes().to_vec();
                        let exists = toasty::sql::query("SELECT 1 FROM threads WHERE id = ?1")
                            .bind(key.clone())
                            .exec(&mut tx)
                            .await?;
                        if exists.is_empty() {
                            return Err(Error::NoThread(*thread));
                        }
                        let previous = StoredDraft::filter(
                            StoredDraft::fields().thread().eq(Some(key.clone())),
                        )
                        .first()
                        .exec(&mut tx)
                        .await?;
                        let replaced = previous
                            .map(|row| uuid(&row.id).map(DraftId::from_uuid))
                            .transpose()?
                            .filter(|previous| *previous != id);
                        if let Some(previous) = replaced {
                            StoredDraft::delete_by_id(
                                &mut tx,
                                previous.as_uuid().as_bytes().to_vec(),
                            )
                            .await?;
                        }
                        (Some(key), None, replaced)
                    }
                    DraftTarget::Launch(launch) => (None, Some(json(launch)?), None),
                };
                StoredDraft::upsert_by_id(id.as_uuid().as_bytes().to_vec())
                    .thread(thread)
                    .launch(launch)
                    .prompt(json(&draft.prompt)?)
                    .updated_at(draft.updated_at)
                    .exec(&mut tx)
                    .await?;
                tx.commit().await?;
                Ok(replaced)
            })
            .await?;
        if let Some(draft) = replaced {
            self.emit_entity(EntityChange::DraftRemoved(draft));
        }
        self.emit_entity(EntityChange::DraftUpsert(id));
        Ok(())
    }

    pub(crate) async fn delete_draft(&self, draft: DraftId) -> Result<(), Error> {
        self.db
            .orm_write(async move |db| {
                StoredDraft::delete_by_id(db, draft.as_uuid().as_bytes().to_vec()).await?;
                Ok(())
            })
            .await?;
        self.emit_entity(EntityChange::DraftRemoved(draft));
        Ok(())
    }
}

fn uuid(bytes: &[u8]) -> Result<Uuid, Error> {
    Uuid::from_slice(bytes).map_err(Error::corrupt)
}

fn decode(row: StoredDraft) -> Result<Draft, Error> {
    let target = match (row.thread, row.launch) {
        (Some(thread), _) => DraftTarget::Thread {
            thread: ThreadId::from_uuid(uuid(&thread)?),
        },
        (None, Some(launch)) => DraftTarget::Launch(Box::new(from_json(&launch)?)),
        (None, None) => return Err(Error::corrupt("draft without a target")),
    };
    Ok(Draft {
        id: DraftId::from_uuid(uuid(&row.id)?),
        target,
        prompt: from_json(&row.prompt)?,
        updated_at: row.updated_at,
    })
}
