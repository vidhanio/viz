//! Coalesced streaming blocks for active turns.

use tokio::time::Instant;
use viz_acp::HarnessEvent;
use viz_protocol::{
    DeltaKind, EntryData, EntryId, HarnessOption, NoticeLevel, SlashCommand, ThreadEvent,
};

use super::{Actor, STREAM_INTERVAL};
use crate::store::StoreError;

/// Accumulated streamed text for one entry, with how much subscribers have
/// already received.
#[derive(Debug)]
pub(super) struct Block {
    pub(super) entry: EntryId,
    pub(super) kind: DeltaKind,
    pub(super) text: String,
    pub(super) sent: usize,
}

impl Actor {
    pub(super) async fn on_delta(&mut self, entry: EntryId, kind: DeltaKind, chunk: String) {
        if kind == DeltaKind::ToolOutput {
            return;
        }
        let same = self
            .active_turn()
            .and_then(|turn| turn.block.as_ref())
            .is_some_and(|block| block.entry == entry && block.kind == kind);
        if !same {
            if let Err(error) = self.flush_block().await {
                return self.durable_failure(error).await;
            }
            if let Some(turn) = self.active_turn_mut() {
                turn.block = Some(Block {
                    entry,
                    kind,
                    text: String::new(),
                    sent: 0,
                });
            }
        }
        if let Some(turn) = self.active_turn_mut()
            && let Some(block) = &mut turn.block
        {
            block.text.push_str(&chunk);
            turn.stream_due
                .get_or_insert_with(|| Instant::now() + STREAM_INTERVAL);
        }
    }

    pub(super) fn flush_stream(&mut self) {
        let Some(turn) = self.active_turn_mut() else {
            return;
        };
        turn.stream_due = None;
        let Some(block) = &mut turn.block else {
            return;
        };
        if block.sent >= block.text.len() {
            return;
        }
        let chunk = block.text[block.sent..].to_owned();
        block.sent = block.text.len();
        let event = ThreadEvent::StreamDelta {
            entry_id: block.entry.clone(),
            kind: block.kind,
            chunk,
        };
        self.emit(event);
    }

    pub(super) async fn flush_block(&mut self) -> Result<(), StoreError> {
        self.flush_stream();
        let Some(turn) = self.active_turn_mut() else {
            return Ok(());
        };
        turn.stream_due = None;
        let Some(block) = turn.block.take() else {
            return Ok(());
        };
        if block.text.is_empty() {
            return Ok(());
        }
        let data = match block.kind {
            DeltaKind::Text => {
                if let Some(turn) = self.active_turn_mut() {
                    turn.answer = Some(block.text.clone());
                }
                EntryData::Text { text: block.text }
            }
            DeltaKind::Thought => EntryData::Thought { text: block.text },
            DeltaKind::ToolOutput => return Ok(()),
        };
        let entry = self.persist_entry(block.entry, data).await?;
        self.emit(ThreadEvent::EntryUpserted { entry });
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one dispatch handles every harness event in protocol order"
    )]
    pub(super) async fn handle_event(&mut self, event: HarnessEvent) {
        match event {
            HarnessEvent::Delta { entry, kind, chunk } => self.on_delta(entry, kind, chunk).await,
            HarnessEvent::Tool { entry, call } => self.durable(entry, EntryData::Tool(call)).await,
            HarnessEvent::CancelSent => self.on_cancel_sent(),
            HarnessEvent::Plan { entries } => {
                let Some(entry) = self
                    .active_turn_mut()
                    .map(|turn| turn.plan_entry_id.get_or_insert_with(EntryId::new).clone())
                else {
                    return;
                };
                self.durable(entry, EntryData::Plan { entries }).await;
            }
            HarnessEvent::Question(pending) => self.on_question(pending),
            HarnessEvent::Withdrawn(id) => {
                let removed = self
                    .active_turn_mut()
                    .is_some_and(|turn| turn.questions.remove(&id).is_some());
                if removed {
                    self.emit_live(None, None);
                }
            }
            HarnessEvent::Usage(_) => {}
            HarnessEvent::Options(options) => {
                self.observe_live(Some(&options), None);
                self.options = options;
                self.emit_live(Some(self.options.clone()), None);
            }
            HarnessEvent::Commands(commands) => {
                self.observe_live(None, Some(&commands));
                self.slash_commands = commands;
                self.emit_live(None, Some(self.slash_commands.clone()));
            }
            HarnessEvent::Title(title) => self.on_title(&title).await,
            HarnessEvent::Compaction { entry, summary } => {
                self.durable(entry, EntryData::Compaction { summary }).await;
            }
            HarnessEvent::Error { entry, message } => {
                self.durable(entry, EntryData::Error { message }).await;
            }
            HarnessEvent::Notice { level, message } => {
                self.emit(ThreadEvent::Notice { level, message });
            }
            HarnessEvent::TurnDone {
                end,
                usage,
                session_closed,
            } => {
                self.complete_turn_with(end, Some(&usage), session_closed)
                    .await;
            }
            HarnessEvent::Exited { message } => self.harness_gone(message).await,
            HarnessEvent::ReconcileFailed { message } => {
                self.on_reconcile_failed(message);
            }
            HarnessEvent::PromptDispatched { session_id } => {
                self.on_prompt_dispatched(session_id).await;
            }
        }
    }

    async fn on_prompt_dispatched(&mut self, session_id: String) {
        let settings = self.active_turn().map(|turn| turn.settings().clone());
        if let Some(settings) = settings {
            self.execution.record_applied_settings(settings);
        }
        self.persist_session(session_id).await;
    }

    fn observe_live(&self, options: Option<&[HarnessOption]>, commands: Option<&[SlashCommand]>) {
        if let Some(harness_id) = self.execution.active_harness_id() {
            self.settings
                .catalog
                .observe_live(harness_id, options, commands);
        }
    }

    fn on_reconcile_failed(&mut self, message: String) {
        if let Some(harness_id) = self.execution.active_harness_id() {
            let harness_id = harness_id.to_owned();
            self.settings
                .catalog
                .invalidate_live(&harness_id, message.clone());
        }
        self.emit(ThreadEvent::Notice {
            level: NoticeLevel::Error,
            message,
        });
    }

    async fn durable(&mut self, entry_id: EntryId, data: EntryData) {
        if let Err(error) = self.flush_block().await {
            return self.durable_failure(error).await;
        }
        match self.persist_entry(entry_id, data).await {
            Ok(entry) => self.emit(ThreadEvent::EntryUpserted { entry }),
            Err(error) => self.durable_failure(error).await,
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut keeps the actor future Send without making opening futures Sync"
    )]
    pub(super) async fn persist_entry(
        &mut self,
        entry_id: EntryId,
        data: EntryData,
    ) -> Result<viz_protocol::Entry, StoreError> {
        let turn_id = self
            .active_turn()
            .map(|turn| turn.started.summary.id.clone());
        self.store
            .upsert_entry(self.thread_id.clone(), entry_id, turn_id, data)
            .await
    }

    async fn on_title(&mut self, title: &str) {
        if !title.is_empty()
            && self
                .store
                .set_title_if_empty(self.thread_id.clone(), title)
                .await
                .unwrap_or(false)
        {
            self.workspace_changed();
        }
    }
}
