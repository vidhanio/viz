//! Thread metadata, live state, settings, and wait outcomes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    Entry, HarnessOption, HarnessPresence, OptionValue, Question, SlashCommand, StreamOverlay,
    SubscriptionId, ThreadId, TurnOutcome, TurnSummary,
};

/// What a thread asks of its harness session.
///
/// Unset fields fall back to the harness's configured defaults. The thread
/// actor reconciles these settings with the live session before each
/// prompt, so a change made mid-turn applies from the next turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadSettings {
    /// Model to select (the harness's model-category option).
    pub model: Option<String>,
    /// Thinking level to select (the harness's thought-level option).
    pub thinking: Option<String>,
    /// Other harness options by option ID.
    pub options: BTreeMap<String, OptionValue>,
}

impl ThreadSettings {
    /// These settings with every unset field taken from `defaults`.
    #[must_use]
    pub fn or(self, defaults: &Self) -> Self {
        let mut options = defaults.options.clone();
        options.extend(self.options);
        Self {
            model: self.model.or_else(|| defaults.model.clone()),
            thinking: self.thinking.or_else(|| defaults.thinking.clone()),
            options,
        }
    }
}

/// Patch for a nullable thread setting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Patch<T> {
    /// Leave the existing value unchanged.
    #[default]
    Unchanged,
    /// Clear the existing value.
    Clear,
    /// Replace the existing value.
    Set(T),
}

impl<T> Patch<T> {
    /// Applies this patch to `current`.
    #[must_use]
    pub fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            Self::Unchanged => current,
            Self::Clear => None,
            Self::Set(value) => Some(value),
        }
    }
}

/// Live execution state of a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    /// No turn is running.
    Idle,
    /// A turn is actively executing.
    Working,
    /// A pending steer turn will replace the active turn at its next safe
    /// cancellation boundary.
    Steering,
    /// The harness is blocked on a pending [`Question`].
    WaitingQuestion,
    /// The most recent turn ended in an error.
    Error,
}

/// Cross-environment reference to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadRef {
    /// Environment name owning the thread.
    pub env: String,
    /// Thread identifier on that environment.
    pub thread_id: ThreadId,
}

/// Compact metadata for listing threads in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    /// Thread identifier.
    pub id: ThreadId,
    /// Display title (empty until set or auto-titled).
    pub title: String,
    /// Repository grouping key: the Git main repository root of `cwd`, or
    /// `cwd` itself when it is not inside a Git repository.
    pub repo: String,
    /// Working directory where the thread runs.
    pub cwd: String,
    /// Managed Git worktree path, if isolated.
    pub worktree: Option<String>,
    /// Selected harness identifier, if set.
    pub harness: Option<String>,
    /// The thread's desired harness settings.
    pub settings: ThreadSettings,
    /// Parent thread reference when this thread is a subagent.
    pub parent: Option<ThreadRef>,
    /// Bot handle when this thread is a bot's home thread.
    pub bot: Option<String>,
    /// Whether the thread is archived out of the active list.
    pub archived: bool,
    /// Whether the thread has unread activity.
    pub unread: bool,
    /// Current live execution status.
    pub status: ThreadStatus,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

/// Full live details for a single thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadDetail {
    /// Core thread metadata.
    pub summary: ThreadSummary,
    /// Live options advertised by the active harness session.
    pub available_options: Vec<HarnessOption>,
    /// Live slash commands advertised by the active harness session.
    pub commands: Vec<SlashCommand>,
    /// Pending interactive question, if the harness is waiting for an answer.
    pub pending_question: Option<Question>,
    /// Currently running turn, if any.
    pub running_turn: Option<TurnSummary>,
    /// Whether a harness session is closed, opening, or ready.
    pub presence: HarnessPresence,
}

/// Baseline returned by `thread.subscribe`, taken in the same actor step that
/// registered the subscription.
///
/// Later [`crate::Event::Thread`] pushes for this subscription carry the same
/// `subscription_id` and consecutive revisions starting at `revision + 1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadBaseline {
    /// Identifier tagging every event pushed for this subscription.
    pub subscription_id: SubscriptionId,
    /// The thread actor's event revision this baseline reflects.
    pub revision: u64,
    /// Current full live thread details.
    pub detail: Box<ThreadDetail>,
    /// Latest transcript entries ordered ascending by sequence number.
    pub entries: Vec<Entry>,
    /// Summaries for turns referenced by `entries`.
    pub turns: Vec<TurnSummary>,
    /// In-flight streamed text not yet committed to `entries`.
    pub overlay: Option<StreamOverlay>,
    /// Whether older entries exist before `entries`.
    pub has_more: bool,
}

/// What happened to a deleted thread's managed worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "worktree", rename_all = "snake_case")]
pub enum ThreadDeleted {
    /// The thread did not run in a managed worktree.
    NoWorktree,
    /// The managed worktree was removed; its branch was kept.
    Removed {
        /// Path of the removed worktree.
        path: String,
    },
    /// The managed worktree was kept; its branch was kept.
    Kept {
        /// Path of the kept worktree.
        path: String,
        /// Why the worktree was kept.
        reason: String,
    },
}

/// Status summary for a subagent child thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSummary {
    /// Parent thread that spawned this subagent.
    pub parent: ThreadRef,
    /// Child subagent thread reference.
    pub child: ThreadRef,
    /// Display title of the subagent.
    pub title: String,
    /// Current live status of the subagent.
    pub status: ThreadStatus,
    /// Pending question if the subagent is blocked waiting for input.
    pub pending_question: Option<Question>,
    /// Final assistant response from the last completed turn, if any.
    pub last_answer: Option<String>,
    /// Error message from the last failed turn, if any.
    pub error: Option<String>,
}

/// Worktree isolation mode when spawning a subagent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeMode {
    /// Run in the parent thread's working directory.
    #[default]
    Inherit,
    /// Create a dedicated managed Git worktree for the subagent.
    Isolated,
}

/// Live in-memory state of a subscribed thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ThreadLiveState {
    /// No turn is running.
    Idle,
    /// A turn is actively executing.
    Working,
    /// A pending steer turn will replace the active turn at its next safe
    /// cancellation boundary.
    Steering,
    /// The harness is blocked on a pending question.
    WaitingQuestion {
        /// Pending question awaiting an answer.
        question: Question,
    },
    /// The most recent turn ended in an error.
    Error,
}

impl ThreadLiveState {
    /// The corresponding summary-level [`ThreadStatus`].
    #[must_use]
    pub const fn status(&self) -> ThreadStatus {
        match self {
            Self::Idle => ThreadStatus::Idle,
            Self::Working => ThreadStatus::Working,
            Self::Steering => ThreadStatus::Steering,
            Self::WaitingQuestion { .. } => ThreadStatus::WaitingQuestion,
            Self::Error => ThreadStatus::Error,
        }
    }
}

/// Outcome returned by `ThreadWait` and `AgentWait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WaitOutcome {
    /// The active turn finished (or no turn was running).
    Completed {
        /// Terminal outcome of the latest turn.
        status: TurnOutcome,
        /// Final assistant text, if produced.
        answer: Option<String>,
        /// Error message, if the turn failed.
        error: Option<String>,
    },
    /// Waiting stopped early because the thread raised a question.
    WaitingQuestion {
        /// Pending question awaiting an answer.
        question: Question,
    },
    /// The caller's timeout elapsed before the thread settled.
    Timeout,
    /// A pending steer was dropped before it ever persisted a turn.
    Discarded {
        /// Why the pending steer failed, when it was not simply dropped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}
