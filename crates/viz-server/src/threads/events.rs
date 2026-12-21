//! Per-thread revisioned events and the in-process bot event bus.

use tokio::sync::broadcast;
use viz_protocol::{
    Event, HarnessOption, SlashCommand, ThreadEvent, ThreadId, TurnId, TurnOutcome,
};

use super::Actor;

const BUS_CAPACITY: usize = 512;

/// One thread event and the actor revision it produced.
#[derive(Debug, Clone)]
pub struct Revisioned {
    pub revision: u64,
    pub change: ThreadEvent,
}

/// In-process notifications consumed by bots without coupling the actor to
/// bot delivery state.
#[derive(Debug, Clone)]
pub enum ThreadBusEvent {
    /// A turn started executing in its thread actor.
    TurnStarted {
        thread_id: ThreadId,
        turn_id: TurnId,
        reply_to: Option<String>,
    },
    /// A turn reached a terminal state.
    TurnEnded {
        thread_id: ThreadId,
        turn_id: TurnId,
        outcome: TurnOutcome,
        answer: Option<String>,
        error: Option<String>,
        reply_to: Option<String>,
    },
    /// A subagent thread's turn reached a terminal state.
    ChildFinished {
        child_thread_id: ThreadId,
        outcome: TurnOutcome,
        answer: Option<String>,
        error: Option<String>,
    },
}

/// Broadcast bus for bot-facing thread lifecycle events.
#[derive(Debug, Clone)]
pub struct ThreadBus {
    sender: broadcast::Sender<ThreadBusEvent>,
}

impl ThreadBus {
    #[must_use]
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(BUS_CAPACITY);
        Self { sender }
    }

    pub fn publish(&self, event: ThreadBusEvent) {
        if self.sender.send(event).is_err() {
            tracing::trace!("thread bus event dropped: no subscribers");
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ThreadBusEvent> {
        self.sender.subscribe()
    }
}

impl Default for ThreadBus {
    fn default() -> Self {
        Self::new()
    }
}

impl Actor {
    /// Emits one thread event under the next consecutive revision.
    pub(super) fn emit(&mut self, change: ThreadEvent) {
        self.revision += 1;
        let event = Revisioned {
            revision: self.revision,
            change,
        };
        if self.events.send(event).is_err() {
            tracing::trace!(thread = %self.thread_id, "no thread subscribers");
        }
    }

    /// Marks the thread summary changed; [`Self::publish_summary`] sends it
    /// once at the end of the actor step.
    pub(super) const fn workspace_changed(&mut self) {
        self.summary_changed = true;
    }

    pub(super) fn send_workspace(&self, event: Event) {
        if self.workspace.send(event).is_err() {
            tracing::trace!("workspace event dropped: no subscribers");
        }
    }

    pub(super) async fn publish_summary(&mut self) {
        if !std::mem::take(&mut self.summary_changed) {
            return;
        }
        match self.store.get_thread(self.thread_id.clone()).await {
            Ok(Some(stored)) => {
                let mut summary = stored.summary;
                summary.status = self.status;
                self.send_workspace(Event::ThreadSummaryUpserted(summary));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, thread = %self.thread_id, "reading thread summary");
                self.send_workspace(Event::WorkspaceInvalidated);
            }
        }
    }

    pub(super) fn emit_turn(&mut self, turn: viz_protocol::TurnSummary) {
        self.emit(ThreadEvent::TurnUpserted { turn });
    }

    /// Emits the current live state and presence to subscribers.
    pub(super) fn emit_live(
        &mut self,
        available_options: Option<Vec<HarnessOption>>,
        commands: Option<Vec<SlashCommand>>,
    ) {
        let state = self.live_state();
        let status = state.status();
        if status != self.status {
            self.status = status;
            let _previous = self.status_tx.send_replace(status);
            self.workspace_changed();
        }
        self.emit(ThreadEvent::Live {
            state,
            presence: self.presence(),
            available_options,
            commands,
        });
    }
}

/// Builds the `TurnStarted` payload for an active turn.
pub(super) fn turn_started(
    thread_id: &ThreadId,
    turn_id: &TurnId,
    reply_to: Option<&str>,
) -> ThreadBusEvent {
    ThreadBusEvent::TurnStarted {
        thread_id: thread_id.clone(),
        turn_id: turn_id.clone(),
        reply_to: reply_to.map(str::to_owned),
    }
}
