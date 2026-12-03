//! ACP effect interpreter for claimed prompts and autonomous continuations.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::{collections::HashSet, sync::Arc, time::Duration};

use tokio::time::{Instant, sleep_until};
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
        Outcome, Output, Prompt, Session, SessionSnapshot, StopReason, Transcript, stop_reason_name,
    },
    error::Error,
    wire::{NewEntry, RunId, RunStatus, ToolCallStatus},
    workspace::decisions::{
        handoff::{self, Reason},
        runs::{self as decisions, RunFailure, Settlement, Signals, Stop, TurnEnd},
    },
};

/// ACP sends no stop signal for idle output. Allow four seconds between
/// updates once the continuation has no live tools.
const CONTINUATION_QUIET: Duration = Duration::from_secs(4);

/// A busy continuation must return control even if its tools never finish.
const CONTINUATION_TOOLS: Duration = Duration::from_secs(120);

enum ContinuationEnd {
    Quiet,
    Cancelled,
    ToolDeadline,
    TransportLost,
}

impl ContinuationEnd {
    fn stop(self) -> Result<Stop, Error> {
        match self {
            Self::Quiet => Ok(Stop::Finished),
            Self::Cancelled => Ok(Stop::Cancelled),
            Self::ToolDeadline => {
                Err(viz_acp::Error::Timeout("autonomous continuation tools".to_owned()).into())
            }
            Self::TransportLost => Err(viz_acp::Error::Closed(
                "transport lost during autonomous continuation".to_owned(),
            )
            .into()),
        }
    }
}

fn update_open_patches(open: &mut HashSet<String>, patches: Vec<(String, ToolCallStatus)>) {
    for (id, status) in patches {
        if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
            open.insert(id);
        } else {
            open.remove(&id);
        }
    }
}

impl Workspace {
    /// Persist buffered autonomous output before claiming queued input. While
    /// a continuation is running, queued input takes priority once open tools
    /// finish. Content racing the next prompt is folded into that prompt's
    /// transcript, with patches still applied to the original tool entries.
    /// The harness acts on its own, so the continuation occupies its checkout
    /// only when the worktree is not being removed.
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
        let cancel = &turn.cancel;
        let mut transcript =
            Transcript::new(entry.to_string(), Arc::default()).with_usage(session.latest_usage());
        let result = driver
            .interpret(&turn, async {
                let mut pending = session.idle_updates();
                let mut open_patches = HashSet::new();
                let mut tool_deadline = None;
                let end = 'continuation: loop {
                    let entries = transcript.apply(std::mem::take(&mut pending));
                    let patches = self
                        .publish(
                            thread,
                            run,
                            session.id(),
                            entries,
                            Some(transcript.live()),
                            session.take_snapshot(),
                        )
                        .await?;
                    update_open_patches(&mut open_patches, patches);
                    let idle = !transcript.has_open_tools() && open_patches.is_empty();
                    let deadline = if idle {
                        tool_deadline = None;
                        Instant::now() + CONTINUATION_QUIET
                    } else {
                        *tool_deadline.get_or_insert_with(|| Instant::now() + CONTINUATION_TOOLS)
                    };
                    loop {
                        if cancel.is_cancelled() {
                            break 'continuation ContinuationEnd::Cancelled;
                        }
                        if !session.is_alive() {
                            pending = session.idle_updates();
                            if pending.is_empty() {
                                break 'continuation ContinuationEnd::TransportLost;
                            }
                            break;
                        }
                        if idle && self.has_queued_runs(thread).await? {
                            break 'continuation ContinuationEnd::Quiet;
                        }
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => break 'continuation ContinuationEnd::Cancelled,
                            () = sleep_until(deadline) => {
                                break 'continuation if idle {
                                    ContinuationEnd::Quiet
                                } else {
                                    ContinuationEnd::ToolDeadline
                                };
                            }
                            update = session.next_idle_update() => {
                                pending = update.into_iter().collect();
                                pending.extend(session.idle_updates());
                                if pending.is_empty() {
                                    break 'continuation ContinuationEnd::TransportLost;
                                }
                                break;
                            }
                            () = driver.queued.notified() => {},
                        }
                    }
                };
                if !matches!(end, ContinuationEnd::Quiet) {
                    session.disconnect().await;
                }
                self.publish(thread, run, session.id(), transcript.finish(), None, None)
                    .await?;
                Ok::<_, Error>(end.stop().map(|stop| TurnEnd {
                    answer: transcript.answer().to_owned(),
                    stop,
                    reason: None,
                    usage: None,
                }))
            })
            .await;
        let result = match result {
            Ok(end) => self.finish(thread, driver, &turn, end).await,
            Err(error) => Err(error),
        };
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
                use viz_protocol::{HarnessStatus, RunErrorKind};
                let kind = match &error {
                    Error::Harness(error) => match viz_acp::availability(error) {
                        Some(HarnessStatus::LimitReached { .. }) => RunErrorKind::UsageLimit,
                        Some(HarnessStatus::SignedOut { .. }) => RunErrorKind::Auth,
                        _ => RunErrorKind::General,
                    },
                    _ => RunErrorKind::General,
                };
                RunFailure {
                    message: format!("{:#}", anyhow::Error::new(error)),
                    kind,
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
        let message = format!("settling the run failed: {error}");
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
                    runs::mark_failed(tx, run, &message)?;
                    fallback(tx);
                    Ok(())
                })
                .await
            {
                tracing::error!(%thread, %run, %error, "could not fail an unsettled run");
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
                    run: claim.id,
                    attachments: &files,
                    cancel: turn.cancel.clone(),
                    steer: turn.steer.clone(),
                },
                |entries, live, snapshot| async move {
                    self.publish(thread, claim.id, id, entries, live, snapshot)
                        .await
                        .map(drop)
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
