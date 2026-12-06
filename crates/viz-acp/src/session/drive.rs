//! Drives a prompt and publishes its batched and final transcript updates.

use std::{
    collections::HashSet,
    future::{Future, Ready},
    mem,
    pin::Pin,
    time::Instant,
};

use tokio::{sync::oneshot, time::sleep_until};
use tokio_util::sync::CancellationToken;
use viz_protocol::{ContextUsage, ToolCallStatus, TurnTokens, TurnUsage, UsageCost};

use super::{
    Session, SessionCommand, SessionSnapshot,
    state::{QueueKind, State},
};
use crate::{
    Body, Client, Error, LiveTurn, ObservedUpdate, Output, StoredAttachment, ToolCall, Transcript,
    error::Result,
    failure::PromptProgress,
    local_io::Host,
    prompt::{build_prompt, load_attachments},
    schema::{ContentBlock, PromptRequest, PromptResponse, StopReason},
    turn::{Action, IdleEnd, Signal, Turn},
};

/// One prompt turn's input.
#[derive(Debug)]
pub struct Prompt<'a> {
    pub prompt: &'a viz_protocol::Prompt,
    pub handoff: Option<&'a str>,
    pub cwd: &'a std::path::Path,
    /// The live turn's identity; text run keys extend it.
    pub turn: String,
    pub attachments: &'a [StoredAttachment],
    /// Cancelling sends `session/cancel` at once; the turn then ends
    /// `cancelled`.
    pub cancel: CancellationToken,
    /// Steering waits until no tool calls are open before sending
    /// `session/cancel`, so tool execution finishes cleanly before
    /// interjecting.
    pub steer: CancellationToken,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The agent's message text.
    pub answer: String,
    /// The ACP stop reason, such as `end_turn` or `cancelled`.
    pub stop_reason: StopReason,
    /// Per-turn token usage, when reported with the response.
    pub usage: Option<TurnUsage>,
}

/// A turn's result and the final transcript output that belongs with it.
#[derive(Debug)]
pub struct Finished {
    /// The harness's answer, or why the turn failed after it began.
    pub outcome: Result<Outcome>,
    /// Entries and session state to commit with the outcome in one writer
    /// transaction.
    pub output: FinalOutput,
}

/// The final transcript batch and session snapshot of a turn.
#[derive(Debug)]
pub struct FinalOutput {
    /// The ACP session the entries belong to.
    pub session: String,
    /// Final entries, in commit order, with no live tail.
    pub entries: Vec<Output>,
    /// Session state to persist with the entries.
    pub snapshot: Option<SessionSnapshot>,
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
struct Ran {
    ended: Ended,
    /// `session/cancel` was sent.
    cancelling: bool,
    saw_update: bool,
    entries: Vec<Output>,
    snapshot: Option<SessionSnapshot>,
}

enum Ended {
    /// The harness answered the prompt, or failed to.
    Answer(Result<PromptResponse>),
    Idle(IdleEnd),
    /// A publish failed, or a cancelled prompt did not settle in time.
    Failed(Error),
}

impl Session {
    /// Runs one prompt turn. `updates` receives the entries committed during
    /// the turn, in order, with the live tail that follows them and a snapshot
    /// when session state changed since its previous call; calls are serial,
    /// batched about every 75 ms. The final entries are returned in
    /// [`Finished::output`] instead, so the caller can commit them with the
    /// settlement. ACP prompts have no idempotency key, so a turn is never
    /// retried.
    ///
    /// # Errors
    ///
    /// When the turn could not begin. A turn that began returns failures in
    /// [`Finished::outcome`] with its final entries, so they can be settled;
    /// the session is then no longer alive.
    pub async fn prompt<F, Fut, E>(&mut self, input: Prompt<'_>, mut updates: F) -> Result<Finished>
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        if !self.is_alive() {
            return Err(Error::Closed(
                "the session cannot take another turn".to_owned(),
            ));
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let bytes = load_attachments(input.attachments, self.agent.capabilities()).await?;
        let attachments: Vec<_> = input
            .attachments
            .iter()
            .zip(bytes.iter().map(Option::as_deref))
            .collect();
        let mut blocks = build_prompt(
            input.prompt,
            input.cwd,
            &attachments,
            self.agent.capabilities(),
        )?;
        let mut preamble = String::new();
        for text in [self.instructions.as_deref(), input.handoff]
            .into_iter()
            .flatten()
        {
            preamble.push_str(text.trim_end());
            preamble.push_str("\n\n");
        }
        if !preamble.is_empty() {
            match blocks.first_mut() {
                Some(ContentBlock::Text(text)) => text.text.insert_str(0, &preamble),
                _ => blocks.insert(0, ContentBlock::from(preamble)),
            }
        }
        if input.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.broken = true;
        self.instructions = None;
        let (finished, settled) = self.prompt_turn(input, blocks, &mut updates).await;
        self.broken = !settled || self.agent.is_closed();
        Ok(finished)
    }

    /// Follows output the harness sends with no prompt running, as one turn:
    /// the same fold, batching, and terminal output as [`Self::prompt`],
    /// ending once the harness goes quiet. The final entries are returned
    /// for the caller to commit with the settlement. Works on a session whose
    /// transport has closed, to save what it buffered.
    pub async fn follow<F, Fut, E>(&self, input: Follow, mut updates: F) -> Finished
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        let (pending, usage) = self
            .agent
            .connection
            .session(|reply| SessionCommand::Begin(QueueKind::Idle, reply))
            .await;
        let turn = Turn::idle(Instant::now(), !pending.is_empty());
        let mut transcript = Transcript::new(input.turn).with_usage(usage);
        let ran = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Idle,
                pending,
                None::<Pin<&mut Ready<Result<PromptResponse>>>>,
                (&input.cancel, &input.steer),
                &mut updates,
            )
            .await;
        let stop_reason = match ran.ended {
            Ended::Idle(IdleEnd::Quiet) => Ok(StopReason::EndTurn),
            Ended::Idle(IdleEnd::Cancelled) => Ok(StopReason::Cancelled),
            Ended::Idle(IdleEnd::ToolDeadline) => {
                Err(Error::Timeout("autonomous turn tools".to_owned()))
            }
            Ended::Idle(IdleEnd::TransportLost) => Err(Error::Closed(
                "the harness closed during an autonomous turn".to_owned(),
            )),
            Ended::Failed(error) => Err(error),
            Ended::Answer(_) => unreachable!("an idle turn has no prompt to answer"),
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
            output: FinalOutput {
                session: self.id.clone(),
                entries: ran.entries,
                snapshot: ran.snapshot,
            },
        }
    }

    async fn prompt_turn<F, Fut, E>(
        &mut self,
        input: Prompt<'_>,
        blocks: Vec<ContentBlock>,
        updates: &mut F,
    ) -> (Finished, bool)
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        let mut guard = ActivePrompt {
            agent: &self.agent,
            id: &self.id,
            settled: false,
        };
        let (pending, usage) = self
            .agent
            .connection
            .session(|reply| SessionCommand::Begin(QueueKind::Prompt, reply))
            .await;
        let mut transcript = Transcript::new(input.turn).with_usage(usage);
        let (accepted, mut queued) = oneshot::channel();
        let response = self
            .agent
            .prompt_request(PromptRequest::new(self.id.clone(), blocks), accepted);
        tokio::pin!(response);
        let turn = Turn::prompt(Instant::now(), !pending.is_empty());
        let ran = self
            .run_turn(
                turn,
                &mut transcript,
                QueueKind::Prompt,
                pending,
                Some(response.as_mut()),
                (&input.cancel, &input.steer),
                updates,
            )
            .await;
        let result = match ran.ended {
            Ended::Answer(result) => {
                guard.settled = true;
                result
            }
            Ended::Failed(error) => Err(error),
            Ended::Idle(_) => unreachable!("a prompt turn ends with its answer"),
        };
        let settled = guard.settled;
        drop(guard);
        let usage = self
            .agent
            .connection
            .session(SessionCommand::EndPrompt)
            .await;
        self.prompted |= ran.saw_update || result.is_ok();
        let answer = transcript.answer().to_owned();
        let prose = transcript.last_prose().to_owned();
        let output = FinalOutput {
            session: self.id.clone(),
            entries: ran.entries,
            snapshot: ran.snapshot,
        };
        let response = match result {
            Ok(response) => response,
            Err(Error::CancelTimeout | Error::Closed(_)) if ran.cancelling => {
                PromptResponse::new(StopReason::Cancelled)
            }
            Err(error) => {
                let progress = if queued.try_recv().is_ok() {
                    PromptProgress::Queued
                } else {
                    PromptProgress::Unqueued
                };
                return (
                    Finished {
                        outcome: Err(crate::failure::classify(error, &prose, progress)),
                        output,
                    },
                    settled,
                );
            }
        };
        (
            Finished {
                outcome: Ok(Outcome {
                    answer,
                    stop_reason: response.stop_reason,
                    usage: turn_usage(usage, response.usage),
                }),
                output,
            },
            settled,
        )
    }

    /// The one turn loop. Folds `source`'s updates into `transcript` and
    /// publishes them in batches, with terminal output filled in, until the
    /// prompt's `response` arrives or, for an idle turn (no `response`), the
    /// [`Turn`] decides it is over. Then it publishes what is left.
    #[expect(
        clippy::too_many_arguments,
        reason = "the loop's inputs differ only in where prompt and idle turns get them"
    )]
    async fn run_turn<F, Fut, E, R>(
        &self,
        mut turn: Turn,
        transcript: &mut Transcript,
        source: QueueKind,
        mut pending: Vec<ObservedUpdate>,
        mut response: Option<Pin<&mut R>>,
        (cancel, steer): (&CancellationToken, &CancellationToken),
        updates: &mut F,
    ) -> Ran
    where
        F: FnMut(Vec<Output>, Option<LiveTurn>, Option<SessionSnapshot>) -> Fut + Send,
        Fut: Future<Output = std::result::Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
        R: Future<Output = Result<PromptResponse>>,
    {
        let idle = matches!(source, QueueKind::Idle);
        let mut ready = self.updates.clone();
        // Calls an earlier turn opened that this turn reported on and that are
        // still open.
        let mut reopened = HashSet::new();
        let mut saw_update = false;
        let ended = loop {
            let signal = tokio::select! {
                biased;
                result = answer(&mut response) => break Ended::Answer(result),
                () = cancel.cancelled(), if !turn.cancelling() => Signal::Cancel,
                () = wait_until(turn.cancel_deadline()) => Signal::CancelExpired,
                () = wait_until(turn.cancel_retry_deadline()) => Signal::CancelRetry,
                () = steer.cancelled(), if turn.accepts_steer() => Signal::Steer,
                () = wait_until(turn.batch_deadline()) => Signal::BatchReady,
                () = wait_until(turn.idle_deadline()) => Signal::IdleExpired,
                Ok(()) = ready.changed() => {
                    let updates = self.drain(source).await;
                    if updates.is_empty() {
                        continue;
                    }
                    saw_update = true;
                    pending.extend(updates);
                    if pending.len() >= super::state::UPDATE_CAPACITY {
                        Signal::BatchReady
                    } else {
                        Signal::Update
                    }
                }
                _ = self.agent.closed(), if idle => Signal::Closed,
            };
            let action = match turn.advance(signal, Instant::now()) {
                Action::Publish => {
                    let before = pending.len();
                    pending.extend(self.drain(source).await);
                    saw_update |= pending.len() > before;
                    if !pending.is_empty() {
                        let entries = transcript.apply(mem::take(&mut pending));
                        let batch = self
                            .prepare(entries, Some(transcript.live()), reopened)
                            .await;
                        reopened = batch.reopened;
                        let publishing = updates(batch.entries, batch.live, batch.snapshot);
                        match self
                            .publish_during_turn(publishing, cancel, &mut turn, idle)
                            .await
                        {
                            Ok(()) => {}
                            Err(error) => break Ended::Failed(error),
                        }
                    }
                    turn.after_publish(
                        transcript.has_open_tools() || !reopened.is_empty(),
                        Instant::now(),
                    )
                }
                action => action,
            };
            match action {
                Action::Wait | Action::Publish => {}
                Action::Cancel => {
                    let _ = self.agent.cancel(&self.id).await;
                }
                Action::Timeout => break Ended::Failed(Error::CancelTimeout),
                Action::End(end) => break Ended::Idle(end),
            }
        };
        let before = pending.len();
        pending.extend(self.drain(source).await);
        saw_update |= pending.len() > before;
        let mut entries = transcript.apply(pending);
        entries.extend(transcript.finish());
        let batch = self.prepare(entries, None, reopened).await;
        Ran {
            ended,
            cancelling: turn.cancelling(),
            saw_update,
            entries: batch.entries,
            snapshot: batch.snapshot,
        }
    }

    async fn drain(&self, kind: QueueKind) -> Vec<ObservedUpdate> {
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
    ) -> Batch {
        let batch = Batch {
            entries,
            live,
            reopened,
            snapshot: None,
        };
        self.agent
            .connection
            .session(|reply| SessionCommand::Prepare(Box::new(batch), reply))
            .await
    }

    /// Keeps the publication ordered while delivering a prompt's cancellation
    /// to the harness. An idle turn has no prompt to cancel; its loop ends
    /// on the cancellation instead.
    async fn publish_during_turn<E>(
        &self,
        publishing: impl Future<Output = std::result::Result<(), E>>,
        cancel: &CancellationToken,
        turn: &mut Turn,
        idle: bool,
    ) -> Result<()>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        tokio::pin!(publishing);
        let result = tokio::select! {
            biased;
            () = cancel.cancelled(), if !idle && !turn.cancelling() => {
                let _ = turn.advance(Signal::Cancel, Instant::now());
                let _ = self.agent.cancel(&self.id).await;
                publishing.await
            }
            result = &mut publishing => result,
        };
        result.map_err(|error| Error::Publish(Box::new(error)))
    }
}

pub struct Batch {
    entries: Vec<Output>,
    live: Option<LiveTurn>,
    reopened: HashSet<String>,
    pub(super) snapshot: Option<SessionSnapshot>,
}

impl State {
    pub(super) fn prepare(&mut self, batch: &mut Batch, host: &Host) {
        self.track_tools(&batch.entries, &mut batch.reopened);
        let session = crate::schema::SessionId::new(self.session_id().to_owned());
        for entry in &mut batch.entries {
            if let Output::Entry(entry) = entry
                && let Body::Tool(tool) = &mut entry.body
            {
                fill_tool_terminals(host, &session, tool);
            }
        }
        if let Some(live) = &mut batch.live {
            for entry in &mut live.entries {
                if let Body::Tool(tool) = &mut entry.body {
                    fill_tool_terminals(host, &session, tool);
                }
            }
        }
    }

    /// Records which calls are open in the session, which outlives turns, and
    /// keeps `reopened` to the calls from earlier turns that this turn reported
    /// on and that are still open. A report without a status leaves a call as
    /// it was.
    fn track_tools(&mut self, entries: &[Output], reopened: &mut HashSet<String>) {
        for output in entries {
            match output {
                Output::Entry(entry) => {
                    if let Body::Tool(tool) = &entry.body {
                        self.set_tool_open(&tool.id, is_open(tool.status));
                    }
                }
                Output::ToolPatch(patch) => {
                    if let Some(status) = patch.status() {
                        self.set_tool_open(&patch.id, is_open(status));
                    }
                    if self.is_tool_open(&patch.id) {
                        reopened.insert(patch.id.clone());
                    } else {
                        reopened.remove(&patch.id);
                    }
                }
            }
        }
    }
}

fn fill_tool_terminals(host: &Host, session: &crate::schema::SessionId, tool: &mut ToolCall) {
    let mut updated = false;
    for terminal in &mut tool.terminals {
        if let Some(output) = host.tool_output(
            session,
            &crate::schema::TerminalId::new(terminal.id.clone()),
        ) {
            updated = true;
            crate::tool::host_output(terminal, output);
            if terminal.exit.is_some() {
                tool.exit.clone_from(&terminal.exit);
            }
        }
    }
    if updated {
        crate::tool::normalize_output(tool);
    }
}

struct ActivePrompt<'a> {
    agent: &'a Client,
    id: &'a str,
    settled: bool,
}

impl Drop for ActivePrompt<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.agent.try_cancel(self.id);
        }
    }
}

const fn is_open(status: ToolCallStatus) -> bool {
    matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress)
}

/// The prompt's answer, or never for an idle turn.
async fn answer<R: Future + Unpin>(response: &mut Option<R>) -> R::Output {
    match response {
        Some(response) => response.await,
        None => std::future::pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Converts an ACP stop reason into the protocol's typed
/// [`viz_protocol::StopReason`].
#[must_use]
pub fn stop_reason_name(reason: StopReason) -> viz_protocol::StopReason {
    let raw = serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{reason:?}"));
    viz_protocol::StopReason::from_wire(&raw)
}

fn turn_usage(
    update: Option<crate::schema::UsageUpdate>,
    tokens: Option<crate::schema::Usage>,
) -> Option<TurnUsage> {
    if update.is_none() && tokens.is_none() {
        return None;
    }
    Some(TurnUsage {
        context: update.as_ref().map(|update| ContextUsage {
            used: update.used,
            size: update.size,
        }),
        cost: update.and_then(|update| update.cost).and_then(|cost| {
            Some(UsageCost {
                currency: cost.currency,
                amount: serde_json::Number::from_f64(cost.amount)?,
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
