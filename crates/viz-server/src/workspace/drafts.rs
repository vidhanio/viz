//! Typed storage for unsent thread and launch drafts.

use std::sync::Arc;

use toasty::{Executor, Model};
use uuid::Uuid;
use viz_protocol::{Draft, DraftId, DraftTarget, ThreadId};

use super::{
    Workspace,
    notifications::EntityChange,
    store::{StoredThread, from_json, json},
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

pub(super) async fn thread_draft_id(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<Option<DraftId>, Error> {
    let fields = StoredDraft::fields();
    StoredDraft::filter(
        fields
            .thread()
            .eq(Some(thread.as_uuid().as_bytes().to_vec())),
    )
    .select(fields.id())
    .first()
    .exec(db)
    .await?
    .map(|id| uuid(&id).map(DraftId::from_uuid))
    .transpose()
}

impl Workspace {
    pub(crate) async fn list_drafts(&self) -> Result<Vec<Draft>, Error> {
        self.db
            .orm_read(move |db| {
                Box::pin(async move {
                    {
                        StoredDraft::all()
                            .order_by(StoredDraft::fields().updated_at().desc())
                            .exec(db)
                            .await?
                            .into_iter()
                            .map(decode)
                            .collect()
                    }
                })
            })
            .await
    }

    pub(crate) async fn read_draft(&self, draft: DraftId) -> Result<Option<Draft>, Error> {
        self.db
            .orm_read(move |db| {
                Box::pin(async move {
                    {
                        StoredDraft::filter_by_id(draft.as_uuid().as_bytes().to_vec())
                            .first()
                            .exec(db)
                            .await?
                            .map(decode)
                            .transpose()
                    }
                })
            })
            .await
    }

    pub(crate) async fn save_draft(self: &Arc<Self>, draft: Draft) -> Result<(), Error> {
        let id = draft.id;
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    let (thread, launch, replaced) = match &draft.target {
                        DraftTarget::Thread { thread } => {
                            let key = thread.as_uuid().as_bytes().to_vec();
                            let exists = StoredThread::filter_by_id(key.clone())
                                .count()
                                .exec(tx)
                                .await?;
                            if exists == 0 {
                                return Err(Error::NoThread(*thread));
                            }
                            let previous = StoredDraft::filter(
                                StoredDraft::fields().thread().eq(Some(key.clone())),
                            )
                            .first()
                            .exec(tx)
                            .await?;
                            let replaced = previous
                                .map(|row| uuid(&row.id).map(DraftId::from_uuid))
                                .transpose()?
                                .filter(|previous| *previous != id);
                            if let Some(previous) = replaced {
                                StoredDraft::delete_by_id(
                                    tx,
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
                        .exec(tx)
                        .await?;
                    Ok(replaced)
                })
            },
            move |ws, replaced| {
                if let Some(draft) = *replaced {
                    ws.emit_entity(EntityChange::DraftRemoved(draft));
                }
                ws.emit_entity(EntityChange::DraftUpsert(id));
            },
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn delete_draft(self: &Arc<Self>, draft: DraftId) -> Result<(), Error> {
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    StoredDraft::delete_by_id(tx, draft.as_uuid().as_bytes().to_vec()).await?;
                    Ok(())
                })
            },
            move |ws, ()| ws.emit_entity(EntityChange::DraftRemoved(draft)),
        )
        .await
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
