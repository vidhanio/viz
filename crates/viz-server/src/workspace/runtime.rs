//! ACP effect interpreter for claimed prompts and the harness's autonomous
//! turns, which share one turn loop in `viz-acp`.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::sync::Arc;

use viz_protocol::ThreadId;

use super::{
    Workspace, admission, attachments,
    db::Tx,
    runs::{self, Claimed},
    sessions::{Bound, SessionSlot, persist_snapshot},
    store::{Handoff, PreparedEntry, Publisher, StoredThread},
    worker::{Driver, Turn},
};
use crate::{
    acp::{
        Finished, Follow, Outcome, Output, Prompt, Session, SessionSnapshot, StopReason,
        stop_reason_name,
    },
    error::Error,
    wire::{NewEntry, RunId, RunStatus},
    workspace::decisions::{
        handoff::{self, Reason},
        runs::{self as decisions, RunError, Settlement, Signals, Stop, TurnEnd},
    },
};

impl Workspace {
    /// Saves output the harness sent on its own as a turn of its own, before
    /// queued input is claimed. It runs through the same loop as a prompt
    /// ([`Session::follow`]); queued input steers it, ending it once no tools
    /// are open. Content racing the next prompt is folded into that prompt's
    /// transcript, with patches still applied to the original tool entries.
    /// The harness acts on its own, so the turn occupies its checkout only
    /// when the worktree is not being removed.
    pub(super) async fn continue_idle(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
        session: &Session,
    ) -> Result<(), Error> {
        if !session.has_idle_updates() || driver.lifetime.is_cancelled() {
            return Ok(());
        }
        // The harness already produced this work, so admission must not drop
        // it as if it were a new queued execution. An autonomous turn has no
        // queue position and may temporarily exceed a group's active count.
        let Some((turn, entry, _occupancy)) = self.begin_continuation(thread, driver).await? else {
            return Ok(());
        };
        let run = turn.run;
        // Input queued before the run began never steered it.
        if self.has_queued_runs(thread).await? {
            turn.steer.cancel();
        }
        let id = session.id();
        let finished = driver
            .interpret(
                &turn,
                // The turn loop is large; keep it off the worker's stack.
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
        let result = self.finish(thread, driver, &turn, Ok(finished)).await;
        if let Err(error) = &result {
            self.abandon(thread, driver, run, error).await;
        }
        result
    }

    async fn has_queued_runs(&self, thread: ThreadId) -> Result<bool, Error> {
        self.db.read(move |db| runs::has_queue(db, thread)).await
    }

    /// Claims a run only while its checkout can be occupied.
    async fn begin_continuation(
        &self,
        thread: ThreadId,
        driver: &Arc<Driver>,
    ) -> Result<Option<(Turn, viz_protocol::EntryId, super::git::Occupancy)>, Error> {
        let root = self.turn_root(thread).await?;
        let writer = Arc::clone(driver);
        let reservations = Arc::clone(&self.reservations);
        let begun = self
            .db
            .write(move |tx| {
                if writer.lifetime.is_cancelled() {
                    return Ok(None);
                }
                let Some(occupancy) = reservations.occupy(root.as_deref()) else {
                    return Ok(None);
                };
                let (run, entry) = runs::begin_unprompted(tx, thread)?;
                let turn = writer.begin(run);
                Ok(Some((turn, entry, occupancy)))
            })
            .await;
        if begun.is_err() {
            driver.end();
        }
        begun
    }

    /// Commit the turn's final transcript, snapshot, end entry, request
    /// withdrawal, and run status in one writer transaction.
    ///
    /// The stop decision is read from `runs.stop_requested_at` inside that
    /// transaction, so the turn's response and a stop have one order. Before
    /// the transaction, the final entries and end entry are staged; nothing
    /// they contain is durable until it commits. A prompt failure is settled
    /// here too; only staging or transaction errors are left to `abandon`.
    pub(super) async fn finish(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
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
        let settlement = decisions::settle(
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
        let extracted = attachments::extract_media_blobs(self, &mut entries, None).await?;
        let mut publisher = Publisher::default();
        for entry in entries {
            publisher.push(self, Some(thread), &session, entry).await?;
        }
        let publications = publisher.finish();
        let driver = Arc::clone(driver);
        let requests = Arc::clone(&self.requests);
        let updates = Arc::clone(&self.updates);
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                // Settled already, by recovery: only the turn's bookkeeping is
                // left. A stop does not settle, so a running run here is still
                // the attempt this turn owns.
                let current = runs::status(tx, thread, run)? == Some(RunStatus::Running);
                let relist = if current {
                    runs::settle_turn(
                        tx,
                        thread,
                        run,
                        runs::SettlementBatch {
                            session: &session,
                            publications: &publications,
                            media: &extracted,
                            snapshot,
                            natural: settlement,
                            natural_end: &natural_end,
                            watched: updates.is_watched(thread),
                        },
                    )?
                } else {
                    false
                };
                let waiters = if current {
                    admission::released(tx, run)?
                } else {
                    Vec::new()
                };
                tx.after(move || {
                    drop((publications, extracted, natural_end));
                    driver.end();
                    requests.release_run(run);
                    let _ = updates.live(thread, None);
                    if current {
                        if relist {
                            ws.relist(thread);
                        }
                        ws.settled(thread);
                    }
                    for waiter in waiters {
                        ws.workers.wake(waiter);
                    }
                });
                Ok(())
            })
            .await
    }

    /// Fallback when [`Self::finish`] fails: a run left `running` would make
    /// every later `claim` on the thread violate the `runs_active` index.
    /// Settles it as orphaned, with its end entry, lifecycle, and follow-ups,
    /// like any other run; only if that fails too is it marked failed with a
    /// bare update.
    pub(super) async fn abandon(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
        run: RunId,
        error: &Error,
    ) {
        let message = format!("settling the run failed: {}", viz_rpc::report(error));
        let watched = self.updates.is_watched(thread);
        // Each write publishes its own settlement once it commits, so a
        // cancelled caller cannot leave a settled run unannounced.
        let ws = Arc::clone(self);
        let announce = move |tx: &mut Tx<'_>, waiters: Vec<ThreadId>| {
            tx.after(move || {
                let _ = ws.updates.live(thread, None);
                ws.settled(thread);
                for waiter in waiters {
                    ws.workers.wake(waiter);
                }
            });
        };
        let fallback = announce.clone();
        let settled = self
            .db
            .write(move |tx| {
                if runs::status(tx, thread, run)? != Some(RunStatus::Running) {
                    return Ok(());
                }
                runs::settle_simple(tx, thread, run, Settlement::orphaned(), watched)?;
                announce(tx, admission::released(tx, run)?);
                Ok(())
            })
            .await;
        if let Err(settling) = settled {
            tracing::warn!(%thread, %run, %settling, "settling an abandoned run");
            if let Err(error) = self
                .db
                .write(move |tx| {
                    runs::mark_unsettled(tx, run, &message)?;
                    fallback(tx, admission::released(tx, run)?);
                    Ok(())
                })
                .await
            {
                tracing::error!(%thread, %run, error = &error as &dyn std::error::Error, "could not fail an unsettled run");
            }
        }
        driver.end();
        self.requests.release_run(run);
    }

    pub(super) async fn prompt(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        claim: Claimed,
        turn: &Turn,
    ) -> Result<Finished, Error> {
        let Bound { session, .. } = self.session(thread, slot, &turn.cancel).await?;
        let files =
            attachments::materialize(self, thread, claim.id, claim.prompt.attachments().collect())
                .await?;
        let prompt = claim.prompt;
        let (cwd, handoff, saved) = self
            .db
            .read(move |db| {
                let binding = StoredThread::require(db, thread)?.into_binding();
                let handoff = binding
                    .session
                    .handoff
                    .as_ref()
                    .map(|from| handoff_note(db, thread, &binding.checkout.cwd, from))
                    .transpose()?;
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
    async fn publish(
        self: &Arc<Self>,
        thread: ThreadId,
        run: RunId,
        session: &str,
        mut entries: Vec<Output>,
        mut live: Option<viz_acp::LiveTurn>,
        snapshot: Option<SessionSnapshot>,
    ) -> Result<(), Error> {
        let current = move |ws: &Self| {
            ws.workers
                .get(thread)
                .is_some_and(|driver| driver.is_current(run))
        };
        if !current(self) {
            return Ok(());
        }
        let extracted = attachments::extract_media_blobs(self, &mut entries, live.as_mut()).await?;
        let mut publisher = Publisher::default();
        for entry in entries {
            publisher.push(self, Some(thread), session, entry).await?;
        }
        let prepared = publisher.finish();
        let session = session.to_owned();
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                if !current(&ws) {
                    return Ok(());
                }
                let persisted = !prepared.is_empty() || snapshot.is_some();
                attachments::link_media_blobs(tx, thread, &extracted)?;
                let relist = match snapshot {
                    Some(snapshot) => persist_snapshot(tx, thread, snapshot, None)?,
                    None => false,
                };
                for entry in &prepared {
                    entry.publish(tx, thread, &session)?;
                }
                tx.after(move || {
                    drop((prepared, extracted));
                    let delta = ws.updates.live(thread, live);
                    if relist {
                        ws.relist(thread);
                    } else if persisted {
                        ws.changed(Some(thread));
                    } else if let Some(delta) = delta {
                        ws.live_delta(thread, delta);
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
    let failure = match error {
        Error::Harness(error) => viz_acp::run_failure(error),
        _ => viz_protocol::RunFailure {
            reason: viz_protocol::RunFailureReason::HarnessLost,
            certainty: viz_protocol::RunFailureCertainty::PossiblyExecuted,
            retry_at: None,
        },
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
        stop: match stop_reason {
            StopReason::Cancelled => Stop::Cancelled,
            StopReason::Refusal => Stop::Refused,
            _ => Stop::Finished,
        },
        reason: Some(stop_reason_name(stop_reason)),
        usage,
    })
}

/// Load the durable turns for the first prompt after a move.
fn handoff_note(
    db: &rusqlite::Connection,
    thread: ThreadId,
    cwd: &str,
    handoff: &Handoff,
) -> Result<String, Error> {
    let turns = runs::replay_prompts(db, thread, true)?;
    let reason = match handoff {
        Handoff::Moved { from } => Reason::Moved { from, to: cwd },
        Handoff::Reopened => Reason::Reopened,
    };
    Ok(handoff::note(
        reason,
        turns
            .iter()
            .map(|turn| (turn.prompt.as_str(), turn.answer.as_str())),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rusqlite::params;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use viz_protocol::{
        Body, EntryData, IdempotencyKey, Prompt as ProtocolPrompt, RequestBody, RunEnd, RunFailure,
        RunFailureCertainty, RunFailureReason, RunState, Segment, StopReason, StopScope,
        StopThread, Stopped, ThreadId, TranscriptEntry,
    };

    use super::*;
    use crate::{
        config::Config,
        rpc::Principal,
        wire::RunStatus,
        workspace::{
            decisions::runs::{Stop, TurnEnd},
            store,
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
            let ws = Workspace::open(&config).await.expect("workspace");
            Self { _dir: dir, ws }
        }

        /// A thread with one running prompt, as a worker would have claimed it.
        async fn running_run(&self) -> (ThreadId, RunId) {
            let thread = ThreadId::new();
            let cwd = self.ws.cwd.to_string_lossy().into_owned();
            let session = store::json(&store::SavedSession::default()).expect("session");
            let prompt = store::json(&ProtocolPrompt::new("prompt")).expect("prompt");
            self.ws
                .db
                .write(move |tx| {
                    tx.execute(
                        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, session)
                         VALUES (?1, '', 0, 'echo', ?2, ?3, ?4)",
                        params![thread, cwd, store::now(), session],
                    )?;
                    let run = RunId::new();
                    tx.execute(
                        "INSERT INTO runs (id, thread, kind, status, prompt)
                         VALUES (?1, ?2, 'prompt', 'running', ?3)",
                        params![run, thread, prompt],
                    )?;
                    Ok((thread, run))
                })
                .await
                .expect("seed run")
        }

        async fn queued_run(&self, thread: ThreadId) -> RunId {
            let prompt = store::json(&ProtocolPrompt::new("queued prompt")).expect("prompt");
            let run = RunId::new();
            self.ws
                .db
                .write(move |tx| {
                    tx.execute(
                        "INSERT INTO runs (id, thread, kind, status, prompt)
                         VALUES (?1, ?2, 'prompt', 'queued', ?3)",
                        params![run, thread, prompt],
                    )?;
                    Ok(())
                })
                .await
                .expect("seed queued run");
            run
        }

        fn turn(run: RunId) -> Turn {
            Turn {
                run,
                cancel: CancellationToken::new(),
                steer: CancellationToken::new(),
            }
        }

        async fn finish(&self, thread: ThreadId, run: RunId) -> Result<(), Error> {
            let driver = self.ws.driver(thread).expect("driver");
            let turn = Self::turn(run);
            let finished = Finished {
                outcome: Ok(Outcome {
                    answer: "the answer".to_owned(),
                    stop_reason: viz_acp::StopReason::EndTurn,
                    usage: None,
                }),
                output: viz_acp::FinalOutput {
                    session: "session".to_owned(),
                    entries: vec![answer()],
                    snapshot: None,
                },
            };
            self.ws.finish(thread, &driver, &turn, Ok(finished)).await
        }

        async fn finish_error(
            &self,
            thread: ThreadId,
            run: RunId,
            error: Error,
        ) -> Result<(), Error> {
            let driver = self.ws.driver(thread).expect("driver");
            let turn = Self::turn(run);
            self.ws.finish(thread, &driver, &turn, Err(error)).await
        }

        async fn stop(&self, thread: ThreadId, run: RunId, key: &IdempotencyKey) -> Stopped {
            self.ws
                .stop(
                    Principal::Local,
                    StopThread {
                        thread,
                        scope: StopScope::Run { run },
                        request_id: Some(key.clone()),
                    },
                )
                .await
                .expect("stop")
        }

        async fn settle_natural(
            &self,
            thread: ThreadId,
            run: RunId,
            publications: Vec<store::Publication>,
            natural: Settlement,
        ) -> Result<(), Error> {
            self.ws
                .db
                .write(move |tx| {
                    let natural_end = PreparedEntry::inline(&NewEntry::Run(natural.end.clone()))?;
                    runs::settle_turn(
                        tx,
                        thread,
                        run,
                        runs::SettlementBatch {
                            session: "session",
                            publications: &publications,
                            media: &[],
                            snapshot: None,
                            natural,
                            natural_end: &natural_end,
                            watched: false,
                        },
                    )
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
            Option<RunEnd>,
            Option<Vec<u8>>,
        ) {
            let (status, requested_at, late_outcome, end_entry) = self
                .ws
                .db
                .read(move |db| {
                    Ok(db.query_row(
                        "SELECT status, stop_requested_at, late_outcome, end_entry
                         FROM runs WHERE id = ?1",
                        [run],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get(3)?,
                            ))
                        },
                    )?)
                })
                .await
                .expect("run row");
            let status = Some(runs::decode_status(&status).expect("stored status"));
            let late_outcome = late_outcome
                .map(|json| store::from_json::<RunEnd>(&json))
                .transpose()
                .expect("stored late outcome");
            (status, requested_at, late_outcome, end_entry)
        }

        async fn entries(&self, thread: ThreadId) -> Vec<EntryData> {
            self.ws
                .db
                .read(move |db| {
                    db.prepare("SELECT data FROM entries WHERE thread = ?1 ORDER BY seq")?
                        .query_map([thread], |row| row.get::<_, String>(0))?
                        .map(|data| store::from_json::<EntryData>(&data?))
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .expect("entries")
        }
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
        decisions::settle(
            Signals { steered: false },
            Ok(TurnEnd {
                answer: "the answer".to_owned(),
                stop: Stop::Finished,
                reason: Some(StopReason::EndTurn),
                usage: None,
            }),
        )
    }

    async fn stage(ws: &Arc<Workspace>, thread: ThreadId) -> Vec<store::Publication> {
        let mut publisher = Publisher::default();
        publisher
            .push(ws, Some(thread), "session", answer())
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
        let key = IdempotencyKey::generate();
        let stopped = fixture.stop(thread, run, &key).await;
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
        assert_eq!(late_outcome.stop_reason, Some(StopReason::EndTurn));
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

        // Replaying the key returns the original receipt, not the settled
        // state; a new key sees the settled outcome and changes nothing.
        assert_eq!(fixture.stop(thread, run, &key).await, stopped);
        let later = fixture.stop(thread, run, &IdempotencyKey::generate()).await;
        assert_eq!(later.state, Some(RunState::Cancelled));
        assert_eq!(fixture.row(run).await.0, Some(RunStatus::Cancelled));
        assert_eq!(fixture.entries(thread).await.len(), 2);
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
                .stop(
                    Principal::Local,
                    StopThread {
                        thread,
                        scope,
                        request_id: Some(IdempotencyKey::generate()),
                    },
                )
                .await
                .expect("stop");
            assert_eq!(stopped.run, Some(active), "scope {scope:?}");
            assert_eq!(stopped.state, Some(RunState::Running), "scope {scope:?}");
            let expected = if scope == StopScope::All {
                RunStatus::Cancelled
            } else {
                RunStatus::Queued
            };
            assert_eq!(
                fixture.row(queued).await.0,
                Some(expected),
                "scope {scope:?}"
            );
        }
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
        let driver = fixture.ws.driver(thread).expect("driver");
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
            .finish(thread, &driver, &turn, Ok(finished))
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
        let key = IdempotencyKey::generate();
        fixture.stop(thread, run, &key).await;

        let failure = RunFailure {
            reason: RunFailureReason::RateLimited,
            certainty: RunFailureCertainty::PossiblyExecuted,
            retry_at: Some(1_800_000_000_000),
        };
        let natural = decisions::settle(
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

        let key = IdempotencyKey::generate();
        let stopped = fixture.stop(thread, run, &key).await;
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

    /// A key is bound to the stop it first described: reusing it for another
    /// scope or thread is rejected rather than returning a stale receipt.
    #[tokio::test]
    async fn a_stop_key_is_bound_to_its_input() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        let key = IdempotencyKey::generate();
        fixture.stop(thread, run, &key).await;
        let reused = fixture
            .ws
            .stop(
                Principal::Local,
                StopThread {
                    thread,
                    scope: StopScope::All,
                    request_id: Some(key.clone()),
                },
            )
            .await;
        assert!(
            matches!(reused, Err(Error::Invalid(_))),
            "a key reused for another scope returned {reused:?}"
        );
        let (other, other_run) = fixture.running_run().await;
        let reused = fixture
            .ws
            .stop(
                Principal::Local,
                StopThread {
                    thread: other,
                    scope: StopScope::Run { run: other_run },
                    request_id: Some(key),
                },
            )
            .await;
        assert!(
            matches!(reused, Err(Error::Invalid(_))),
            "a key reused for another thread returned {reused:?}"
        );
    }

    #[tokio::test]
    async fn recovery_settles_a_stopped_run_as_cancelled() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        fixture
            .ws
            .db
            .write(move |tx| runs::cancel(tx, thread, StopScope::Run { run }))
            .await
            .expect("stop");
        fixture
            .ws
            .db
            .write(|tx| runs::recover(tx))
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
        let driver = fixture.ws.driver(thread).expect("driver");
        let _turn = driver.begin(run);
        fixture
            .ws
            .db
            .write(move |tx| runs::cancel(tx, thread, StopScope::Run { run }))
            .await
            .expect("stop intent");
        assert!(
            !driver.stopping(run),
            "the worker observed the stop before the race could be tested"
        );

        let admitted = fixture
            .ws
            .admits_for_test(
                thread,
                RequestBody::Question {
                    message: "should not be admitted".to_owned(),
                    schema: serde_json::json!({"type": "object"}),
                },
            )
            .await;
        assert!(!admitted);
        let pending: i64 = fixture
            .ws
            .db
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT COUNT(*) FROM run_requests WHERE run = ?1",
                    [run],
                    |row| row.get(0),
                )?)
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
            .write(move |tx| runs::cancel(tx, thread, StopScope::Run { run }))
            .await
            .expect("stop intent");
        fixture
            .ws
            .db
            .write(|db| {
                db.execute_batch(
                    "CREATE TRIGGER fail_end_entry BEFORE INSERT ON entries BEGIN
                         SELECT RAISE(ABORT, 'injected end entry failure');
                     END;",
                )?;
                Ok(())
            })
            .await
            .expect("trigger");
        let driver = fixture.ws.driver(thread).expect("driver");
        fixture
            .ws
            .abandon(
                thread,
                &driver,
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
            .write(|db| {
                db.execute_batch(
                    "CREATE TRIGGER fail_settlement BEFORE UPDATE ON runs
                     WHEN NEW.status <> 'running' BEGIN
                         SELECT RAISE(ABORT, 'injected settlement failure');
                     END;",
                )?;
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
