//! Driving a prepared prompt or an idle turn: cancel and steer handling,
//! retry and replay, and settlement output assembly.

use std::{
    collections::{HashSet, VecDeque},
    future::{Future, pending},
    mem,
    pin::Pin,
    time::{Duration, Instant},
};

use agent_client_protocol::schema::MaybeUndefined;
use tokio::{sync::oneshot, time::sleep_until};
use tokio_util::sync::CancellationToken;
use viz_protocol::{ContextUsage, StopReason, TurnTokens, TurnUsage, UsageCost};

use super::{
    bound_session::{Session, SessionSnapshot},
    normalizer::{
        Batch, Begin, BeginTurn, Foreground, QueueKind, QueuedUpdate, SessionCommand,
        UPDATE_CAPACITY, UpdateTiming, emits_content, stop_reason,
    },
};
use crate::{
    Client, Error, FrozenPrompt, LiveTurn, ObservedUpdate, Output, Protocol, Transcript,
    error::Result,
    failure::PromptProgress,
    schema::{
        self, IdempotencyKey, IdleStateUpdate, PromptRequest, PromptResponse, ReplayFrom,
        ReplayFromStart, ResumeSessionRequest, UsageUpdate,
    },
    v1::quiet::{Expired, Quiet},
};

/// One prompt turn's input.
#[derive(Debug)]
pub struct Prompt {
    /// The exact blocks the harness receives, frozen at claim time.
    pub message: FrozenPrompt,
    /// Whether those blocks carry the session's pending fallback instructions.
    pub instructions: InstructionsDelivery,
    /// The live turn's identity; text run keys extend it.
    pub turn: String,
    /// Cancelling sends `session/cancel` at once; the turn then ends
    /// `cancelled`.
    pub cancel: CancellationToken,
    /// Steering waits until no tool calls are open before sending
    /// `session/cancel`, so tool execution finishes cleanly before
    /// interjecting.
    pub steer: CancellationToken,
    /// An earlier prompt a crash may have left undelivered, which this turn
    /// sends again first. See [`Retry`].
    pub retry: Option<Retry>,
}

/// Whether a prompt carries the session's pending fallback instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionsDelivery {
    /// The prompt blocks include the pending instructions; consume them.
    Carried,
    /// The prompt is bare and leaves pending instructions owed.
    Omitted,
}

/// A prompt interrupted by a crash, retried before the turn's own prompt.
///
/// On ACP v2 the session's history is replayed to learn which user messages
/// the harness holds, and the prompt is resent under its original turn as
/// the idempotency key. If the harness answers with a message it already
/// held, the prompt ran before the crash and the turn sends its own prompt
/// (a continuation) instead; otherwise the retried prompt is the turn. On
/// v1, which cannot tell, the turn sends only its own prompt.
#[derive(Debug)]
pub struct Retry {
    /// The interrupted turn's identity, its prompt's idempotency key.
    pub turn: String,
    /// The exact blocks it was sent as, frozen in its delivery.
    pub message: FrozenPrompt,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The agent's message text.
    pub answer: String,
    /// Why the turn stopped, such as `end_turn` or `cancelled`.
    pub stop_reason: StopReason,
    /// Per-turn token usage, when reported with the response.
    pub usage: Option<TurnUsage>,
}

/// The turn a prompt was sent for.
struct TurnContext<'a> {
    turn: &'a str,
    cancel: &'a CancellationToken,
    steer: &'a CancellationToken,
}

/// A turn's result and the final transcript output that belongs with it.
#[derive(Debug)]
pub struct Finished {
    /// The harness's answer, or why the turn failed after it began.
    pub outcome: Result<Outcome>,
    /// Entries and session state to commit with the outcome in one writer
    /// transaction.
    pub output: FinalOutput,
    /// Which prompt this turn actually delivered: set by acceptance, emitted
    /// output, or confirmed completion; `None` for an autonomous `Follow` turn
    /// or a prompt that was unsent or rejected without accepting or emitting.
    pub delivered: Option<DeliveredPrompt>,
}

/// Which prompt a prompted turn sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveredPrompt {
    /// The run's own prompt (including a continuation that followed a
    /// deduplicated replay).
    Own,
    /// A retried interrupted prompt, whose completion skipped the run's own
    /// continuation.
    Replay,
}

/// The output of a turn its caller has not acknowledged committing.
#[derive(Debug)]
pub struct FinalOutput {
    /// The ACP session the entries belong to.
    pub session: String,
    /// The batches the caller did not acknowledge, in order, ending with the
    /// turn's final one, which has no live tail.
    pub batches: Vec<OutputBatch>,
}

/// One batch of a turn's output.
///
/// A turn keeps each batch until the caller acknowledges committing it. A
/// batch that comes again is one whose acknowledgement was lost; its entries
/// carry stable entry ids, so committing it again is idempotent.
#[derive(Debug, Clone)]
pub struct OutputBatch {
    /// Entries in commit order.
    pub entries: Vec<Output>,
    /// Session state to persist with the entries, when it changed.
    pub snapshot: Option<SessionSnapshot>,
    /// The message a v2 harness accepted the turn's prompt as, once it has.
    /// A v1 harness never confirms a prompt, so its turns carry none.
    pub accepted: Option<String>,
    /// Which prompt the batch came from: the run's own, a retried one, or
    /// `None` for an autonomous follow turn.
    pub delivered: Option<DeliveredPrompt>,
}

/// Where a turn sends its output: commits a copy of each batch, with the live
/// tail that follows it, and resolves once the commit is durable. Calls are
/// serial, in batch order.
pub trait Publish: Send {
    type Error: std::error::Error + Send + Sync + 'static;

    fn publish(
        &mut self,
        batch: OutputBatch,
        live: Option<LiveTurn>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;
}

impl<F, Fut, E> Publish for F
where
    F: FnMut(OutputBatch, Option<LiveTurn>) -> Fut + Send,
    Fut: Future<Output = std::result::Result<(), E>> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = E;

    fn publish(
        &mut self,
        batch: OutputBatch,
        live: Option<LiveTurn>,
    ) -> impl Future<Output = std::result::Result<(), E>> + Send {
        self(batch, live)
    }
}

/// A turn's output on its way to the caller: the batches it has not
/// acknowledged committing.
struct Outbox<'a, P> {
    publish: &'a mut P,
    unacknowledged: VecDeque<OutputBatch>,
}

impl<'a, P: Publish> Outbox<'a, P> {
    const fn new(publish: &'a mut P) -> Self {
        Self {
            publish,
            unacknowledged: VecDeque::new(),
        }
    }

    /// Seals `batch` as the turn's next unacknowledged output.
    fn seal(&mut self, batch: Batch, delivered: Option<DeliveredPrompt>) {
        self.unacknowledged.push_back(OutputBatch {
            entries: batch.entries,
            snapshot: batch.snapshot,
            accepted: batch.accepted,
            delivered,
        });
    }

    /// Publishes the unacknowledged batches in order, `live` with the last,
    /// keeping each until its commit is acknowledged.
    async fn flush(&mut self, mut live: Option<LiveTurn>) -> Result<()> {
        while let Some(batch) = self.unacknowledged.front() {
            let live = if self.unacknowledged.len() == 1 {
                live.take()
            } else {
                None
            };
            self.publish
                .publish(batch.clone(), live)
                .await
                .map_err(|error| Error::Publish(Box::new(error)))?;
            self.unacknowledged.pop_front();
        }
        Ok(())
    }

    fn into_output(self, session: &str) -> FinalOutput {
        FinalOutput {
            session: session.to_owned(),
            batches: self.unacknowledged.into(),
        }
    }
}

/// An idle turn's input: output the harness sends with no prompt running.
#[derive(Debug)]
pub struct Follow {
    /// The live turn's identity; text run keys extend it.
    pub turn: String,
    /// Cancelling ends the turn and stops the harness, which has no prompt
    /// to cancel.
    pub cancel: CancellationToken,
    /// Input is waiting: the turn ends once no tools are open.
    pub steer: CancellationToken,
}

/// How [`Session::run_turn`] ended, with what the end of the turn produced.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one turned outcome reports cancellation, session updates, and emitted output independently"
)]
struct Ran<E> {
    ended: Result<E>,
    /// `session/cancel` was sent.
    cancelling: bool,
    saw_update: bool,
    /// Output entries or live prose were produced during this attempt.
    emitted: bool,
}

#[expect(
    clippy::multiple_inherent_impl,
    reason = "`Session` impls split between `bound_session` lifecycle/options and `turn_driver` turn driving; the bound handle lives there"
)]
impl Session {
    /// Runs one prompt turn. `publish` receives its output in batches, about
    /// every 75 ms, with the live tail that follows each and a snapshot when
    /// session state changed. The final batch, and any whose commit failed,
    /// are returned in [`Finished::output`] instead, so the caller can commit
    /// them with the settlement. A failed commit ends the turn. A v2 prompt
    /// carries the turn's identity as its idempotency key.
    ///
    /// # Errors
    ///
    /// When the turn could not begin. A turn that began returns failures in
    /// [`Finished::outcome`] with its final output, so it can be settled; the
    /// session is then no longer alive.
    pub async fn prompt<P: Publish>(&mut self, input: Prompt, mut publish: P) -> Result<Finished> {
        if !self.is_alive() {
            return Err(Error::Closed(
                "the session cannot take another turn".to_owned(),
            ));
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let Prompt {
            message,
            instructions,
            turn,
            cancel,
            steer,
            retry,
        } = input;
        let retry = match retry {
            Some(retry) if self.agent.protocol() == Protocol::V2 => Some(Attempt {
                key: retry.turn,
                blocks: retry.message,
            }),
            Some(_) | None => None,
        };
        let own = Attempt {
            key: turn.clone(),
            blocks: message,
        };
        self.begin_turn();
        // The output a delivered retry published belongs to the turn, so both
        // prompts share its batches.
        let ctx = TurnContext {
            turn: &turn,
            cancel: &cancel,
            steer: &steer,
        };
        let mut outbox = Outbox::new(&mut publish);
        let (outcome, settled, delivered) = self.prompted(&ctx, own, retry, &mut outbox).await;
        if matches!(instructions, InstructionsDelivery::Carried)
            && (delivered.is_some() || outcome.is_ok())
        {
            self.consume_instructions();
        }
        self.settle_turn(settled);
        Ok(Finished {
            outcome,
            output: outbox.into_output(&self.id),
            delivered,
        })
    }

    /// Runs the turn's retried prompt first on v2, or its own prompt when no
    /// retry runs or the retried prompt was already delivered.
    async fn prompted<P: Publish>(
        &mut self,
        ctx: &TurnContext<'_>,
        own: Attempt,
        retry: Option<Attempt>,
        outbox: &mut Outbox<'_, P>,
    ) -> (Result<Outcome>, bool, Option<DeliveredPrompt>) {
        let Some(retry) = retry else {
            let run = PromptRun {
                attempt: own,
                replayed: None,
                delivered: DeliveredPrompt::Own,
            };
            return match self.prompt_turn(ctx, run, outbox).await {
                Turned::Finished {
                    outcome,
                    settled,
                    delivered,
                } => (outcome, settled, delivered),
                Turned::Continue => (
                    Err(Error::Closed(
                        "the harness answered a new prompt with an old message".to_owned(),
                    )),
                    false,
                    None,
                ),
            };
        };
        match self.retry(ctx, retry, outbox).await {
            Turned::Finished {
                outcome,
                settled,
                delivered,
            } => (outcome, settled, delivered),
            Turned::Continue => {
                let run = PromptRun {
                    attempt: own,
                    replayed: None,
                    delivered: DeliveredPrompt::Own,
                };
                match self.prompt_turn(ctx, run, outbox).await {
                    Turned::Finished {
                        outcome,
                        settled,
                        delivered,
                    } => (outcome, settled, delivered),
                    Turned::Continue => (
                        Err(Error::Closed(
                            "the harness answered a new prompt with an old message".to_owned(),
                        )),
                        false,
                        None,
                    ),
                }
            }
        }
    }

    /// Retries an interrupted prompt under its own key, after learning from
    /// a replay which messages the harness already holds.
    async fn retry<P: Publish>(
        &mut self,
        ctx: &TurnContext<'_>,
        retry: Attempt,
        outbox: &mut Outbox<'_, P>,
    ) -> Turned {
        match self.replayed().await {
            Ok(replayed) => {
                let run = PromptRun {
                    attempt: retry,
                    replayed: Some(replayed),
                    delivered: DeliveredPrompt::Replay,
                };
                self.prompt_turn(ctx, run, outbox).await
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "replaying the session failed; continuing without retrying its prompt"
                );
                Turned::Continue
            }
        }
    }

    async fn replayed(&self) -> Result<HashSet<String>> {
        let (done, ids) = oneshot::channel();
        self.agent
            .connection
            .session(|reply| SessionCommand::Replay(Some(done), reply))
            .await?;
        let request = ResumeSessionRequest::new(self.id.clone(), &self.setup.cwd)
            .additional_directories(self.setup.additional_directories.clone())
            .system_prompt(self.setup.system_prompt())
            .mcp_servers(self.setup.mcp_servers(self.agent.capabilities()))
            .replay_from(ReplayFrom::Start(ReplayFromStart::new()));
        let replayed = async {
            self.agent.request(request).await?;
            ids.await.map_err(|_closed| {
                Error::Closed("the harness answered the replay without completing it".to_owned())
            })
        };
        let result = self
            .agent
            .with_deadline("session/resume replay".to_owned(), replayed)
            .await;
        if result.is_err() {
            self.agent
                .connection
                .session(|reply| SessionCommand::Replay(None, reply))
                .await?;
        }
        result
    }

    /// Follows output the harness sends with no prompt running, as one turn:
    /// the same fold, batching, and terminal output as [`Self::prompt`],
    /// ending once the harness goes quiet. The final output is returned for
    /// the caller to commit with the settlement. Works on a session whose
    /// transport has closed, to save what it buffered.
    pub async fn follow<P: Publish>(&self, input: Follow, mut publish: P) -> Finished {
        let mut outbox = Outbox::new(&mut publish);
        let BeginTurn {
            updates: pending,
            usage,
        } = match self.begin(Begin::Follow).await {
            Ok(begun) => begun,
            Err(error) => {
                return Finished {
                    outcome: Err(error),
                    output: outbox.into_output(&self.id),
                    delivered: None,
                };
            }
        };
        let end = match self.agent.protocol() {
            Protocol::V1 => Close::Quiet(Quiet::new(Instant::now())),
            Protocol::V2 => Close::Signalled,
        };
        let turn = Turn::new(end, Instant::now(), !pending.is_empty());
        let mut transcript = Transcript::new(input.turn).with_usage(usage);
        let output = TurnOutput::new(&mut transcript, pending, &input.cancel, &mut outbox, None);
        let ran = self.run_turn(turn, output, &input.steer).await;
        let stop_reason = match ran.ended {
            Ok(FollowEnd::Settled) => Ok(StopReason::EndTurn),
            Ok(FollowEnd::Cancelled) => Ok(StopReason::Cancelled),
            Ok(FollowEnd::ToolDeadline) => Err(Error::Timeout("autonomous turn tools".to_owned())),
            Ok(FollowEnd::TransportLost) => Err(Error::Closed(
                "the harness closed during an autonomous turn".to_owned(),
            )),
            Err(error) => Err(error),
        };
        if !matches!(stop_reason, Ok(StopReason::EndTurn)) {
            self.disconnect().await;
        }
        let outcome = stop_reason.map(|stop_reason| Outcome {
            answer: transcript.answer().to_owned(),
            stop_reason,
            usage: None,
        });
        Finished {
            outcome,
            output: outbox.into_output(&self.id),
            delivered: None,
        }
    }

    /// Starts a prompted turn: drains pending output into a transcript and
    /// sends the request that resolves when the harness answers.
    async fn start_prompt(
        &self,
        turn: String,
        attempt: Attempt,
        replayed: Option<HashSet<String>>,
    ) -> Result<StartedPrompt> {
        let (ended, idle) = oneshot::channel();
        let BeginTurn {
            updates: pending,
            usage,
        } = self.begin(Begin::Prompt(ended)).await?;
        let key = IdempotencyKey::new(attempt.key).ok();
        let transcript = Transcript::new(turn).with_usage(usage);
        let (written, queued) = oneshot::channel();
        let request =
            PromptRequest::new(self.id.clone(), attempt.blocks.into_blocks()).idempotency_key(key);
        let accepted = self.agent.prompt_request(request, written);
        let response = Box::pin(prompt_end(accepted, idle, replayed));
        Ok(StartedPrompt {
            transcript,
            queued,
            turn: Turn::new(Prompted(response), Instant::now(), !pending.is_empty()),
            pending,
        })
    }

    /// Runs one prompt of a turn. With `replayed`, a prompt the harness
    /// answers with one of those messages was delivered before and ends at
    /// once as [`Turned::Continue`].
    #[expect(
        clippy::too_many_lines,
        reason = "one prompt turn sends its attempt, drives output, and settles the prompt result"
    )]
    async fn prompt_turn<P: Publish>(
        &mut self,
        ctx: &TurnContext<'_>,
        run: PromptRun,
        outbox: &mut Outbox<'_, P>,
    ) -> Turned {
        let PromptRun {
            attempt,
            replayed,
            delivered,
        } = run;
        let mut guard = ActivePrompt {
            agent: &self.agent,
            id: &self.id,
            settled: false,
        };
        let started = match self
            .start_prompt(ctx.turn.to_owned(), attempt, replayed)
            .await
        {
            Ok(started) => started,
            Err(error) => {
                return Turned::Finished {
                    outcome: Err(error),
                    settled: false,
                    delivered: None,
                };
            }
        };
        let StartedPrompt {
            mut transcript,
            queued,
            turn,
            pending,
        } = started;
        let Ran {
            ended,
            cancelling,
            saw_update,
            emitted,
        } = self
            .run_turn(
                turn,
                TurnOutput::new(
                    &mut transcript,
                    pending,
                    ctx.cancel,
                    outbox,
                    Some(delivered),
                ),
                ctx.steer,
            )
            .await;
        let result = match ended {
            Ok(PromptReply::Ended(end)) => *end,
            Ok(PromptReply::Delivered) => {
                guard.settled = true;
                drop(guard);
                return match self.end_prompt().await {
                    Ok(_) => Turned::Continue,
                    Err(error) => Turned::Finished {
                        outcome: Err(error),
                        settled: false,
                        delivered: Some(delivered),
                    },
                };
            }
            Err(error) => PromptEnd::Unaccepted(error),
        };
        guard.settled = result.settled();
        drop(guard);
        self.note_prompt_activity(saw_update || matches!(result, PromptEnd::Idle { .. }));
        let delivered = result.delivered_evidence(emitted).then_some(delivered);
        let (outcome, settled) = self
            .finish_prompt(PromptFinish {
                result,
                cancelling,
                transcript: &transcript,
                queued,
            })
            .await;
        Turned::Finished {
            outcome,
            settled,
            delivered,
        }
    }

    async fn finish_prompt(&self, finish: PromptFinish<'_>) -> (Result<Outcome>, bool) {
        let PromptFinish {
            result,
            cancelling,
            transcript,
            mut queued,
        } = finish;
        let settled = result.settled();
        let usage = match self.end_prompt().await {
            Ok(usage) => usage,
            Err(error) => return (Err(error), false),
        };
        let answer = transcript.answer().to_owned();
        let prose = transcript.last_prose().to_owned();
        let (error, progress) = match result {
            PromptEnd::Idle { idle, .. } => {
                return (idle_outcome(idle, answer, &prose, usage), settled);
            }
            PromptEnd::Rejected(error) => (error, PromptProgress::Rejected),
            PromptEnd::Lost { error, .. } => (error, PromptProgress::Accepted),
            PromptEnd::Unaccepted(error) => {
                let progress = if queued.try_recv().is_ok() {
                    PromptProgress::Sent
                } else {
                    PromptProgress::Unsent
                };
                (error, progress)
            }
        };
        let cancelled = cancelling && matches!(error, Error::CancelTimeout | Error::Closed(_));
        let outcome = if cancelled {
            Ok(Outcome {
                answer,
                stop_reason: StopReason::Cancelled,
                usage: turn_usage(usage, None),
            })
        } else {
            Err(error.classify(&prose, progress))
        };
        (outcome, settled)
    }

    /// Folds and publishes updates until this mode ends the turn, then seals
    /// the remaining output for settlement.
    async fn run_turn<P: Publish, M: TurnMode>(
        &self,
        mut turn: Turn<M>,
        mut output: TurnOutput<'_, '_, P>,
        steer: &CancellationToken,
    ) -> Ran<M::End> {
        let cancel = output.cancel;
        let mut ready = self.updates.clone();
        let mut changes = self.watch();
        let ended = loop {
            let quiet = turn.mode.quiet_end();
            let cancelling = turn.cancelling();
            let accepts_steer = turn.accepts_steer();
            let cancel_expires = wait_until(turn.cancel_deadline());
            let cancel_retries = wait_until(turn.cancel_retry_deadline());
            let batch_ready = wait_until(turn.batch_deadline());
            let signal = tokio::select! {
                biased;
                end = turn.mode.response() => break Ok(end),
                () = cancel.cancelled(), if !cancelling => Signal::Cancel,
                () = cancel_expires => Signal::CancelExpired,
                () = cancel_retries => Signal::CancelRetry,
                () = steer.cancelled(), if accepts_steer => Signal::Steer,
                () = batch_ready => Signal::BatchReady,
                end = quiet => break Ok(end),
                Ok(()) = ready.changed() => match self.update_signal(M::QUEUE, &mut output).await {
                    Ok(Some(signal)) => signal,
                    Ok(None) => continue,
                    Err(error) => break Err(error),
                },
                Ok(()) = changes.changed() => Signal::Update,
                end = M::transport_end(&self.agent) => break Ok(end),
            };
            let action = match turn.advance(signal, Instant::now()) {
                Action::Publish => match self.publish(&mut output, &mut turn).await {
                    Ok(action) => action,
                    Err(error) => break Err(error),
                },
                action @ (Action::Wait | Action::Cancel | Action::Timeout | Action::End(_)) => {
                    action
                }
            };
            match action {
                Action::Wait | Action::Publish => {}
                Action::Cancel => self.cancel_prompt().await,
                Action::Timeout => break Err(Error::CancelTimeout),
                Action::End(end) => break Ok(end),
            }
        };
        let cancelling = turn.cancelling();
        drop(turn);
        self.finish_turn::<P, M>(ended, cancelling, output).await
    }

    /// Drains updates queued since the last wake and how urgently they should
    /// be published.
    async fn update_signal(
        &self,
        source: QueueKind,
        output: &mut TurnOutput<'_, '_, impl Publish>,
    ) -> Result<Option<Signal>> {
        let updates = self.drain(source).await?;
        if !output.absorb(updates) {
            return Ok(None);
        }
        Ok(Some(if output.pending.len() >= UPDATE_CAPACITY {
            Signal::BatchReady
        } else {
            Signal::Update
        }))
    }

    /// Ends the turn with the output left after its loop. A connection actor
    /// that stopped fails the turn.
    async fn finish_turn<P: Publish, M: TurnMode>(
        &self,
        mut ended: Result<M::End>,
        cancelling: bool,
        mut output: TurnOutput<'_, '_, P>,
    ) -> Ran<M::End> {
        let finished = match self.drain(M::QUEUE).await {
            Ok(updates) => {
                output.absorb(updates);
                let mut entries = output.transcript.apply(mem::take(&mut output.pending));
                entries.extend(output.transcript.finish());
                self.prepare(entries, None, mem::take(&mut output.reopened))
                    .await
            }
            Err(error) => Err(error),
        };
        match finished {
            Ok(batch) => {
                let delivered = output.batch_delivered(&batch);
                output.outbox.seal(batch, delivered);
            }
            Err(error) => ended = Err(error),
        }
        Ran {
            ended,
            cancelling,
            saw_update: output.post_dispatch.saw_any(),
            emitted: output.emitted,
        }
    }

    /// Publishes the batch a turn has ready, keeping cancellation ordered
    /// ahead of the output it races with.
    async fn publish<P: Publish, M: TurnMode>(
        &self,
        output: &mut TurnOutput<'_, '_, P>,
        turn: &mut Turn<M>,
    ) -> Result<Action<M::End>> {
        output.absorb(self.drain(M::QUEUE).await?);
        let had_pending = !output.pending.is_empty();
        let mut entries = if had_pending {
            output.transcript.apply(mem::take(&mut output.pending))
        } else {
            Vec::new()
        };
        entries.extend(output.transcript.checkpoint());
        let mut batch = self
            .prepare(
                entries,
                Some(output.transcript.live()),
                mem::take(&mut output.reopened),
            )
            .await?;
        output.reopened = mem::take(&mut batch.reopened);
        let foreground = batch.foreground;
        if had_pending || batch.snapshot.is_some() || batch.accepted.is_some() {
            let delivered = output.batch_delivered(&batch);
            let live = batch.live.take();
            output.outbox.seal(batch, delivered);
            self.publish_during_turn(output.outbox.flush(live), output.cancel, turn)
                .await?;
        }
        Ok(turn.after_publish(
            output.transcript.has_open_tools() || !output.reopened.is_empty(),
            foreground,
            Instant::now(),
        ))
    }

    async fn begin(&self, begin: Begin) -> Result<BeginTurn> {
        self.agent
            .connection
            .session(|reply| SessionCommand::Begin(begin, reply))
            .await
    }

    /// Ends the prompt's turn, returning its usage.
    async fn end_prompt(&self) -> Result<Option<UsageUpdate>> {
        self.agent
            .connection
            .session(SessionCommand::EndPrompt)
            .await
    }

    async fn drain(&self, kind: QueueKind) -> Result<Vec<QueuedUpdate>> {
        self.agent
            .connection
            .session(|reply| SessionCommand::Drain(kind, reply))
            .await
    }

    async fn prepare(
        &self,
        entries: Vec<Output>,
        live: Option<LiveTurn>,
        reopened: HashSet<String>,
    ) -> Result<Batch> {
        let batch = Batch {
            entries,
            live,
            reopened,
            snapshot: None,
            accepted: None,
            foreground: Foreground::Unknown,
        };
        self.agent
            .connection
            .session(|reply| SessionCommand::Prepare(Box::new(batch), reply))
            .await
    }

    /// Keeps the publication ordered while delivering a prompt's cancellation
    /// to the harness. A followed turn has no prompt to cancel; its loop ends
    /// on the cancellation instead.
    async fn publish_during_turn<M: TurnMode>(
        &self,
        publishing: impl Future<Output = Result<()>>,
        cancel: &CancellationToken,
        turn: &mut Turn<M>,
    ) -> Result<()> {
        tokio::pin!(publishing);
        tokio::select! {
            biased;
            () = cancel.cancelled(), if matches!(M::QUEUE, QueueKind::Prompt) && !turn.cancelling() => {
                turn.advance(Signal::Cancel, Instant::now());
                self.cancel_prompt().await;
                publishing.await
            }
            result = &mut publishing => result,
        }
    }

    /// Sends `session/cancel`, logging a closed transport: the turn's own
    /// select stops on the closed session too.
    async fn cancel_prompt(&self) {
        if let Err(error) = self.agent.cancel(&self.id).await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                session = %self.id,
                "sending ACP cancel"
            );
        }
    }
}

/// How a prompt's turn ended once the harness went idle: a stop on an error
/// is a failure of the accepted prompt.
fn idle_outcome(
    idle: IdleStateUpdate,
    answer: String,
    prose: &str,
    usage: Option<UsageUpdate>,
) -> Result<Outcome> {
    let tokens = idle.usage.map(|usage| *usage);
    match idle.stop_reason {
        Some(schema::StopReason::Error(error)) => {
            let source = error.error.map_or_else(
                || {
                    agent_client_protocol::Error::internal_error()
                        .data("the harness stopped the turn on an error")
                },
                |error| agent_client_protocol::Error::from(*error),
            );
            Err(Error::protocol("session/prompt", source).classify(prose, PromptProgress::Accepted))
        }
        reason => Ok(Outcome {
            answer,
            stop_reason: reason.map_or(StopReason::EndTurn, stop_reason),
            usage: turn_usage(usage, tokens),
        }),
    }
}

struct ActivePrompt<'a> {
    agent: &'a Client,
    id: &'a str,
    settled: bool,
}

/// The inputs for finishing a prompted turn.
struct PromptFinish<'a> {
    result: PromptEnd,
    cancelling: bool,
    transcript: &'a Transcript,
    queued: oneshot::Receiver<()>,
}

/// How a prompt's turn ended.
enum PromptEnd {
    /// The prompt ended at the harness's idle report; `accepted` says whether
    /// the harness confirmed the prompt with a v2 response.
    Idle {
        idle: IdleStateUpdate,
        accepted: bool,
    },
    /// The harness refused the prompt before inserting it.
    Rejected(Error),
    /// The prompt failed before the harness accepted it.
    Unaccepted(Error),
    /// The prompt request was answered, then the session failed; `accepted` is
    /// whether that answer was a v2 acceptance.
    Lost { error: Error, accepted: bool },
}

/// What the harness made of a prompt.
enum PromptReply {
    /// It answered a retried prompt with a message it already held: the
    /// prompt ran before, and nothing more comes of it.
    Delivered,
    Ended(Box<PromptEnd>),
}

/// One prompt to send: its idempotency key and frozen content.
struct Attempt {
    key: String,
    blocks: FrozenPrompt,
}

/// The prompt a turn sends, what the harness already holds, and which
/// message it is.
struct PromptRun {
    attempt: Attempt,
    replayed: Option<HashSet<String>>,
    delivered: DeliveredPrompt,
}

/// How one prompt of a turn went.
enum Turned {
    /// The turn is over with this outcome, whether its prompt settled, and
    /// which prompt actually delivered.
    Finished {
        outcome: Result<Outcome>,
        settled: bool,
        delivered: Option<DeliveredPrompt>,
    },
    /// The turn goes on to its own prompt: the retried one was delivered
    /// before, or could not be retried.
    Continue,
}

/// The request a prompted turn resolves with.
type PromptResponseFuture = Pin<Box<dyn Future<Output = PromptReply> + Send>>;

/// A prompted turn's transcript and the request that resolves with its answer.
struct StartedPrompt {
    transcript: Transcript,
    queued: oneshot::Receiver<()>,
    turn: Turn<Prompted>,
    /// Idle output drained when the turn started; it belongs to this turn.
    pending: Vec<ObservedUpdate>,
}

/// Updates received after the harness took this turn's prompt, distinct from
/// buffered idle output or updates that arrived before `prompt_written` (v1) /
/// `prompt_accepted` (v2).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PostDispatch {
    /// No update has arrived since the prompt was taken.
    None,
    /// Only non-content session or control updates arrived after the prompt was
    /// taken.
    Control,
    /// At least one transcript-content update arrived after the prompt was
    /// taken.
    Content,
}

impl PostDispatch {
    fn observe(&mut self, updates: &[QueuedUpdate]) {
        for item in updates {
            if item.timing != UpdateTiming::AfterPromptTaken {
                continue;
            }
            if emits_content(&item.update.update) {
                *self = Self::Content;
                return;
            }
            if *self == Self::None {
                *self = Self::Control;
            }
        }
    }

    const fn saw_any(self) -> bool {
        !matches!(self, Self::None)
    }

    const fn saw_content(self) -> bool {
        matches!(self, Self::Content)
    }
}

/// A turn's output between its batches: the transcript it folds into, the
/// updates not folded yet, and where sealed batches go.
struct TurnOutput<'a, 'p, P> {
    transcript: &'a mut Transcript,
    pending: Vec<ObservedUpdate>,
    /// Calls an earlier turn opened that this turn reported on and that are
    /// still open.
    reopened: HashSet<String>,
    /// What updates reached this turn after it began.
    post_dispatch: PostDispatch,
    cancel: &'a CancellationToken,
    outbox: &'a mut Outbox<'p, P>,
    /// Which prompt produced this output, if it came from one.
    delivered: Option<DeliveredPrompt>,
    /// Output entries or live prose were produced from post-dispatch updates.
    emitted: bool,
}

impl<'a, 'p, P> TurnOutput<'a, 'p, P> {
    fn new(
        transcript: &'a mut Transcript,
        pending: Vec<ObservedUpdate>,
        cancel: &'a CancellationToken,
        outbox: &'a mut Outbox<'p, P>,
        delivered: Option<DeliveredPrompt>,
    ) -> Self {
        Self {
            transcript,
            pending,
            reopened: HashSet::new(),
            post_dispatch: PostDispatch::None,
            cancel,
            outbox,
            delivered,
            emitted: false,
        }
    }

    /// Records updates drained from the turn queue, returning whether any
    /// arrived.
    fn absorb(&mut self, updates: Vec<QueuedUpdate>) -> bool {
        if updates.is_empty() {
            return false;
        }
        self.post_dispatch.observe(&updates);
        self.pending
            .extend(updates.into_iter().map(|item| item.update));
        true
    }

    /// Updates post-dispatch emission state for `batch` and returns the
    /// delivered prompt marker only when `batch` carries acceptance or
    /// post-dispatch content (never for pre-dispatch idle output alone).
    fn batch_delivered(&mut self, batch: &Batch) -> Option<DeliveredPrompt> {
        let post_dispatch_emitted = self.post_dispatch.saw_content() && batch.contents_emitted();
        self.emitted |= post_dispatch_emitted;
        if batch.accepted.is_some() || post_dispatch_emitted {
            self.delivered
        } else {
            None
        }
    }
}

impl Drop for ActivePrompt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.agent.try_cancel(self.id);
        }
    }
}

impl PromptEnd {
    const fn settled(&self) -> bool {
        match self {
            Self::Idle { .. } | Self::Rejected(_) => true,
            Self::Unaccepted(_) | Self::Lost { .. } => false,
        }
    }

    /// Whether the prompt actually reached execution: accepted by a v2 harness,
    /// emitted post-dispatch output, or completed at idle without an error. A
    /// prompt rejected by the harness or unsent without post-dispatch output
    /// never consumes its frozen context.
    const fn delivered_evidence(&self, emitted: bool) -> bool {
        match self {
            Self::Idle { idle, accepted } => {
                *accepted
                    || emitted
                    || !matches!(idle.stop_reason, Some(schema::StopReason::Error(_)))
            }
            Self::Lost { accepted, .. } => *accepted || emitted,
            Self::Rejected(_) => false,
            Self::Unaccepted(_) => emitted,
        }
    }
}

/// How a prompt ends: refused or lost on the way in, or at the idle report
/// once the harness accepted it.
async fn prompt_end(
    accepted: impl Future<Output = Result<Option<PromptResponse>>>,
    idle: oneshot::Receiver<IdleStateUpdate>,
    replayed: Option<HashSet<String>>,
) -> PromptReply {
    let end = match accepted.await {
        Ok(Some(response))
            if replayed
                .as_ref()
                .is_some_and(|replayed| replayed.contains(response.message_id.0.as_ref())) =>
        {
            return PromptReply::Delivered;
        }
        Ok(Some(_)) => idle_or_lost(idle, true).await,
        Ok(None) => idle_or_lost(idle, false).await,
        Err(error @ Error::Protocol { .. }) => PromptEnd::Rejected(error),
        Err(
            error @ (Error::Spawn { .. }
            | Error::MissingPipe(_)
            | Error::Closed(_)
            | Error::FrameTooLarge
            | Error::Json(_)
            | Error::Version(_)
            | Error::Unsupported(_)
            | Error::Path(_)
            | Error::Io { .. }
            | Error::Environment(_)
            | Error::Unavailable(_)
            | Error::Selection(_)
            | Error::InvalidOption(_)
            | Error::Timeout(_)
            | Error::Cancelled
            | Error::Turn(_)
            | Error::CancelTimeout
            | Error::Publish(_)),
        ) => PromptEnd::Unaccepted(error),
    };
    PromptReply::Ended(Box::new(end))
}

/// Waits for the idle report of a prompt whose request resolved, turning a
/// closed idle channel into [`PromptEnd::Lost`].
async fn idle_or_lost(idle: oneshot::Receiver<IdleStateUpdate>, accepted: bool) -> PromptEnd {
    idle.await.map_or_else(
        |_| PromptEnd::Lost {
            error: Error::Closed("the harness stopped reporting the prompt's turn".to_owned()),
            accepted,
        },
        |idle| PromptEnd::Idle { idle, accepted },
    )
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline.into()).await,
        None => pending().await,
    }
}

fn turn_usage(update: Option<UsageUpdate>, tokens: Option<schema::Usage>) -> Option<TurnUsage> {
    if update.is_none() && tokens.is_none() {
        return None;
    }
    Some(TurnUsage {
        context: update.as_ref().map(|update| ContextUsage {
            used: update.used,
            size: update.size,
        }),
        cost: update
            .and_then(|update| match update.cost {
                MaybeUndefined::Value(cost) => Some(cost),
                MaybeUndefined::Null | MaybeUndefined::Undefined => None,
            })
            .and_then(|cost| {
                Some(UsageCost {
                    currency: cost.currency,
                    amount: serde_json::Number::from_f64(cost.amount)?.into(),
                })
            }),
        tokens: tokens.map(|tokens| TurnTokens {
            total_tokens: tokens.total_tokens,
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            thought_tokens: tokens.thought_tokens,
            cached_read_tokens: tokens.cached_read_tokens,
            cached_write_tokens: tokens.cached_write_tokens,
        }),
    })
}

/// Updates can share one publish until this delay expires.
const BATCH: Duration = Duration::from_millis(75);
/// A cancelled prompt must settle before the session can be reused.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// How often the cancellation is re-delivered while that grace runs. ACP
/// cancel is a notification with no acknowledgment, so one write can be lost
/// or ignored before the harness ends.
const CANCEL_RETRY: Duration = Duration::from_millis(250);
#[derive(Debug, Clone, Copy)]
pub enum Phase {
    Running,
    /// Input is waiting: end the turn once no tools are open.
    Steering,
    Cancelling {
        deadline: Instant,
        retry: Instant,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum Signal {
    Update,
    BatchReady,
    Steer,
    Cancel,
    /// Re-deliver the cancellation; the harness has not ended yet.
    CancelRetry,
    CancelExpired,
}

#[derive(Debug, Clone, Copy)]
enum Action<E> {
    Wait,
    Publish,
    /// Send `session/cancel` to the harness.
    Cancel,
    Timeout,
    End(E),
}

/// How a followed turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowEnd {
    /// The harness is no longer busy, or input is waiting and no tools are
    /// open.
    Settled,
    Cancelled,
    /// A v1 harness kept tools open past the quiet inference's limit.
    ToolDeadline,
    TransportLost,
}

/// How a followed turn learns the harness is done.
#[derive(Debug, Clone, Copy)]
pub enum Close {
    /// The harness reports its state: the turn ends once it is not busy.
    Signalled,
    /// A v1 harness reports no state outside a prompt.
    Quiet(Quiet),
}

/// Supplies the queue and endings for one turn mode.
trait TurnMode: Send + Sized {
    type End: Send;

    const QUEUE: QueueKind;

    fn response(&mut self) -> impl Future<Output = Self::End> + Send {
        pending()
    }

    fn quiet_end(&self) -> impl Future<Output = Self::End> + Send + use<Self> {
        pending()
    }

    fn transport_end(agent: &Client) -> impl Future<Output = Self::End> + Send {
        let _ = agent;
        pending()
    }

    fn cancel(phase: &mut Phase, now: Instant) -> Action<Self::End>;

    fn after_publish(
        &mut self,
        phase: &mut Phase,
        has_open_tools: bool,
        foreground: Foreground,
        now: Instant,
    ) -> Action<Self::End>;
}

struct Prompted(PromptResponseFuture);

impl TurnMode for Prompted {
    type End = PromptReply;

    const QUEUE: QueueKind = QueueKind::Prompt;

    fn response(&mut self) -> impl Future<Output = PromptReply> + Send {
        self.0.as_mut()
    }

    fn cancel(phase: &mut Phase, now: Instant) -> Action<PromptReply> {
        *phase = Phase::Cancelling {
            deadline: now + CANCEL_GRACE,
            retry: now + CANCEL_RETRY,
        };
        Action::Cancel
    }

    fn after_publish(
        &mut self,
        phase: &mut Phase,
        has_open_tools: bool,
        _foreground: Foreground,
        now: Instant,
    ) -> Action<PromptReply> {
        if matches!(phase, Phase::Steering) && !has_open_tools {
            Self::cancel(phase, now)
        } else {
            Action::Wait
        }
    }
}

impl TurnMode for Close {
    type End = FollowEnd;

    const QUEUE: QueueKind = QueueKind::Idle;

    fn quiet_end(&self) -> impl Future<Output = FollowEnd> + Send + use<> {
        let close = *self;
        async move {
            match close {
                Self::Quiet(quiet) => {
                    sleep_until(quiet.deadline().into()).await;
                    match quiet.expired() {
                        Expired::Tools => FollowEnd::ToolDeadline,
                        Expired::Quiet => FollowEnd::Settled,
                    }
                }
                Self::Signalled => pending().await,
            }
        }
    }

    async fn transport_end(agent: &Client) -> FollowEnd {
        let _ = agent.closed().await;
        FollowEnd::TransportLost
    }

    fn cancel(_phase: &mut Phase, _now: Instant) -> Action<FollowEnd> {
        Action::End(FollowEnd::Cancelled)
    }

    fn after_publish(
        &mut self,
        phase: &mut Phase,
        has_open_tools: bool,
        foreground: Foreground,
        now: Instant,
    ) -> Action<FollowEnd> {
        let steering = matches!(phase, Phase::Steering);
        let settled = match self {
            Self::Quiet(quiet) => {
                quiet.published(has_open_tools, now);
                steering && !has_open_tools
            }
            // The harness takes waiting input as a new prompt while it works.
            Self::Signalled => steering || !foreground.busy(),
        };
        if settled {
            Action::End(FollowEnd::Settled)
        } else {
            Action::Wait
        }
    }
}

struct Turn<M> {
    mode: M,
    phase: Phase,
    batch: Option<Instant>,
}

impl<M: TurnMode> Turn<M> {
    fn new(mode: M, now: Instant, has_updates: bool) -> Self {
        Self {
            mode,
            phase: Phase::Running,
            batch: has_updates.then(|| now + BATCH),
        }
    }

    pub const fn batch_deadline(&self) -> Option<Instant> {
        self.batch
    }

    pub const fn cancel_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { deadline, .. } => Some(deadline),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub const fn cancel_retry_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cancelling { retry, .. } => Some(retry),
            Phase::Running | Phase::Steering => None,
        }
    }

    pub const fn accepts_steer(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }

    pub const fn cancelling(&self) -> bool {
        matches!(self.phase, Phase::Cancelling { .. })
    }

    pub fn advance(&mut self, signal: Signal, now: Instant) -> Action<M::End> {
        match signal {
            Signal::Update if !matches!(self.phase, Phase::Steering) => {
                self.batch.get_or_insert(now + BATCH);
                Action::Wait
            }
            Signal::Update | Signal::BatchReady => {
                self.batch = None;
                Action::Publish
            }
            Signal::Steer => {
                self.phase = Phase::Steering;
                self.batch = None;
                Action::Publish
            }
            Signal::Cancel => M::cancel(&mut self.phase, now),
            Signal::CancelRetry if self.cancelling() => {
                self.retry(now);
                Action::Cancel
            }
            Signal::CancelRetry => Action::Wait,
            Signal::CancelExpired => Action::Timeout,
        }
    }

    /// Called after every publish with whether any tool call is still open,
    /// including ones from earlier turns that this turn reported on, and
    /// what the harness last said it is doing.
    pub fn after_publish(
        &mut self,
        has_open_tools: bool,
        foreground: Foreground,
        now: Instant,
    ) -> Action<M::End> {
        self.mode
            .after_publish(&mut self.phase, has_open_tools, foreground, now)
    }

    fn retry(&mut self, now: Instant) {
        if let Phase::Cancelling { retry, .. } = &mut self.phase {
            *retry = now + CANCEL_RETRY;
        }
    }
}
