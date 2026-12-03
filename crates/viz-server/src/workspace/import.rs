//! Open a harness's saved sessions as threads.
//!
//! The harness lists the sessions it saved for a directory. Importing one
//! loads it in a disposable process and records the history it replays as
//! finished runs, so the thread reads and hands off like one viz ran
//! from the start. The thread then resumes the same session.

use std::{ops::Range, path::Path, sync::Arc};

use rusqlite::{Connection, OptionalExtension as _, params};
use viz_protocol::{
    HarnessSession, HarnessSessions, ImportSession, Launched, ListHarnessSessions, Prompt, RunEnd,
    RunId, ThreadId,
};

use super::{
    Workspace,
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
            .read(move |db| ws.checkout_for(db, project.as_deref()))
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
            .read(move |db| {
                saved
                    .into_iter()
                    .map(|session| {
                        Ok(HarnessSession {
                            thread: bound(db, &harness, &session.id)?,
                            cwd: session.cwd.display().to_string(),
                            id: session.id,
                            title: session.title,
                            updated_at: session.updated_at,
                        })
                    })
                    .collect::<Result<Vec<_>, Error>>()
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
            .read(move |db| {
                if let Some(thread) = bound(db, &harness_name, &session_id)? {
                    return Ok(Err(Launched { thread, run: None }));
                }
                Ok(Ok(ws.checkout_for(db, project.as_deref())?))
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
        let derived_title = if input.title.is_none() {
            turns
                .first()
                .map(|turn| super::decisions::titles::from_prompt(&turn.prompt))
                .filter(|title| !title.is_empty())
        } else {
            None
        };
        let turns = prepare_turns(self, &input.session, turns).await?;
        let ws = Arc::clone(self);
        let thread = self
            .db
            .write(move |tx| {
                if let Some(thread) = bound(tx, &harness_name, &input.session)? {
                    return Ok(thread);
                }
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
                )?;
                if let Some(title) = derived_title.as_deref() {
                    store::set_title(tx, thread, title)?;
                }
                super::attachments::link_media_blobs(tx, thread, &extracted)?;
                persist_turns(tx, thread, &input.session, &turns)?;
                tx.after(move || {
                    drop((turns, extracted));
                    ws.relist(thread);
                    ws.kick(thread, true);
                });
                Ok(thread)
            })
            .await?;
        Ok(Launched { thread, run: None })
    }
}

struct ImportedTurn {
    prompt: Prompt,
    start: (NewEntry, PreparedEntry),
    /// This turn's publications in [`ImportedTurns::entries`].
    entries: Range<usize>,
    end: (NewEntry, PreparedEntry),
    answer: String,
}

struct ImportedTurns {
    turns: Vec<ImportedTurn>,
    entries: Vec<Publication>,
}

async fn prepare_turns(
    ws: &Workspace,
    session: &str,
    turns: Vec<viz_acp::LoadedTurn>,
) -> Result<ImportedTurns, Error> {
    let mut publisher = Publisher::default();
    let mut prepared = Vec::with_capacity(turns.len());
    for turn in turns {
        let prompt = Prompt::new(turn.prompt);
        let start = NewEntry::Prompt {
            prompt: prompt.clone(),
        };
        let end = NewEntry::Run(RunEnd {
            stop_reason: Some(viz_protocol::StopReason::EndTurn),
            error: None,
            error_kind: viz_protocol::RunErrorKind::General,
            answer: Some(turn.answer.clone()),
            usage: None,
        });
        let start_payload = PreparedEntry::stage(&ws.blobs, &start).await?;
        let end_payload = PreparedEntry::stage(&ws.blobs, &end).await?;
        let first = publisher.len();
        for output in turn.entries {
            publisher.push(ws, None, session, output).await?;
        }
        prepared.push(ImportedTurn {
            prompt,
            start: (start, start_payload),
            entries: first..publisher.len(),
            end: (end, end_payload),
            answer: turn.answer,
        });
    }
    Ok(ImportedTurns {
        turns: prepared,
        entries: publisher.finish(),
    })
}

fn persist_turns(
    db: &Connection,
    thread: ThreadId,
    session: &str,
    imported: &ImportedTurns,
) -> Result<(), Error> {
    for turn in &imported.turns {
        let prompt = store::append_entry(db, thread, &turn.start.0, &turn.start.1)?;
        for entry in &imported.entries[turn.entries.clone()] {
            entry.publish(db, thread, session)?;
        }
        let end = store::append_entry(db, thread, &turn.end.0, &turn.end.1)?;
        db.execute(
            "INSERT INTO runs (id, thread, kind, status, prompt, prompt_entry, end_entry, answer)
             VALUES (?1, ?2, 'prompt', 'completed', ?3, ?4, ?5, ?6)",
            params![
                RunId::new(),
                thread,
                store::json(&turn.prompt)?,
                prompt,
                end,
                turn.answer
            ],
        )?;
    }
    Ok(())
}

/// The thread already bound to a harness's saved session.
fn bound(db: &Connection, harness: &str, session: &str) -> Result<Option<ThreadId>, Error> {
    Ok(db
        .prepare_cached(
            "SELECT id FROM threads
             WHERE json_extract(session, '$.session_id') = ?2 AND harness = ?1 LIMIT 1",
        )?
        .query_row(params![harness, session], |row| row.get(0))
        .optional()?)
}
