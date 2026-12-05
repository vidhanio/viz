//! ACP effect interpreter for claimed prompts and the harness's autonomous
//! turns, which share one turn loop in `viz-acp`.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::sync::Arc;

use viz_protocol::ThreadId;

use super::{
    Workspace, attachments,
    db::Tx,
    runs::{self, Claimed},
    sessions::{Bound, SessionSlot, persist_snapshot},
    store::{Handoff, PreparedEntry, Publisher, StoredThread},
    worker::{Driver, Turn},
};
use crate::{
    acp::{
        Follow, Outcome, Output, Prompt, Session, SessionSnapshot, StopReason, stop_reason_name,
    },
    error::Error,
    wire::{NewEntry, RunId, RunStatus, ToolCallStatus},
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
        let Some((turn, entry, _occupancy)) = self.begin_continuation(thread, driver).await? else {
            return Ok(());
        };
        let run = turn.run;
        // Input queued before the run began never steered it.
        if self.has_queued_runs(thread).await? {
            turn.steer.cancel();
        }
        let id = session.id();
        let outcome = driver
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
        let result = self
            .finish(
                thread,
                driver,
                &turn,
                turn_end(outcome.map_err(Error::from)),
            )
            .await;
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

    /// Settle the turn's run unless something else already has. Either way
    /// the turn's live view and request waiters end with it.
    pub(super) async fn finish(
        self: &Arc<Self>,
        thread: ThreadId,
        driver: &Arc<Driver>,
        turn: &Turn,
        end: Result<TurnEnd, Error>,
    ) -> Result<(), Error> {
        let run = turn.run;
        let signals = Signals {
            closing: self.closing.is_cancelled(),
            stopped: driver.stopping(run),
            steered: turn.steer.is_cancelled(),
        };
        let settlement = decisions::settle(
            signals,
            end.map_err(|error| {
                let failure = match &error {
                    Error::Harness(error) => viz_acp::run_failure(error),
                    // A local failure may still have let the harness run the
                    // prompt; it has no provider classification of its own.
                    _ => viz_protocol::RunFailure {
                        reason: viz_protocol::RunFailureReason::HarnessLost,
                        certainty: viz_protocol::RunFailureCertainty::PossiblyExecuted,
                        retry_at: None,
                    },
                };
                RunError {
                    message: viz_rpc::report(&error),
                    failure,
                }
            }),
        );
        let prepared =
            PreparedEntry::stage(&self.blobs, &NewEntry::Run(settlement.end.clone())).await?;
        let driver = Arc::clone(driver);
        let requests = Arc::clone(&self.requests);
        let updates = Arc::clone(&self.updates);
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                // Settled already, by a stop or recovery: only the turn's
                // bookkeeping is left.
                let current = runs::status(tx, thread, run)? == Some(RunStatus::Running);
                if current {
                    let watched = updates.is_watched(thread);
                    runs::settle(tx, thread, run, settlement, &prepared, watched)?;
                }
                tx.after(move || {
                    drop(prepared);
                    driver.end();
                    requests.release_run(run);
                    let _ = updates.live(thread, None);
                    if current {
                        ws.settled(thread);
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
        let announce = move |tx: &mut Tx<'_>| {
            tx.after(move || {
                let _ = ws.updates.live(thread, None);
                ws.settled(thread);
            });
        };
        let fallback = announce.clone();
        let settled = self
            .db
            .write(move |tx| {
                if runs::status(tx, thread, run)? != Some(RunStatus::Running) {
                    return Ok(());
                }
                let settlement = Settlement::orphaned();
                let prepared = PreparedEntry::inline(&NewEntry::Run(settlement.end.clone()))?;
                runs::settle(tx, thread, run, settlement, &prepared, watched)?;
                announce(tx);
                Ok(())
            })
            .await;
        if let Err(settling) = settled {
            tracing::warn!(%thread, %run, %settling, "settling an abandoned run");
            if let Err(error) = self
                .db
                .write(move |tx| {
                    runs::mark_failed(tx, thread, run, &message)?;
                    fallback(tx);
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
    ) -> Result<Outcome, Error> {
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
        let outcome = session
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
            .await;
        let restorable = session.is_restorable().then_some(id);
        let handoff_consumed = saved.handoff.is_some()
            && outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.stop_reason != StopReason::Cancelled);
        let pending_handoff = saved.handoff.filter(|_| !handoff_consumed);
        if restorable != saved.session_id.as_deref() || handoff_consumed {
            self.persist_session_binding(thread, restorable.map(str::to_owned), pending_handoff)
                .await?;
        }
        outcome.map_err(Error::from)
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
    ) -> Result<Vec<(String, ToolCallStatus)>, Error> {
        let current = move |ws: &Self| {
            ws.workers
                .get(thread)
                .is_some_and(|driver| driver.is_current(run))
        };
        if !current(self) {
            return Ok(Vec::new());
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
                    return Ok(Vec::new());
                }
                let persisted = !prepared.is_empty() || snapshot.is_some();
                attachments::link_media_blobs(tx, thread, &extracted)?;
                let relist = match snapshot {
                    Some(snapshot) => persist_snapshot(tx, thread, snapshot, None)?,
                    None => false,
                };
                let mut patches = Vec::new();
                for entry in &prepared {
                    patches.extend(entry.publish(tx, thread, &session)?);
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
                Ok(patches)
            })
            .await
    }
}

/// What the harness's answer to a prompt says about the turn.
pub(super) fn turn_end(outcome: Result<Outcome, Error>) -> Result<TurnEnd, Error> {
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
