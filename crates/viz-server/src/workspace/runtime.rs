//! ACP effect interpreter for claimed prompts and the harness's autonomous
//! turns, which share one turn loop in `viz-acp`.
//! The worker supplies the active turn and session; the interpreter commits
//! outputs and settlement before publishing any workspace change.

use std::sync::Arc;

use viz_protocol::{
    Body, CompactionStatus, EntryId, Prompt as PromptBody, SegmentId, StopReason, ThreadId,
};

use super::{
    Workspace,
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
        let result = self.finish(thread, &turn, Ok(finished), presence).await;
        if let Err(error) = &result {
            self.abandon(thread, attempt, error).await;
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
    /// here too; only staging or transaction errors are left for `abandon`.
    pub(super) async fn finish(
        self: &Arc<Self>,
        thread: ThreadId,
        turn: &Turn,
        finished: Result<Finished, Error>,
        presence: PresenceUpdate,
    ) -> Result<(), Error> {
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
            return self.publish(binding, batches, None, presence).await;
        }
        // A bot's files are committed before its run settles, so whoever
        // sees the run settle sees its commit.
        self.commit_bot_run(thread, run).await;
        let settlement = runs::decide_settle(
            Signals {
                steered: turn.steer.is_cancelled(),
            },
            end,
        );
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
                        .settle_run(&mut tx, thread, settlement, natural_end, watched, delivered)
                        .await?;
                }
                tx.set_live(thread, None);
                tx.commit(())
            })
            .await
    }

    /// Fallback when [`Self::finish`] fails: a run left `running` would make
    /// every later `claim` on the thread violate `runs_one_running_per_thread`.
    /// Settles it as orphaned, with its end entry, lifecycle, and follow-ups,
    /// like any other run; only if that fails too is it marked failed with a
    /// bare update. It keeps the originating bound attempt's fence.
    pub(super) async fn abandon(
        self: &Arc<Self>,
        thread: ThreadId,
        attempt: BoundAttempt,
        error: &Error,
    ) {
        let run = attempt.run;
        let message = format!("settling the run failed: {}", viz_rpc::report(error));
        let natural = Settlement::orphaned();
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
            if let Err(error) = self
                .db
                .write(move |mut tx| async move {
                    attempt.mark_unsettled(&mut tx, &message).await?;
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
        let briefing = self.brief_bot(thread, bound.segment).await?;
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use viz_acp::DeliveredPrompt;
    use viz_protocol::{
        Body, EntryData, Prompt, RequestBody, RunFailure, RunFailureCertainty, RunFailureReason,
        RunId, RunState, Segment, StopReason, StopScope, StopThread, Stopped, ThreadId,
        TranscriptEntry,
    };

    use super::*;
    use crate::{
        config::Config,
        wire::RunStatus,
        workspace::{
            columns::StoredPrompt,
            entry_store,
            ids::StoredId,
            runs::{Stop, TurnEnd},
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
                tailnet: None,
                environment: "test".to_owned(),
                cwd,
                state: viz_config::StateRoot::new(Some(state)).expect("state"),
                root: viz_config::ConfigRoot::resolve(Some(&dir.path().join("config.toml")))
                    .expect("config root"),
                bots: Arc::default(),
                socket: viz_config::SocketPath::new(dir.path().join("viz.sock"))
                    .expect("a socket path"),
                default_harness: None,
                harnesses: BTreeMap::new(),
                environments: BTreeMap::new(),
            };
            let (ws, _inbox) = Workspace::open(&config, tokio::sync::mpsc::unbounded_channel().0)
                .await
                .expect("workspace");
            Self { _dir: dir, ws }
        }

        /// A thread with one running prompt, bound and frozen as a worker
        /// claims it. Its start entry is skipped so tests count only the
        /// turn's own output.
        async fn running_run(&self) -> (ThreadId, RunId) {
            let thread = ThreadId::new();
            let cwd = self.ws.cwd.to_string_lossy().into_owned();
            self.ws
                .db
                .write(move |mut tx| async move {
                    let thread_id = StoredId::stored(thread);
                    let now = crate::workspace::now();
                    sqlx::query!(
                        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
                         VALUES (?1, '', 0, 'echo', ?2, ?3)",
                        thread_id,
                        cwd,
                        now,
                    )
                    .execute(&mut *tx)
                    .await?;
                    tx.thread_created(thread, None, None);
                    let run = RunId::new();
                    let run_id = StoredId::stored(run);
                    let segment = OpenSegment::current(&mut tx, thread).await?;
                    let segment_id = segment.stored();
                    let delivery = serde_json::json!({
                        "message": {
                            "turn": "ent_00000000-0000-0000-0000-000000000001",
                            "blocks": [{"type": "text", "text": "prompt"}],
                            "prompt": {"text": "prompt", "refs": []},
                            "bot": null,
                            "reactions": [],
                        },
                        "replay": null,
                    })
                    .to_string();
                    let prompt = StoredPrompt::of(&Prompt::new("prompt"))?;
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_json, prompt_entry,
                                          segment, delivery)
                         VALUES (?1, ?2, 'prompt', 'running', ?3, ?4, ?5, ?6)",
                        run_id,
                        thread_id,
                        prompt.json(),
                        [7_u8; 16].as_slice(),
                        segment_id,
                        delivery,
                    )
                    .execute(&mut *tx)
                    .await?;
                    tx.dirty.run(thread);
                    tx.commit((thread, run))
                })
                .await
                .expect("seed run")
        }

        async fn queued_run(&self, thread: ThreadId) -> RunId {
            let run = RunId::new();
            self.ws
                .db
                .write(move |mut tx| async move {
                    let run_id = StoredId::stored(run);
                    let thread_id = StoredId::stored(thread);
                    let prompt = StoredPrompt::of(&Prompt::new("queued prompt"))?;
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_json)
                         VALUES (?1, ?2, 'prompt', 'queued', ?3)",
                        run_id,
                        thread_id,
                        prompt.json(),
                    )
                    .execute(&mut *tx)
                    .await?;
                    tx.dirty.run(thread);
                    tx.commit(())
                })
                .await
                .expect("seed queued run");
            run
        }

        async fn turn(&self, run: RunId) -> Turn {
            let attempt = self
                .ws
                .db
                .read(async move |db| BoundAttempt::running(db, run).await)
                .await
                .expect("read attempt")
                .expect("running attempt");
            let mut turn = Turn::new(attempt.run, &CancellationToken::new());
            turn.bind(attempt);
            turn
        }

        async fn finish(&self, thread: ThreadId, run: RunId) -> Result<(), Error> {
            let turn = self.turn(run).await;
            let finished = Finished {
                outcome: Ok(Outcome {
                    answer: "the answer".to_owned(),
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }),
                output: final_output(),
                delivered: Some(DeliveredPrompt::Own),
            };
            self.ws
                .finish(thread, &turn, Ok(finished), PresenceUpdate::Disconnected)
                .await
        }

        async fn finish_error(
            &self,
            thread: ThreadId,
            run: RunId,
            error: Error,
        ) -> Result<(), Error> {
            let turn = self.turn(run).await;
            self.ws
                .finish(thread, &turn, Err(error), PresenceUpdate::Disconnected)
                .await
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
            publications: Vec<Publication>,
            natural: Settlement,
        ) -> Result<(), Error> {
            self.ws
                .db
                .write(move |mut tx| async move {
                    let natural_end = PreparedEntry::inline(&NewEntry::Run(natural.end.clone()))?;
                    for publication in publications {
                        publication.publish(&mut tx, thread, "session").await?;
                    }
                    let attempt = BoundAttempt::running(&mut tx, run)
                        .await?
                        .expect("running attempt");
                    attempt
                        .settle_run(
                            &mut tx,
                            thread,
                            natural,
                            natural_end,
                            Watched::Unwatched,
                            None,
                        )
                        .await?;
                    tx.commit(())
                })
                .await
        }

        async fn row(&self, run: RunId) -> (Option<RunStatus>, Option<i64>, Option<Vec<u8>>) {
            let (status, requested_at, end_entry) = self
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
                    Ok((row.status, row.stop_requested_at, row.end_entry))
                })
                .await
                .expect("run row");
            let status = Some(runs::decode_status(&status).expect("stored status"));
            (status, requested_at, end_entry)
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

    /// A turn's output: its answer, in one unacknowledged batch.
    fn final_output() -> viz_acp::FinalOutput {
        viz_acp::FinalOutput {
            session: "session".to_owned(),
            batches: vec![OutputBatch {
                number: 1,
                entries: vec![answer()],
                snapshot: None,
                accepted: None,
                delivered: None,
            }],
        }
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

    async fn stage(ws: &Arc<Workspace>, thread: ThreadId) -> Vec<Publication> {
        let mut publisher = Publisher::default();
        publisher
            .push(ws, thread, "session", answer())
            .await
            .expect("stage answer");
        publisher.finish()
    }

    /// A stop committed first settles the run cancelled even though the
    /// response arrived, and keeps the response's transcript as evidence.
    #[tokio::test]
    async fn stop_first_wins_and_keeps_the_response() {
        let fixture = Fixture::open().await;
        let (thread, run) = fixture.running_run().await;
        let stopped = fixture.stop(thread, run).await.run.expect("a run");
        assert_eq!(stopped.id, run);
        assert_eq!(stopped.state, RunState::Running);

        let publications = stage(&fixture.ws, thread).await;
        fixture
            .settle_natural(thread, run, publications, finished())
            .await
            .expect("settle");

        let (status, requested_at, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Cancelled));
        assert!(requested_at.is_some(), "the stop intent was not durable");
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
                .expect("stop")
                .run
                .expect("a run");
            assert_eq!(stopped.id, active, "scope {scope:?}");
            assert_eq!(stopped.state, RunState::Running, "scope {scope:?}");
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

        let (status, _, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Failed));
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
        let turn = fixture.turn(run).await;
        let finished = Finished {
            outcome: Err(viz_acp::Error::FrameTooLarge),
            output: final_output(),
            delivered: Some(DeliveredPrompt::Own),
        };
        fixture
            .ws
            .finish(thread, &turn, Ok(finished), PresenceUpdate::Disconnected)
            .await
            .expect("settle begun failure");

        let (status, _, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Failed));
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

        let stopped = fixture.stop(thread, run).await.run.expect("a run");
        assert_eq!(stopped.id, run);
        assert_eq!(
            stopped.state,
            RunState::Completed {
                answer: Some("the answer".to_owned())
            }
        );
        let (status, requested_at, _) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Completed));
        assert!(requested_at.is_none(), "a settled run took a stop intent");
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
            .write(move |mut tx| async move {
                let value = runs::cancel(&mut tx, thread, StopScope::Run { run }).await?;
                tx.commit(value)
            })
            .await
            .expect("stop");
        fixture
            .ws
            .db
            .write(move |mut tx| async move {
                runs::recover(&mut tx, &crate::workspace::bots::Declarations::default()).await?;
                tx.commit(())
            })
            .await
            .expect("recover");

        let (status, _, _) = fixture.row(run).await;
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
            .write(move |mut tx| async move {
                let value = runs::cancel(&mut tx, thread, StopScope::Run { run }).await?;
                tx.commit(value)
            })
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
            .write(move |mut tx| async move {
                let value = runs::cancel(&mut tx, thread, StopScope::Run { run }).await?;
                tx.commit(value)
            })
            .await
            .expect("stop intent");
        fixture
            .ws
            .db
            .write(move |mut db| async move {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_end_entry BEFORE INSERT ON entries BEGIN
                         SELECT RAISE(ABORT, 'injected end entry failure');
                     END;",
                )
                .execute(&mut *db)
                .await?;
                db.commit(())
            })
            .await
            .expect("trigger");
        let attempt = fixture.turn(run).await.attempt();
        fixture
            .ws
            .abandon(
                thread,
                attempt,
                &Error::Unavailable("injected settlement failure".to_owned()),
            )
            .await;

        let (status, _, end_entry) = fixture.row(run).await;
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
            .write(move |mut db| async move {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_settlement BEFORE UPDATE ON runs
                     WHEN NEW.status <> 'running' BEGIN
                         SELECT RAISE(ABORT, 'injected settlement failure');
                     END;",
                )
                .execute(&mut *db)
                .await?;
                db.commit(())
            })
            .await
            .expect("trigger");

        let settled = fixture.finish(thread, run).await;
        assert!(
            settled.is_err(),
            "the injected settlement failure was ignored"
        );

        let (status, _, end_entry) = fixture.row(run).await;
        assert_eq!(status, Some(RunStatus::Running));
        assert!(end_entry.is_none());
        assert!(
            fixture.entries(thread).await.is_empty(),
            "the answer entry survived the rolled-back settlement"
        );
    }
}
