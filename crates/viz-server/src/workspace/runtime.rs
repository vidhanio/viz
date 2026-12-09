//! ACP effect interpreter for claimed prompts and the harness's autonomous
//! turns, which share one turn loop in `viz-acp`.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::sync::Arc;

use viz_protocol::{StopReason, ThreadId};

use super::{
    Workspace,
    db::Tx,
    runs::{self, Claimed, RunError, Settlement, Signals, Stop, TurnEnd},
    sessions::{Bound, SessionSlot, persist_snapshot},
    supervisor::{ThreadInbox, Turn},
    threads,
    threads::{Handoff, StoredThread},
    transcript::{PreparedEntry, Publisher},
};
use crate::{
    acp::{Finished, Follow, Outcome, Output, Prompt, Retry, Session, SessionSnapshot},
    error::Error,
    wire::{NewEntry, RunId, RunStatus},
    workspace::threads::Reason,
};

impl Workspace {
    /// Saves output the harness sent on its own as a turn of its own, before
    /// pending input is claimed. It runs through the same loop as a prompt
    /// ([`Session::follow`]); pending steering input steers it, ending it once
    /// no tools are open. Content racing the next prompt is folded into that
    /// prompt's transcript, with patches still applied to the original tool
    /// entries. The harness acts on its own, so the turn occupies its checkout
    /// only when the worktree is not being removed.
    pub(super) async fn continue_idle(
        self: &Arc<Self>,
        thread: ThreadId,
        mailbox: &mut ThreadInbox,
        session: &Session,
    ) -> Result<(), Error> {
        if !session.has_idle_updates().await || mailbox.lifetime().is_cancelled() {
            return Ok(());
        }
        // The harness already produced this work, so an autonomous turn has
        // no queue position and may temporarily exceed a group's active count.
        let begun = self
            .db
            .write(async move |tx| {
                if !threads::thread_exists(tx, thread).await? {
                    return Ok(None);
                }
                let (run, entry) = runs::begin_unprompted(tx, thread).await?;
                Ok(Some((run, entry, runs::has_queue(tx, thread).await?)))
            })
            .await?;
        let Some((run, entry, queued)) = begun else {
            return Ok(());
        };
        let mut turn = Turn::new(run, mailbox.lifetime());
        if queued {
            turn.steer.cancel();
        }
        let id = session.id();
        let (finished, unresolved) = mailbox
            .drive(
                self,
                thread,
                Some(&turn),
                Box::pin(session.follow(
                    Follow {
                        turn: entry.to_string(),
                        cancel: turn.cancel.clone(),
                        steer: turn.steer.clone(),
                    },
                    |entries, live, snapshot| {
                        self.publish(thread, run, id, entries, live, snapshot)
                    },
                )),
            )
            .await;
        turn.unresolved = unresolved;
        let result = self.finish(thread, &turn, Ok(finished)).await;
        if let Err(error) = &result {
            self.abandon(thread, run, error).await;
        }
        result
    }

    /// Commit the turn's final transcript, snapshot, end entry, request
    /// withdrawal, and run status in one writer transaction.
    ///
    /// The stop decision is read from `runs.stop_requested_at` inside that
    /// transaction, so the turn's response and a stop have one order. Before
    /// the transaction, the final entries and end entry are staged; nothing
    /// they contain is durable until it commits. A prompt failure is settled
    /// here too; only staging or transaction errors are left to `abandon`.
    #[expect(
        clippy::too_many_lines,
        reason = "turn finish orders usage, entry, settlement, and wakeups"
    )]
    pub(super) async fn finish(
        self: &Arc<Self>,
        thread: ThreadId,
        turn: &Turn,
        finished: Result<Finished, Error>,
    ) -> Result<(), Error> {
        let run = turn.run;
        // A prompt that failed after the turn began still has a real outcome
        // to settle. Only `finish`'s own staging or transaction errors are
        // left for `abandon`.
        let (end, output) = match finished {
            Ok(Finished { outcome, output }) => (
                turn_end(outcome.map_err(Error::from)).map_err(|error| run_error(&error)),
                Some(output),
            ),
            Err(error) => (Err(run_error(&error)), None),
        };
        if self.closing.is_cancelled() {
            // Shutdown cut the turn short. It stays running, exactly as after
            // a crash, so startup recovery is the one place that settles it
            // and queues its continuation. Its last output is kept.
            if let Some(output) = output {
                self.publish(
                    thread,
                    run,
                    &output.session,
                    output.entries,
                    None,
                    output.snapshot,
                )
                .await?;
            }
            return Ok(());
        }
        let settlement = runs::decide_settle(
            Signals {
                steered: turn.steer.is_cancelled(),
            },
            end,
        );
        let natural_end =
            PreparedEntry::stage(&self.blobs, &NewEntry::Run(settlement.end.clone())).await?;
        let (session, mut entries, snapshot) = match output {
            Some(output) => (output.session, output.entries, output.snapshot),
            None => (String::new(), Vec::new(), None),
        };
        self.blobs.extract_media(&mut entries, None).await?;
        let mut publisher = Publisher::default();
        for entry in entries {
            publisher.push(self, thread, &session, entry).await?;
        }
        let publications = publisher.finish();
        let unresolved = turn.unresolved.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                // Settled already, by recovery: only the turn's bookkeeping is
                // left. A stop does not settle, so a running run here is still
                // the attempt this turn owns.
                let current = runs::status(tx, thread, run).await? == Some(RunStatus::Running);
                let relist = if current {
                    for id in unresolved {
                        super::requests::withdraw_gone(tx, thread, id, false).await?;
                    }
                    let watched = tx.is_watched(thread);
                    runs::settle_turn(
                        tx,
                        thread,
                        run,
                        runs::SettlementBatch {
                            session: &session,
                            publications: &publications,
                            snapshot,
                            catalog: &ws.catalog,
                            natural: settlement,
                            natural_end: &natural_end,
                            watched,
                        },
                    )
                    .await?
                } else {
                    false
                };
                tx.set_live(thread, None)?;
                tx.after(move || {
                    if current && relist {
                        ws.relist(thread);
                    }
                    if current {
                        ws.settled(thread);
                    }
                });
                Ok(())
            })
            .await
    }

    /// Fallback when [`Self::finish`] fails: a run left `running` would make
    /// every later `claim` on the thread violate `runs_one_running_per_thread`.
    /// Settles it as orphaned, with its end entry, lifecycle, and follow-ups,
    /// like any other run; only if that fails too is it marked failed with a
    /// bare update.
    pub(super) async fn abandon(self: &Arc<Self>, thread: ThreadId, run: RunId, error: &Error) {
        let message = format!("settling the run failed: {}", viz_rpc::report(error));
        // Each write publishes its own settlement once it commits, so a
        // cancelled caller cannot leave a settled run unannounced.
        let ws = Arc::clone(self);
        let announce = move |tx: &mut Tx<'_>| -> Result<(), Error> {
            tx.set_live(thread, None)?;
            tx.after(move || {
                ws.settled(thread);
            });
            Ok(())
        };
        let fallback = announce.clone();
        let settled = self
            .db
            .write(async move |tx| {
                if runs::status(tx, thread, run).await? != Some(RunStatus::Running) {
                    return Ok(());
                }
                let watched = tx.is_watched(thread);
                runs::settle_simple(tx, thread, run, Settlement::orphaned(), watched).await?;
                announce(tx)?;
                Ok(())
            })
            .await;
        if let Err(settling) = settled {
            tracing::warn!(%thread, %run, %settling, "settling an abandoned run");
            if let Err(error) = self
                .db
                .write(async move |tx| {
                    runs::mark_unsettled(tx, run, &message).await?;
                    fallback(tx)?;
                    Ok(())
                })
                .await
            {
                tracing::error!(%thread, %run, error = &error as &dyn std::error::Error, "could not fail an unsettled run");
            }
        }
    }

    /// The interrupted prompt a run retries, with its attachments in place.
    async fn retry_files(
        &self,
        thread: ThreadId,
        retry: Option<runs::Retried>,
    ) -> Result<Option<(runs::Retried, Vec<viz_acp::StoredAttachment>)>, Error> {
        let Some(retry) = retry else {
            return Ok(None);
        };
        let dest = self.attachment_dir(thread).join(retry.run.to_string());
        let files = self
            .blobs
            .materialize(&dest, retry.prompt.attachments().collect())
            .await?;
        Ok(Some((retry, files)))
    }

    pub(super) async fn prompt(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        claim: Claimed,
        turn: &Turn,
    ) -> Result<Finished, Error> {
        let Bound { session, .. } = self.session(thread, slot, &turn.cancel).await?;
        let dest = self.attachment_dir(thread).join(claim.id.to_string());
        let files = self
            .blobs
            .materialize(&dest, claim.prompt.attachments().collect())
            .await?;
        let retry = self.retry_files(thread, claim.retry).await?;
        let prompt = claim.prompt;
        let (cwd, handoff, saved) = self
            .db
            .read(async move |db| {
                let binding = StoredThread::require(db, thread).await?.into_binding();
                let handoff = match binding.session.handoff.as_ref() {
                    Some(from) => {
                        Some(handoff_note(db, thread, &binding.checkout.cwd, from).await?)
                    }
                    None => None,
                };
                Ok((binding.checkout.cwd, handoff, binding.session))
            })
            .await?;
        let id = session.id().to_owned();
        let id = id.as_str();
        let finished = session
            .prompt(
                Prompt {
                    prompt: &prompt,
                    handoff: handoff.as_deref(),
                    cwd: std::path::Path::new(&cwd),
                    turn: claim.entry.to_string(),
                    attachments: &files,
                    cancel: turn.cancel.clone(),
                    steer: turn.steer.clone(),
                    retry: retry.as_ref().map(|(retry, files)| Retry {
                        turn: retry.entry.to_string(),
                        prompt: &retry.prompt,
                        attachments: files,
                    }),
                },
                |entries, live, snapshot| {
                    self.publish(thread, claim.id, id, entries, live, snapshot)
                },
            )
            .await?;
        let restorable = session.is_restorable().then_some(id);
        let handoff_consumed = saved.handoff.is_some()
            && finished
                .outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.stop_reason != StopReason::Cancelled);
        let pending_handoff = saved.handoff.filter(|_| !handoff_consumed);
        if restorable != saved.session_id.as_deref() || handoff_consumed {
            self.persist_session_binding(thread, restorable.map(str::to_owned), pending_handoff)
                .await?;
        }
        Ok(finished)
    }

    /// Commits a turn's new transcript entries and session state, and shows
    /// its live tail to watchers. Output from a run the worker has moved past
    /// is dropped.
    #[expect(
        clippy::too_many_arguments,
        reason = "the turn publication carries its independent protocol fields"
    )]
    async fn publish(
        self: &Arc<Self>,
        thread: ThreadId,
        run: RunId,
        session: &str,
        mut entries: Vec<Output>,
        mut live: Option<viz_acp::LiveTurn>,
        snapshot: Option<SessionSnapshot>,
    ) -> Result<(), Error> {
        self.blobs
            .extract_media(&mut entries, live.as_mut())
            .await?;
        let mut publisher = Publisher::default();
        for entry in entries {
            publisher.push(self, thread, session, entry).await?;
        }
        let prepared = publisher.finish();
        let session = session.to_owned();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if runs::status(tx, thread, run).await? != Some(RunStatus::Running) {
                    return Ok(());
                }
                let persisted = !prepared.is_empty() || snapshot.is_some();
                let relist = match snapshot {
                    Some(snapshot) => {
                        persist_snapshot(tx, thread, snapshot, None, &ws.catalog).await?
                    }
                    None => false,
                };
                for entry in &prepared {
                    entry.publish(tx, thread, &session).await?;
                }
                tx.set_live(thread, live)?;
                tx.after(move || {
                    if relist {
                        ws.relist(thread);
                    } else if persisted {
                        ws.changed(Some(thread));
                    }
                });
                Ok(())
            })
            .await
    }
}

/// The structured failure a prompt returned, preserving its harness reason
/// and certainty. A local failure may still have let the harness run the
/// prompt; it has no provider classification of its own.
fn run_error(error: &Error) -> RunError {
    let failure = if let Error::Harness(harness) = error {
        viz_acp::run_failure(harness)
    } else {
        viz_protocol::RunFailure {
            reason: viz_protocol::RunFailureReason::HarnessLost,
            certainty: viz_protocol::RunFailureCertainty::PossiblyExecuted,
            retry_at: None,
        }
    };
    RunError {
        message: viz_rpc::report(error),
        failure,
    }
}

fn turn_end(outcome: Result<Outcome, Error>) -> Result<TurnEnd, Error> {
    let Outcome {
        answer,
        stop_reason,
        usage,
    } = outcome?;
    Ok(TurnEnd {
        answer,
        stop: match &stop_reason {
            StopReason::Cancelled => Stop::Cancelled,
            StopReason::Refusal => Stop::Refused,
            StopReason::EndTurn
            | StopReason::MaxTokens
            | StopReason::MaxTurnRequests
            | StopReason::Steered
            | StopReason::Error
            | StopReason::Interrupted
            | StopReason::Other(_) => Stop::Finished,
        },
        reason: Some(stop_reason),
        usage,
    })
}

/// Load the durable turns for the first prompt after a move.
async fn handoff_note(
    db: &mut sqlx::SqliteConnection,
    thread: ThreadId,
    cwd: &str,
    handoff: &Handoff,
) -> Result<String, Error> {
    let turns = runs::handoff_turns(db, thread, threads::HANDOFF_BYTES).await?;
    let reason = match handoff {
        Handoff::Moved { from } => Reason::Moved { from, to: cwd },
        Handoff::Reopened => Reason::Reopened,
    };
    Ok(threads::note(
        reason,
        turns
            .iter()
            .map(|turn| (turn.prompt.as_str(), turn.answer.as_str())),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use viz_protocol::{
        Body, EntryData, RequestBody, RunFailure, RunFailureCertainty, RunFailureReason, RunState,
        Segment, StopReason, StopScope, StopThread, Stopped, ThreadId, TranscriptEntry,
    };

    use super::*;
    use crate::{
        config::Config,
        wire::RunStatus,
        workspace::{
            entry_store,
            ids::StoredId,
            runs::{Stop, TurnEnd},
            threads, transcript,
        },
    };

    struct Fixture {
        _dir: TempDir,
        ws: Arc<Workspace>,
    }

    impl Fixture {
        async fn open() -> Self {
            let dir = tempfile::tempdir().expect("temporary directory");
            let state = dir.path().join("state");
            let cwd = dir.path().join("cwd");
            std::fs::create_dir_all(&cwd).expect("working directory");
            let config = Config {
                environment: "test".to_owned(),
                cwd,
                state_dir: state,
                socket: dir.path().join("viz.sock"),
                default_harness: None,
                harnesses: BTreeMap::new(),
                environments: BTreeMap::new(),
                quota_groups: BTreeMap::new(),
            };
            let (ws, _inbox) = Workspace::open(&config).await.expect("workspace");
            Self { _dir: dir, ws }
        }

        /// A thread with one running prompt, as a worker would have claimed it.
        async fn running_run(&self) -> (ThreadId, RunId) {
            let thread = ThreadId::new();
            let cwd = self.ws.cwd.to_string_lossy().into_owned();
            self.ws
                .db
                .write(async move |tx| {
                    let thread_id = StoredId::stored(thread);
                    let now = crate::workspace::now();
                    sqlx::query!(
                        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
                         VALUES (?1, '', 0, 'echo', ?2, ?3)",
                        thread_id,
                        cwd,
                        now,
                    )
                    .execute(&mut **tx)
                    .await?;
                    let run = RunId::new();
                    let run_id = StoredId::stored(run);
                    let thread_id = StoredId::stored(thread);
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_text)
                         VALUES (?1, ?2, 'prompt', 'running', 'prompt')",
                        run_id,
                        thread_id,
                    )
                    .execute(&mut **tx)
                    .await?;
                    Ok((thread, run))
                })
                .await
                .expect("seed run")
        }

        async fn queued_run(&self, thread: ThreadId) -> RunId {
            let run = RunId::new();
            self.ws
                .db
                .write(async move |tx| {
                    let run_id = StoredId::stored(run);
                    let thread_id = StoredId::stored(thread);
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_text)
                         VALUES (?1, ?2, 'prompt', 'queued', 'queued prompt')",
                        run_id,
                        thread_id,
                    )
                    .execute(&mut **tx)
                    .await?;
                    Ok(())
                })
                .await
                .expect("seed queued run");
            run
        }

        fn turn(run: RunId) -> Turn {
            Turn::new(run, &CancellationToken::new())
        }

        async fn finish(&self, thread: ThreadId, run: RunId) -> Result<(), Error> {
            let turn = Self::turn(run);
            let finished = Finished {
                outcome: Ok(Outcome {
                    answer: "the answer".to_owned(),
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }),
                output: viz_acp::FinalOutput {
                    session: "session".to_owned(),
                    entries: vec![answer()],
                    snapshot: None,
                },
            };
            self.ws.finish(thread, &turn, Ok(finished)).await
        }

        async fn finish_error(
            &self,
            thread: ThreadId,
            run: RunId,
            error: Error,
        ) -> Result<(), Error> {
            let turn = Self::turn(run);
            self.ws.finish(thread, &turn, Err(error)).await
        }

        async fn stop(&self, thread: ThreadId, run: RunId) -> Stopped {
            self.ws
                .stop(StopThread {
                    thread,
                    scope: StopScope::Run { run },
                })
                .await
                .expect("stop")
        }

        async fn settle_natural(
            &self,
            thread: ThreadId,
            run: RunId,
            publications: Vec<transcript::Publication>,
            natural: Settlement,
        ) -> Result<(), Error> {
            let catalog = self.ws.catalog.clone();
            self.ws
                .db
                .write(async move |tx| {
                    let natural_end = PreparedEntry::inline(&NewEntry::Run(natural.end.clone()))?;
                    runs::settle_turn(
                        tx,
                        thread,
                        run,
                        runs::SettlementBatch {
                            session: "session",
                            publications: &publications,
                            snapshot: None,
                            catalog: &catalog,
                            natural,
                            natural_end: &natural_end,
                            watched: false,
                        },
                    )
                    .await
                    .map(drop)
                })
                .await
        }

        async fn row(
            &self,
            run: RunId,
        ) -> (
            Option<RunStatus>,
            Option<i64>,
            Option<LateOutcome>,
            Option<Vec<u8>>,
        ) {
            let (status, requested_at, late_outcome, end_entry) = self
                .ws
                .db
                .read(async move |db| {
                    let stored_run = run.stored();
                    let row = sqlx::query!(
                        "SELECT status, stop_requested_at, end_entry FROM runs WHERE id = ?1",
                        stored_run,
                    )
                    .fetch_one(&mut *db)
                    .await?;
                    let late_outcome = sqlx::query!(
                        "SELECT stop_reason, answer, error, failure_reason, failure_certainty,
                                retry_at
                         FROM run_late_outcomes WHERE run = ?1",
                        stored_run,
                    )
                    .fetch_optional(&mut *db)
                    .await?
                    .map(|late| {
                        Ok::<_, Error>(LateOutcome {
                            stop_reason: late.stop_reason,
                            answer: late.answer,
                            error: late.error,
                            failure: runs::decode_failure(
                                late.failure_reason,
                                late.failure_certainty,
                                late.retry_at,
                            )?,
                        })
                    })
                    .transpose()?;
                    Ok((
                        row.status,
                        row.stop_requested_at,
                        late_outcome,
                        row.end_entry,
                    ))
                })
                .await
                .expect("run row");
            let status = Some(runs::decode_status(&status).expect("stored status"));
            (status, requested_at, late_outcome, end_entry)
        }

        async fn entries(&self, thread: ThreadId) -> Vec<EntryData> {
            self.ws
                .db
                .read(async move |db| {
                    let stored_thread = thread.stored();
                    let rows = sqlx::query_scalar!(
                        "SELECT data FROM entries WHERE thread = ?1 ORDER BY seq",
                        stored_thread,
                    )
                    .fetch_all(&mut *db)
                    .await?;
                    rows.into_iter()
                        .map(|data| entry_store::decode(data.as_bytes()))
                        .collect()
                })
                .await
                .expect("entries")
        }
    }

    /// The harness outcome a run kept after a stop won.
    #[derive(Debug)]
    struct LateOutcome {
        stop_reason: Option<String>,
        answer: Option<String>,
        error: Option<String>,
        failure: Option<RunFailure>,
    }

    fn answer() -> Output {
        Output::Entry(Box::new(TranscriptEntry {
            key: "answer".to_owned(),
            order: 0,
            body: Body::Text(Segment {
                text: "the answer".to_owned(),
                message: "answer".to_owned(),
                started_at: Some(1),
                ended_at: Some(1),
            }),
        }))
    }

    fn finished() -> Settlement {
        runs::decide_settle(
            Signals { steered: false },
            Ok(TurnEnd {
                answer: "the answer".to_owned(),
                stop: Stop::Finished,
                reason: Some(StopReason::EndTurn),
                usage: None,
            }),
        )
    }

    async fn stage(ws: &Arc<Workspace>, thread: ThreadId) -> Vec<transcript::Publication> {
        let mut publisher = Publisher::default();
        publisher
            .push(ws, thread, "session", answer())
            .await
            .expect("stage answer");
        publisher.finish()
    }

    /// A stop committed first settles the run cancelled even though the
    /// response arrived, and keeps the response as evidence.
    #[tokio::test]
    async fn stop_first_wins_and_keeps_the_response() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        let stopped = fixture.stop(thread, run).await;
        assert_eq!(stopped.run, Some(run));
        assert_eq!(stopped.state, Some(RunState::Running));

        let publications = stage(&fixture.ws, thread).await;
        fixture
            .settle_natural(thread, run, publications, finished())
            .await
            .expect("settle");

        let (status, requested_at, late_outcome, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Cancelled));
        assert!(requested_at.is_some(), "the stop intent was not durable");
        let late_outcome = late_outcome.expect("the late outcome was not kept as evidence");
        assert_eq!(late_outcome.answer.as_deref(), Some("the answer"));
        assert_eq!(late_outcome.stop_reason.as_deref(), Some("end_turn"));
        assert!(late_outcome.error.is_none());
        assert!(end_entry.is_some());

        let entries = fixture.entries(thread).await;
        assert_eq!(entries.len(), 2);
        let EntryData::Transcript(first) = &entries[0] else {
            panic!("the answer was not committed first");
        };
        let Body::Text(text) = &first.body else {
            panic!("the first entry is not the answer");
        };
        assert_eq!(text.text, "the answer");
        let EntryData::Run(end) = &entries[1] else {
            panic!("the run end entry is not last");
        };
        assert_eq!(end.stop_reason, Some(StopReason::Cancelled));
        assert!(end.answer.is_none());
    }

    /// A turn or all-scope stop addresses the running attempt, not a later
    /// queued run that happens to be the thread's latest row.
    #[tokio::test]
    async fn a_turn_stop_returns_the_running_attempt() {
        for scope in [StopScope::Turn, StopScope::All] {
            let fixture = Fixture::open().await;
            let (thread, active) = fixture.running_run().await;
            let queued = fixture.queued_run(thread).await;
            let stopped = fixture
                .ws
                .stop(StopThread { thread, scope })
                .await
                .expect("stop");
            assert_eq!(stopped.run, Some(active), "scope {scope:?}");
            assert_eq!(stopped.state, Some(RunState::Running), "scope {scope:?}");
            assert_eq!(
                fixture.row(queued).await.0,
                Some(RunStatus::Cancelled),
                "scope {scope:?}"
            );
            let draft = fixture
                .ws
                .read_draft(viz_protocol::DraftId::for_thread(thread))
                .await
                .expect("read draft body")
                .expect("draft body");
            assert_eq!(draft.prompt.text, "queued prompt");
        }
    }

    /// Only prompts that reached the harness are part of its session: a
    /// prompt stopped while still queued neither calls for a handoff nor
    /// appears in one.
    #[tokio::test]
    async fn a_handoff_carries_only_dispatched_prompts() {
        let fixture = Fixture::open().await;
        let (thread, active) = fixture.running_run().await;
        let queued = fixture.queued_run(thread).await;
        fixture
            .ws
            .stop(StopThread {
                thread,
                scope: StopScope::All,
            })
            .await
            .expect("stop");
        assert_eq!(fixture.row(queued).await.0, Some(RunStatus::Cancelled));
        let history = async |fixture: &Fixture| {
            fixture
                .ws
                .db
                .read(async move |db| {
                    Ok((
                        runs::has_history(db, thread).await?,
                        runs::handoff_turns(db, thread, threads::HANDOFF_BYTES).await?,
                    ))
                })
                .await
                .expect("history")
        };
        let (dispatched, turns) = history(&fixture).await;
        assert!(!dispatched && turns.is_empty(), "nothing was sent yet");

        let active_key = StoredId::stored(active);
        fixture
            .ws
            .db
            .write(async move |tx| {
                sqlx::query!(
                    "UPDATE runs SET prompt_entry = randomblob(16) WHERE id = ?1",
                    active_key,
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
            .expect("dispatch the active run");
        fixture.finish(thread, active).await.expect("finish");
        let (dispatched, turns) = history(&fixture).await;
        assert!(dispatched);
        let prompts: Vec<_> = turns.iter().map(|turn| turn.prompt.as_str()).collect();
        assert_eq!(prompts, ["prompt"]);
    }

    /// A prompt that fails after the turn began settles failed with its real
    /// error, instead of falling through to the orphaned fallback.
    #[tokio::test]
    async fn a_prompt_error_is_settled_with_its_message() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .finish_error(
                thread,
                run,
                Error::Harness(viz_acp::Error::Closed(
                    "opening the session failed".to_owned(),
                )),
            )
            .await
            .expect("settle prompt failure");

        let (status, _, late_outcome, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Failed));
        assert!(late_outcome.is_none());
        assert!(end_entry.is_some());
        let entries = fixture.entries(thread).await;
        let Some(EntryData::Run(end)) = entries.last() else {
            panic!("the failed settlement did not append an end entry");
        };
        assert!(
            end.error
                .as_deref()
                .is_some_and(|error| error.contains("opening the session failed")),
            "the real prompt error was lost: {end:?}"
        );
        assert_eq!(
            end.failure,
            Some(RunFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
            })
        );
        assert!(end.answer.is_none());
    }

    /// A turn that failed after it began still commits its final output, so
    /// the answer the harness produced is not discarded with the error.
    #[tokio::test]
    async fn a_begun_prompt_error_keeps_its_final_output() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        let turn = Fixture::turn(run);
        let finished = Finished {
            outcome: Err(viz_acp::Error::FrameTooLarge),
            output: viz_acp::FinalOutput {
                session: "session".to_owned(),
                entries: vec![answer()],
                snapshot: None,
            },
        };
        fixture
            .ws
            .finish(thread, &turn, Ok(finished))
            .await
            .expect("settle begun failure");

        let (status, _, late_outcome, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Failed));
        assert!(late_outcome.is_none());
        assert!(end_entry.is_some());
        let entries = fixture.entries(thread).await;
        assert!(entries.iter().any(|entry| matches!(
            entry,
            EntryData::Transcript(TranscriptEntry {
                body: Body::Text(text),
                ..
            }) if text.text == "the answer"
        )));
        let Some(EntryData::Run(end)) = entries.last() else {
            panic!("the failed settlement did not append an end entry");
        };
        assert!(end.error.is_some());
        assert_eq!(
            end.failure,
            Some(RunFailure {
                reason: RunFailureReason::Invalid,
                certainty: RunFailureCertainty::NotDelivered,
                retry_at: None,
            }),
            "the harness classification was replaced with a generic failure"
        );
    }

    /// A stop that committed first keeps the losing outcome's structured
    /// failure as evidence while the run itself settles cancelled.
    #[tokio::test]
    async fn stop_first_keeps_the_late_outcomes_structured_failure() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture.stop(thread, run).await;

        let failure = RunFailure {
            reason: RunFailureReason::RateLimited,
            certainty: RunFailureCertainty::PossiblyExecuted,
            retry_at: Some(1_800_000_000_000),
        };
        let natural = runs::decide_settle(
            Signals { steered: false },
            Err(RunError {
                message: "the harness hit its rate limit".to_owned(),
                failure: failure.clone(),
            }),
        );
        fixture
            .settle_natural(thread, run, Vec::new(), natural)
            .await
            .expect("settle after stop");

        let (status, _, late_outcome, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Cancelled));
        let late_outcome = late_outcome.expect("the losing outcome was not kept");
        assert_eq!(
            late_outcome.failure,
            Some(failure),
            "the late outcome lost its structured failure"
        );
        assert_eq!(
            late_outcome.error.as_deref(),
            Some("the harness hit its rate limit")
        );
        assert!(end_entry.is_some());
        let entries = fixture.entries(thread).await;
        let Some(EntryData::Run(end)) = entries.last() else {
            panic!("the stop settlement did not append an end entry");
        };
        assert_eq!(end.stop_reason, Some(StopReason::Cancelled));
        assert!(end.failure.is_none(), "the stop took the failure's outcome");
    }

    /// A settlement committed first keeps the response, and a later stop is a
    /// no-op returning that settled outcome.
    #[tokio::test]
    async fn settlement_first_makes_a_later_stop_a_noop() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        let publications = stage(&fixture.ws, thread).await;
        fixture
            .settle_natural(thread, run, publications, finished())
            .await
            .expect("settle");

        let stopped = fixture.stop(thread, run).await;
        assert_eq!(stopped.run, Some(run));
        assert_eq!(
            stopped.state,
            Some(RunState::Completed {
                answer: Some("the answer".to_owned())
            })
        );
        let (status, requested_at, late_outcome, _) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Completed));
        assert!(requested_at.is_none(), "a settled run took a stop intent");
        assert!(late_outcome.is_none());
        assert_eq!(fixture.entries(thread).await.len(), 2);
    }

    /// Recovery settles a run that had a committed stop intent as cancelled.
    #[tokio::test]
    async fn recovery_settles_a_stopped_run_as_cancelled() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .ws
            .db
            .write(async move |tx| runs::cancel(tx, thread, StopScope::Run { run }).await)
            .await
            .expect("stop");
        fixture
            .ws
            .db
            .write(async |tx| runs::recover(tx).await)
            .await
            .expect("recover");

        let (status, _, _, _) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Cancelled));
        let entries = fixture.entries(thread).await;
        let Some(EntryData::Run(end)) = entries.last() else {
            panic!("recovery did not append a run end entry");
        };
        assert_eq!(end.stop_reason, Some(StopReason::Cancelled));
    }

    /// A question cannot be admitted between a stop commit and the worker
    /// observing its in-memory signal.
    #[tokio::test]
    async fn a_durable_stop_refuses_a_late_question() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .ws
            .db
            .write(async move |tx| runs::cancel(tx, thread, StopScope::Run { run }).await)
            .await
            .expect("stop intent");
        let admitted = fixture
            .ws
            .admit_request(
                thread,
                run,
                RequestBody::Question {
                    message: "should not be admitted".to_owned(),
                    fields: Vec::new(),
                },
            )
            .await
            .expect("admission query");
        assert!(admitted.is_none());
        let pending: i64 = fixture
            .ws
            .db
            .read(async move |db| {
                let stored_run = run.stored();
                Ok(sqlx::query_scalar!(
                    "SELECT COUNT(*) FROM run_requests WHERE run = ?1",
                    stored_run,
                )
                .fetch_one(&mut *db)
                .await?)
            })
            .await
            .expect("pending requests");
        assert_eq!(pending, 0);
    }

    /// The bare fallback still honors a durable stop that committed before
    /// the normal orphaned settlement failed.
    #[tokio::test]
    async fn the_fallback_settles_a_stopped_run_cancelled() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .ws
            .db
            .write(async move |tx| runs::cancel(tx, thread, StopScope::Run { run }).await)
            .await
            .expect("stop intent");
        fixture
            .ws
            .db
            .write(async |db| {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_end_entry BEFORE INSERT ON entries BEGIN
                         SELECT RAISE(ABORT, 'injected end entry failure');
                     END;",
                )
                .execute(&mut **db)
                .await?;
                Ok(())
            })
            .await
            .expect("trigger");
        fixture
            .ws
            .abandon(
                thread,
                run,
                &Error::Unavailable("injected settlement failure".to_owned()),
            )
            .await;

        let (status, _, _, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Cancelled));
        assert!(end_entry.is_none());
        assert_eq!(fixture.entries(thread).await, Vec::new());
    }

    /// A failed settlement transaction leaves neither the answer entry nor a
    /// terminal run: both commit together or not at all.
    #[tokio::test]
    async fn a_failed_settlement_rolls_back_the_final_batch() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .ws
            .db
            .write(async |db| {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_settlement BEFORE UPDATE ON runs
                     WHEN NEW.status <> 'running' BEGIN
                         SELECT RAISE(ABORT, 'injected settlement failure');
                     END;",
                )
                .execute(&mut **db)
                .await?;
                Ok(())
            })
            .await
            .expect("trigger");

        let settled = fixture.finish(thread, run).await;
        assert!(
            settled.is_err(),
            "the injected settlement failure was ignored"
        );

        let (status, _, _, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Running));
        assert!(end_entry.is_none());
        assert!(
            fixture.entries(thread).await.is_empty(),
            "the answer entry survived the rolled-back settlement"
        );
    }
}
