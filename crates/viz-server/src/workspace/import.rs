//! Open a harness's saved sessions as threads.
//!
//! The harness lists the sessions it saved for a directory. Importing one
//! loads it in a disposable process and records the history it replays as
//! finished runs, so the thread reads, forks and hands off like one viz ran
//! from the start. The thread then resumes the same session.

use std::{path::Path, sync::Arc};

use toasty::{Executor, Json, stmt::Value};
use viz_protocol::{
    EntryId, HarnessSession, HarnessSessions, ImportSession, Launched, ListHarnessSessions, Prompt,
    RunEnd, RunId, ThreadId,
};

use super::{
    Workspace,
    runs::{StoredRun, StoredRunKind, StoredRunStatus},
    sql,
    store::{self, NewThread, PreparedEntry, Publication, Publisher, SavedSession},
};
use crate::{acp, error::Error, wire::NewEntry};

impl Workspace {
    pub(super) async fn harness_sessions(
        self: &Arc<Self>,
        input: ListHarnessSessions,
    ) -> Result<HarnessSessions, Error> {
        let (harness, config) = self.harness(Some(&input.harness))?;
        let harness = harness.to_owned();
        let project = input.project.clone();
        let ws = Arc::clone(self);
        let checkout = self
            .db
            .orm_read(move |db| {
                Box::pin(async move { ws.checkout_for(db, project.as_deref()).await })
            })
            .await?;
        let Some((saved, next)) = acp::saved_sessions(
            &self.harness_processes,
            config,
            Path::new(&checkout.cwd),
            input.cursor,
        )
        .await?
        else {
            return Ok(HarnessSessions {
                supported: false,
                sessions: Vec::new(),
                next: None,
            });
        };
        let sessions = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    let mut sessions = Vec::with_capacity(saved.len());
                    for session in saved {
                        sessions.push(HarnessSession {
                            thread: bound(tx, &harness, &session.id).await?,
                            cwd: session.cwd.display().to_string(),
                            id: session.id,
                            title: session.title,
                            updated_at: session.updated_at,
                        });
                    }
                    Ok(sessions)
                })
            })
            .await?;
        Ok(HarnessSessions {
            supported: true,
            sessions,
            next,
        })
    }

    /// Imports a session, or returns the thread already bound to it.
    pub(super) async fn import(self: &Arc<Self>, input: ImportSession) -> Result<Launched, Error> {
        let (harness, config) = self.harness(Some(&input.harness))?;
        let harness_name = harness.to_owned();
        let session_id = input.session.clone();
        let project = input.project.clone();
        let ws = Arc::clone(self);
        let precheck = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    if let Some(thread) = bound(tx, &harness_name, &session_id).await? {
                        return Ok(Err(Launched { thread, run: None }));
                    }
                    Ok(Ok(ws.checkout_for(tx, project.as_deref()).await?))
                })
            })
            .await?;
        let checkout = match precheck {
            Ok(checkout) => checkout,
            Err(launched) => return Ok(launched),
        };
        let mut turns = acp::load_history(
            &self.harness_processes,
            config,
            Path::new(&checkout.cwd),
            &input.session,
            "import",
        )
        .await?
        .unwrap_or_default();
        let mut extracted = Vec::new();
        for turn in &mut turns {
            extracted.extend(
                super::attachments::extract_media_blobs(self, &mut turn.entries, None).await?,
            );
        }
        self.record_import(input, harness.to_owned(), checkout, turns, extracted)
            .await
    }

    async fn record_import(
        self: &Arc<Self>,
        input: ImportSession,
        harness_name: String,
        checkout: super::decisions::placement::Checkout,
        turns: Vec<viz_acp::LoadedTurn>,
        extracted: Vec<super::attachments::ExtractedMedia>,
    ) -> Result<Launched, Error> {
        let ws = Arc::clone(self);
        let thread = self
            .db
            .orm_write(async move |mut db| {
                if let Some(thread) = bound(&mut db, &harness_name, &input.session).await? {
                    return Ok(thread);
                }
                let derived_title = if input.title.is_none() {
                    turns
                        .first()
                        .map(|turn| super::decisions::titles::from_prompt(&turn.prompt))
                        .filter(|title| !title.is_empty())
                } else {
                    None
                };
                let turns = prepare_turns(&mut db, &ws, &input.session, turns).await?;
                let committed = sql::orm_transaction(&mut db, async |tx| {
                    let thread = store::create_thread_record(
                        &ws.reservations,
                        tx,
                        &NewThread {
                            harness: &harness_name,
                            checkout: &checkout,
                            project: input.project.as_deref(),
                            parent: None,
                            parent_environment: None,
                            title: input.title.as_deref(),
                            session: SavedSession {
                                session_id: Some(input.session.clone()),
                                ..SavedSession::default()
                            },
                        },
                    )
                    .await?;
                    if let Some(title) = derived_title.as_deref() {
                        store::StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
                            .update()
                            .title(title)
                            .exec(tx)
                            .await?;
                    }
                    super::attachments::link_media_blobs(tx, thread, extracted.as_slice()).await?;
                    persist_turns(tx, thread, &input.session, turns.as_slice()).await?;
                    Ok(thread)
                })
                .await;
                let thread = match committed {
                    Ok(thread) => thread,
                    Err(error) => {
                        let mut staged: Vec<_> = extracted
                            .iter()
                            .map(super::attachments::ExtractedMedia::blob_id)
                            .collect();
                        for turn in &turns {
                            staged.extend(turn.start.2.blob_id());
                            staged.extend(turn.end.2.blob_id());
                            staged.extend(
                                turn.entries
                                    .iter()
                                    .flat_map(Publication::blob_ids)
                                    .flatten(),
                            );
                        }
                        super::attachments::release_unadopted(&mut db, &staged).await;
                        return Err(error);
                    }
                };
                drop(turns);
                drop(extracted);
                ws.relist(thread);
                ws.kick(thread, true);
                Ok(thread)
            })
            .await?;
        Ok(Launched { thread, run: None })
    }
}

struct ImportedTurn {
    prompt: Prompt,
    start: (EntryId, NewEntry, PreparedEntry),
    entries: Vec<Publication>,
    end: (EntryId, NewEntry, PreparedEntry),
    answer: String,
}

async fn prepare_turns(
    db: &mut dyn Executor,
    ws: &Workspace,
    session: &str,
    turns: Vec<viz_acp::LoadedTurn>,
) -> Result<Vec<ImportedTurn>, Error> {
    let mut publisher = Publisher::default();
    let mut prepared = Vec::with_capacity(turns.len());
    for turn in turns {
        let start_id = EntryId::new();
        let prompt = Prompt::new(turn.prompt);
        let start = NewEntry::Prompt {
            prompt: prompt.clone(),
        };
        let end = NewEntry::Run(RunEnd {
            stop_reason: Some(viz_protocol::StopReason::EndTurn),
            error: None,
            answer: Some(turn.answer.clone()),
            usage: None,
        });
        let start_payload = PreparedEntry::stage(&ws.blobs, &start).await?;
        let end_payload = PreparedEntry::stage(&ws.blobs, &end).await?;
        let mut entries = Vec::with_capacity(turn.entries.len());
        for output in turn.entries {
            entries.push(
                publisher
                    .prepare(db, &ws.blobs, None, session, output)
                    .await?,
            );
        }
        prepared.push(ImportedTurn {
            prompt,
            start: (start_id, start, start_payload),
            entries,
            end: (EntryId::new(), end, end_payload),
            answer: turn.answer,
        });
    }
    Ok(prepared)
}

async fn persist_turns(
    tx: &mut dyn Executor,
    thread: ThreadId,
    session: &str,
    turns: &[ImportedTurn],
) -> Result<(), Error> {
    for turn in turns {
        let prompt =
            store::append_prepared(tx, thread, turn.start.0, &turn.start.1, &turn.start.2).await?;
        for entry in &turn.entries {
            entry.publish(tx, thread, session).await?;
        }
        let end = store::append_prepared(tx, thread, turn.end.0, &turn.end.1, &turn.end.2).await?;
        StoredRun::create()
            .id(RunId::new().as_uuid().as_bytes().to_vec())
            .thread(thread.as_uuid().as_bytes().to_vec())
            .kind(StoredRunKind::Prompt)
            .status(StoredRunStatus::Completed)
            .position(0)
            .resume(false)
            .prompt(Json(turn.prompt.clone()))
            .prompt_entry(Some(prompt.as_uuid().as_bytes().to_vec()))
            .end_entry(Some(end.as_uuid().as_bytes().to_vec()))
            .answer(Some(turn.answer.clone()))
            .exec(tx)
            .await?;
    }
    Ok(())
}

/// Session identity is stored inside the legacy JSON document.
async fn bound(
    db: &mut dyn Executor,
    harness: &str,
    session: &str,
) -> Result<Option<ThreadId>, Error> {
    let rows = toasty::sql::query(
        "SELECT id FROM threads WHERE harness = ?1 AND json_extract(session, '$.session_id') = ?2 LIMIT 1",
    ).bind(harness).bind(session).exec(db).await?;
    rows.into_iter()
        .next()
        .map(|value| {
            let Value::Record(record) = value else {
                return Err(Error::corrupt("expected bound thread record"));
            };
            let [Value::Bytes(id)] = <[Value; 1]>::try_from(record.fields)
                .map_err(|_| Error::corrupt("unexpected bound thread width"))?
            else {
                return Err(Error::corrupt("unexpected bound thread ID type"));
            };
            Ok(ThreadId::from_uuid(
                uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?,
            ))
        })
        .transpose()
}
