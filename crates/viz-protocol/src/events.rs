//! Asynchronous push events: targeted workspace updates and revisioned
//! per-subscription thread events.

use serde::{Deserialize, Serialize};

use crate::{
    DeltaKind, Entry, EntryId, HarnessInfo, HarnessOption, HarnessPresence, SlashCommand,
    SubscriptionId, SubscriptionUsage, ThreadId, ThreadLiveState, ThreadSummary, TurnSummary,
};

/// Asynchronous push event sent by the server over an active connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A thread was created or its summary changed (metadata, move, title, or
    /// live status).
    ThreadSummaryUpserted(ThreadSummary),
    /// A thread was permanently deleted.
    ThreadRemoved {
        /// Deleted thread identifier.
        id: ThreadId,
    },
    /// The harness catalog changed; replaces the previous list.
    HarnessesChanged {
        /// Complete current harness catalog.
        harnesses: Vec<HarnessInfo>,
    },
    /// Subscription usage limits changed; replaces the previous list.
    SubscriptionsChanged {
        /// Complete current subscription usage list.
        subscriptions: Vec<SubscriptionUsage>,
    },
    /// Targeted workspace events were lost; clients refetch the snapshot.
    WorkspaceInvalidated,
    /// One change to a thread this connection subscribed to.
    Thread {
        /// Subscription returned by `thread.subscribe`.
        subscription_id: SubscriptionId,
        /// Consecutive per-thread revision; a gap means events were lost.
        revision: u64,
        /// Subscribed thread identifier.
        thread_id: ThreadId,
        /// What changed.
        change: ThreadEvent,
    },
}

/// One change emitted by a thread actor, delivered to its subscribers as
/// [`Event::Thread`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThreadEvent {
    /// A durable transcript entry was inserted or updated in place.
    EntryUpserted {
        /// Inserted or updated entry.
        entry: Entry,
    },
    /// A turn summary was created or changed (enqueue, start, or finish).
    TurnUpserted {
        /// Current turn summary.
        turn: TurnSummary,
    },
    /// Ephemeral coalesced streaming output chunk (not persisted to SQLite).
    StreamDelta {
        /// Entry currently being streamed.
        entry_id: EntryId,
        /// Output stream channel.
        kind: DeltaKind,
        /// Appended text chunk.
        chunk: String,
    },
    /// Live in-memory state update.
    Live {
        /// Current live state, carrying the pending question when blocked.
        state: ThreadLiveState,
        /// Whether a harness session is closed, opening, or ready.
        presence: HarnessPresence,
        /// Updated harness options when reported by the session.
        available_options: Option<Vec<HarnessOption>>,
        /// Updated slash commands when reported by the session.
        commands: Option<Vec<SlashCommand>>,
    },
    /// Thread-scoped server notice surfaced to the user.
    Notice {
        /// Severity level.
        level: NoticeLevel,
        /// Human-readable message.
        message: String,
    },
}

/// Severity level for server-pushed notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// Informational status update.
    Info,
    /// Non-fatal warning.
    Warning,
    /// Error requiring user attention.
    Error,
}
