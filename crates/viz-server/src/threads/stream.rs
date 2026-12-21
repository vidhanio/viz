//! Coalesced streaming blocks for active turns.

use tokio::time::Instant;
use viz_protocol::{DeltaKind, EntryData, EntryId, ThreadEvent};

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
}
