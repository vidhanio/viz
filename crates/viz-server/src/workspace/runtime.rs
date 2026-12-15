//! ACP effect interpreter for claimed prompts and the harness's autonomous
//! turns, which share one turn loop in `viz-acp`.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::sync::Arc;

use viz_protocol::{
    Body, CompactionStatus, EntryId, Prompt as PromptBody, RunCheckpoint, SegmentId, StopReason,
    ThreadId,
};

use super::{
    Workspace,
    bots::BotHooks,
    db::Tx,
    delivery::{ClaimInput, Delivery, Draft, Message},
    harnesses::Catalogs,
    runs::{
        self, BoundAttempt, PublishResult, RunError, Settlement, Signals, Started, Stop, TurnEnd,
        Watched,
    },
    segments::OpenSegment,
    sessions::{Bound, PresenceUpdate, ReportedSnapshot, persist_snapshot},
    supervisor::{ThreadInbox, Turn},
    threads,
    transcript::{PreparedEntry, Publication, Publisher},
};
use crate::{
    acp::{
        DeliveredPrompt, Finished, Follow, Outcome, Output, OutputBatch, Prompt, Retry, Session,
        SessionSnapshot,
    },
    error::Error,
    wire::{NewEntry, RunStatus},
};

#[derive(Debug)]
pub(super) struct FinishFailure {
    pub(super) error: Error,
    pub(super) checkpoint: Option<RunCheckpoint>,
}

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
        segment: SegmentId,
    ) -> Result<(), Error> {
        if !session.has_idle_updates().await || mailbox.lifetime().is_cancelled() {
            return Ok(());
        }
        // The harness already produced this work, so an autonomous turn has
        // no queue position. A session whose segment closed is a stale
        // harness's: its output is not the thread's to keep.
        let begun = self
            .db
            .write(move |mut tx| async move {
                if !threads::thread_exists(&mut tx, thread).await?
                    || OpenSegment::current(&mut tx, thread).await? != segment
                {
                    return tx.commit(None);
                }
                let (attempt, entry) = runs::begin_unprompted(&mut tx, thread, segment).await?;
                let queued = runs::has_queue(&mut tx, thread).await?;
                tx.commit(Some((attempt, entry, queued)))
            })
            .await?;
        let Some((attempt, entry, queued)) = begun else {
            return Ok(());
        };
        let mut turn = Turn::new(attempt.run, mailbox.lifetime());
        turn.bind(attempt);
        if queued {
            turn.steer.cancel();
        }
        let control = session.control();
        let binding = RunBinding {
            thread,
            attempt,
            session: session.id(),
        };
        let follow = Follow {
            turn: entry.to_string(),
            cancel: turn.cancel.clone(),
            steer: turn.steer.clone(),
        };
        let (finished, unresolved) = mailbox
            .drive(
                self,
                thread,
                Some(&turn),
                Box::pin(session.follow(follow, |batch, live| {
                    let presence = PresenceUpdate::of_control(&control);
                    self.publish(binding, vec![batch], live, presence)
                })),
            )
            .await;
        turn.unresolved = unresolved;
        let presence = PresenceUpdate::of_control(&control);
        if let Err(failure) = self.finish(thread, &turn, Ok(finished), presence).await {
            let FinishFailure { error, checkpoint } = failure;
            self.abandon(thread, attempt, &error, checkpoint).await;
            return Err(error);
        }
        Ok(())
    }

    /// Commit the turn's final transcript, snapshot, end entry, request
    /// withdrawal, and run status in one writer transaction.
    ///
    /// The stop decision is read from `runs.stop_requested_at` inside that
    /// transaction, so the turn's response and a stop have one order. Before
    /// the transaction, the final entries and end entry are staged; nothing
    /// they contain is durable until it commits. A prompt failure is settled
    /// here too; only staging or transaction errors are left for `abandon`.
    /// Finishes a turn, keeping the checkpoint that was committed before a
    /// settlement failure so [`Self::abandon`] can preserve it.
    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "one settlement path keeps output, end entry, and checkpoint evidence atomic"
    )]
    pub(super) async fn finish(
        self: &Arc<Self>,
        thread: ThreadId,
        turn: &Turn,
        finished: Result<Finished, Error>,
        presence: PresenceUpdate,
    ) -> Result<(), FinishFailure> {
        let attempt = turn.attempt();
        let run = attempt.run;
        // A prompt that failed after the turn began still has a real outcome
        // to settle. Only `finish`'s own staging or transaction errors are
        // left for `abandon`.
        let (end, output, delivered) = match finished {
            Ok(Finished {
                outcome,
                output,
                delivered,
            }) => (
                turn_end(outcome.map_err(Error::from)).map_err(|error| RunError::of(&error)),
                Some(output),
                delivered,
            ),
            Err(error) => (Err(RunError::of(&error)), None, None),
        };
        let (session, batches) = output.map_or_else(
            || (String::new(), Vec::new()),
            |output| (output.session, output.batches),
        );
        let binding = RunBinding {
            thread,
            attempt,
            session: &session,
        };
        if self.closing.is_cancelled() {
            // Shutdown cut the turn short. It stays running, exactly as after
            // a crash, so startup recovery is the one place that settles it
            // and queues its continuation. Its last output is kept.
            return self
                .publish(binding, batches, None, presence)
                .await
                .map_err(|error| FinishFailure {
                    error,
                    checkpoint: None,
                });
        }
        // A bot's files are committed before its run settles, so whoever
        // sees the run settle sees its commit.
        let checkpoint = self.before_settle(thread, run).await;
        let mut settlement = runs::decide_settle(
            Signals {
                steered: turn.steer.is_cancelled(),
            },
            end,
        );
        settlement.end.checkpoint = checkpoint.clone();
        let settled: Result<(), Error> = async {
            // Stage the turn's final output first: entry ids sort commits, so
            // every output entry must precede its run's end entry.
            let staged = self.stage(binding, batches, None).await?;
            let natural_end =
                PreparedEntry::stage(&self.blobs, &NewEntry::Run(settlement.end.clone())).await?;
            let unresolved = turn.unresolved.clone();
            let ws = Arc::clone(self);
            self.db
                .write(move |mut tx| async move {
                    let committed = match staged {
                        Some(staged) => staged.commit(&mut tx, &ws.catalog, presence).await?,
                        // Settled already, by recovery: only the turn's
                        // bookkeeping is left.
                        None => PublishResult::Fenced,
                    };
                    if committed == PublishResult::Committed {
                        for id in unresolved {
                            super::requests::withdraw_gone(&mut tx, thread, id, false).await?;
                        }
                        let watched = Watched::of(tx.is_watched(thread));
                        attempt
                            .settle_run(
                                &mut tx,
                                thread,
                                settlement,
                                natural_end,
                                watched,
                                delivered,
                            )
                            .await?;
                    }
                    tx.set_live(thread, None);
                    tx.commit(())
                })
                .await
        }
        .await;
        settled.map_err(|error| FinishFailure { error, checkpoint })
    }

    /// Fallback when [`Self::finish`] fails: a run left `running` would make
    /// every later `claim` on the thread violate `runs_one_running_per_thread`.
    /// Settles it as orphaned, with its end entry, lifecycle, and follow-ups,
    /// like any other run; only if that fails too is it marked failed with a
    /// bare update. It keeps the originating bound attempt's fence.
    /// Fallback settlement that preserves the checkpoint already committed
    /// in memory, falling back to Git only when none was passed.
    pub(super) async fn abandon(
        self: &Arc<Self>,
        thread: ThreadId,
        attempt: BoundAttempt,
        error: &Error,
        checkpoint: Option<RunCheckpoint>,
    ) {
        let run = attempt.run;
        let message = format!("settling the run failed: {}", viz_rpc::report(error));
        let checkpoint = match checkpoint {
            Some(checkpoint) => Some(checkpoint),
            None => self.existing_checkpoint(thread, run).await,
        };
        let mut natural = Settlement::orphaned();
        natural.end.checkpoint = checkpoint.clone();
        let prepared = match PreparedEntry::inline(&NewEntry::Run(natural.end.clone())) {
            Ok(prepared) => prepared,
            Err(staging) => {
                tracing::error!(%thread, %run, error = %viz_rpc::report(&staging), "staging an abandoned run");
                return;
            }
        };
        let settled = self
            .db
            .write(move |mut tx| async move {
                if runs::status(&mut tx, thread, run).await? != Some(RunStatus::Running) {
                    return tx.commit(());
                }
                let watched = Watched::of(tx.is_watched(thread));
                attempt
                    .settle_run(&mut tx, thread, natural, prepared, watched, None)
                    .await?;
                tx.set_live(thread, None);
                tx.commit(())
            })
            .await;
        if let Err(settling) = settled {
            tracing::warn!(%thread, %run, %settling, "settling an abandoned run");
            let checkpoint = checkpoint.clone();
            if let Err(error) = self
                .db
                .write(move |mut tx| async move {
                    attempt
                        .mark_unsettled(&mut tx, &message, checkpoint.as_ref())
                        .await?;
                    tx.set_live(thread, None);
                    tx.commit(())
                })
                .await
            {
                tracing::error!(%thread, %run, error = &error as &dyn std::error::Error, "could not fail an unsettled run");
            }
        }
    }

    /// Materializes `prompt`'s attachments under `turn`'s directory, the
    /// paths its frozen blocks name.
    async fn materialize(
        &self,
        thread: ThreadId,
        turn: EntryId,
        prompt: &PromptBody,
    ) -> Result<Vec<viz_acp::StoredAttachment>, Error> {
        let dest = self.attachment_dir(thread).join(turn.to_string());
        self.blobs
            .materialize(&dest, prompt.attachments().collect())
            .await
    }

    /// Renders everything a prompt head's claim needs from outside SQLite:
    /// its attachments, frozen content blocks, pending session instructions,
    /// and bot briefing. The claim transaction then adds database-derived
    /// context and binds the run atomically.
    pub(super) async fn prepare_prompt(
        &self,
        thread: ThreadId,
        bound: &Bound<'_>,
        head: &runs::PromptHead<runs::StagedStart>,
    ) -> Result<ClaimInput, Error> {
        let cwd = std::path::Path::new(&bound.cwd);
        let entry = head.entry_id();
        let files = self.materialize(thread, entry, head.prompt()).await?;
        let message = bound
            .session
            .render_prompt(head.prompt(), cwd, &files)
            .await?;
        let instructions = bound.session.pending_instructions().map(str::to_owned);
        let briefing = self.prepare_context(thread, bound.segment).await?;
        Ok(ClaimInput {
            briefing,
            draft: Draft {
                instructions,
                message,
            },
        })
    }

    /// Runs the single durable claim transaction for `head`, binding it to
    /// the live session's `segment` and freezing its delivery together.
    #[expect(
        clippy::too_many_arguments,
        reason = "claiming the queued head carries its live segment and shutdown cancellation"
    )]
    pub(super) async fn claim_prompt(
        &self,
        thread: ThreadId,
        segment: SegmentId,
        head: runs::PromptHead<runs::StagedStart>,
        input: ClaimInput,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Option<Started>, Error> {
        let cancel = cancel.clone();
        self.db
            .write(move |mut tx| async move {
                if cancel.is_cancelled() {
                    return tx.commit(None);
                }
                let value = head.claim(&mut tx, thread, segment, input).await?;
                tx.commit(value)
            })
            .await
    }

    /// Sends claimed `started`'s frozen messages to the live `session` and
    /// returns the turn result for settlement.
    #[expect(
        clippy::too_many_arguments,
        reason = "the prompt dispatch needs the session, its claim, and saved state"
    )]
    pub(super) async fn run_prompt(
        self: &Arc<Self>,
        thread: ThreadId,
        session: &mut Session,
        saved: Option<String>,
        started: Started,
        turn: &Turn,
        control: &viz_acp::SessionControl,
    ) -> Result<Finished, Error> {
        let Started { attempt, delivery } = started;
        let Delivery { message, replay } = delivery;
        let Message {
            turn: key,
            blocks,
            prompt,
            ..
        } = message;
        drop(self.materialize(thread, key, &prompt).await?);
        let replay = match replay {
            Some(Message {
                turn,
                blocks,
                prompt,
                ..
            }) => {
                drop(self.materialize(thread, turn, &prompt).await?);
                Some(Retry {
                    turn: turn.to_string(),
                    message: blocks,
                })
            }
            None => None,
        };
        let id = session.id().to_owned();
        let binding = RunBinding {
            thread,
            attempt,
            session: &id,
        };
        let finished = session
            .prompt(
                Prompt {
                    message: blocks,
                    turn: key.to_string(),
                    cancel: turn.cancel.clone(),
                    steer: turn.steer.clone(),
                    retry: replay,
                },
                |batch, live| {
                    self.publish(
                        binding,
                        vec![batch],
                        live,
                        PresenceUpdate::of_control(control),
                    )
                },
            )
            .await?;
        let restorable = session.is_restorable().then(|| id.clone());
        if restorable != saved {
            self.record_session(attempt.segment, restorable).await?;
        }
        Ok(finished)
    }

    /// Commits a turn's output batches and shows its live tail to watchers.
    /// A batch already committed is a repeat whose acknowledgement was lost;
    /// output from a run that has settled is dropped.
    pub(super) async fn publish(
        self: &Arc<Self>,
        binding: RunBinding<'_>,
        batches: Vec<OutputBatch>,
        mut live: Option<viz_acp::LiveTurn>,
        presence: PresenceUpdate,
    ) -> Result<(), Error> {
        let Some(staged) = self.stage(binding, batches, live.as_mut()).await? else {
            return Ok(());
        };
        let ws = Arc::clone(self);
        self.db
            .write(move |mut tx| async move {
                let thread = staged.thread;
                if staged.commit(&mut tx, &ws.catalog, presence).await? == PublishResult::Committed
                {
                    tx.set_live(thread, live);
                }
                tx.commit(())
            })
            .await
    }

    /// A usable completed compaction in the turn covers what its session had
    /// seen when the turn began, through the turn's real prompt entry; failed,
    /// incomplete, or blank summaries cover nothing.
    fn set_compaction_cutoff(entries: &mut [Output], turn: Option<EntryId>) {
        for entry in entries {
            if let Output::Entry(entry) = entry
                && let Body::Compaction(compaction) = &mut entry.body
            {
                compaction.covered_through = if compaction.status == CompactionStatus::Completed
                    && !compaction.summary.trim().is_empty()
                {
                    turn
                } else {
                    None
                };
            }
        }
    }

    /// Removes the bounded prose preview from the live overlay and returns it
    /// for committed staging; an uncommitted batch drops it as before.
    fn live_outputs(live: Option<&mut viz_acp::LiveTurn>, committed: bool) -> Vec<Output> {
        let Some(preview) = live else {
            return Vec::new();
        };
        let entries: Vec<Output> = preview
            .entries
            .extract_if(.., |entry| matches!(entry.body, Body::Text(_)))
            .map(Output::from)
            .collect();
        if committed { entries } else { Vec::new() }
    }

    /// Stages the batches of the run's output that are not committed yet, or
    /// Stages the batches of the run's output that are not committed yet, or
    /// `None` once the run has settled.
    async fn stage(
        &self,
        binding: RunBinding<'_>,
        batches: Vec<OutputBatch>,
        mut live: Option<&mut viz_acp::LiveTurn>,
    ) -> Result<Option<Unpublished>, Error> {
        let RunBinding {
            thread,
            attempt,
            session,
        } = binding;
        let Some(progress) = self
            .db
            .read(async move |db| attempt.published(db).await)
            .await?
        else {
            return Ok(None);
        };
        let seen = progress.batches;
        let mut through = seen;
        let mut entries = Vec::new();
        let mut snapshot = None;
        let mut accepted = None;
        let mut delivered = None;
        let mut latest = None;
        for batch in batches.into_iter().filter(|batch| batch.number > seen) {
            through = batch.number;
            latest = batch.delivered.or(latest);
            if batch.accepted.is_some() || !batch.entries.is_empty() {
                delivered = batch.delivered.or(delivered);
            }
            entries.extend(batch.entries);
            // Each snapshot is the whole session state, so the latest wins.
            snapshot = batch.snapshot.or(snapshot);
            accepted = batch.accepted.or(accepted);
        }
        // Each ACP publish includes the current bounded prose segment. Store
        // it under the same batch fence as completed entries and leave only
        // uncommitted bodies in the live overlay.
        let preview = Self::live_outputs(live.as_deref_mut(), through > seen);
        if !preview.is_empty() {
            delivered = delivered.or(latest);
            entries.extend(preview);
        }
        Self::set_compaction_cutoff(&mut entries, progress.turn);
        self.blobs.extract_media(&mut entries, live).await?;
        let mut publisher = Publisher::default();
        for entry in entries {
            publisher.push(self, thread, session, entry).await?;
        }
        Ok(Some(Unpublished {
            thread,
            attempt,
            session: session.to_owned(),
            seen,
            through,
            publications: publisher.finish(),
            snapshot,
            accepted,
            delivered,
        }))
    }
}

/// What a turn's output is fenced by: the attempt it belongs to while that
/// attempt is still running, and the ACP session that produced it.
#[derive(Clone, Copy)]
pub(super) struct RunBinding<'a> {
    pub(super) thread: ThreadId,
    pub(super) attempt: BoundAttempt,
    pub(super) session: &'a str,
}

/// A run's output batches after the ones already committed, staged for one
/// write.
struct Unpublished {
    thread: ThreadId,
    attempt: BoundAttempt,
    session: String,
    /// How many batches were committed when these were staged.
    seen: u64,
    /// The number of the last batch staged.
    through: u64,
    publications: Vec<Publication>,
    snapshot: Option<SessionSnapshot>,
    /// The message a v2 harness accepted the run's prompt as.
    accepted: Option<String>,
    /// Which frozen message this batch took.
    delivered: Option<DeliveredPrompt>,
}

impl Unpublished {
    /// Commits the staged output if its attempt still runs in its open
    /// segment with the batches seen committed, returning whether it did.
    async fn commit(
        self,
        tx: &mut Tx,
        catalog: &Catalogs,
        presence: PresenceUpdate,
    ) -> Result<PublishResult, Error> {
        if self
            .attempt
            .advance_published(tx, self.seen, self.through)
            .await?
            == PublishResult::Fenced
        {
            return Ok(PublishResult::Fenced);
        }
        if let Some(delivered) = self.delivered {
            self.attempt.record_delivered(tx, delivered).await?;
        }
        if let Some(snapshot) = self.snapshot {
            let report = ReportedSnapshot { snapshot, presence };
            persist_snapshot(tx, self.thread, report, None, catalog).await?;
        }
        if let Some(message) = &self.accepted {
            self.attempt
                .record_acceptance(tx, &self.session, message)
                .await?;
        }
        for publication in self.publications {
            publication.publish(tx, self.thread, &self.session).await?;
        }
        Ok(PublishResult::Committed)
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
