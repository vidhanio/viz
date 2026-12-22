//! Persisted turns, their prompts, outcomes, and usage.

use serde::{Deserialize, Serialize};

use crate::{AttachmentRef, ThreadId, TurnId};

/// Source that originated a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOrigin {
    /// Interactive human user via CLI, TUI, or desktop app.
    User,
    /// Parent agent delegating work to a subagent.
    Agent,
    /// Incoming Discord direct message.
    Discord,
    /// One-shot reminder or recurring bot schedule.
    Timer,
}

/// Lifecycle state of one persisted turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    /// Currently executing in the harness.
    Running,
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed,
    /// Stopped by explicit user or parent cancellation.
    Cancelled,
    /// Interrupted by a daemon crash or restart.
    Interrupted,
}

impl TurnStatus {
    /// Returns whether this turn has reached a final state.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        self.outcome().is_some()
    }

    /// Returns the terminal outcome of this turn, or `None` while it is
    /// running.
    #[must_use]
    pub const fn outcome(self) -> Option<TurnOutcome> {
        match self {
            Self::Running => None,
            Self::Completed => Some(TurnOutcome::Completed),
            Self::Failed => Some(TurnOutcome::Failed),
            Self::Cancelled => Some(TurnOutcome::Cancelled),
            Self::Interrupted => Some(TurnOutcome::Interrupted),
        }
    }
}

/// Result of submitting a prompt to a thread or subagent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "SendOutcome mirrors the wire payload, where a started turn carries its full summary"
)]
pub enum SendOutcome {
    /// The turn started immediately.
    Started(TurnSummary),
    /// A busy thread accepted the prompt as a steer; the turn starts after the
    /// active turn reaches a safe cancellation boundary.
    Steering {
        /// Identifier reserved for the pending steer turn.
        turn_id: TurnId,
    },
}

impl SendOutcome {
    /// Identifier of the started or pending steer turn.
    #[must_use]
    pub const fn turn_id(&self) -> &TurnId {
        match self {
            Self::Started(turn) => &turn.id,
            Self::Steering { turn_id } => turn_id,
        }
    }
}

/// Terminal outcome of one persisted turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// Finished normally.
    Completed,
    /// Ended with an error.
    Failed,
    /// Stopped by explicit user or parent cancellation.
    Cancelled,
    /// Interrupted by a daemon crash or restart.
    Interrupted,
}

impl TurnOutcome {
    /// The matching terminal [`TurnStatus`].
    #[must_use]
    pub const fn status(self) -> TurnStatus {
        match self {
            Self::Completed => TurnStatus::Completed,
            Self::Failed => TurnStatus::Failed,
            Self::Cancelled => TurnStatus::Cancelled,
            Self::Interrupted => TurnStatus::Interrupted,
        }
    }
}

/// Summary of one persisted LLM turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSummary {
    /// Turn identifier.
    pub id: TurnId,
    /// Owning thread identifier.
    pub thread_id: ThreadId,
    /// Monotonic database sequence number.
    pub seq: i64,
    /// Current lifecycle status.
    pub status: TurnStatus,
    /// Prompt text and attachments submitted for this turn.
    pub prompt: Prompt,
    /// Origin that created this turn.
    pub origin: TurnOrigin,
    /// Error message when `status` is [`TurnStatus::Failed`].
    pub error: Option<String>,
    /// Token and cost metrics reported by the harness.
    pub usage: Option<Usage>,
    /// Unix timestamp in milliseconds when the turn was created.
    pub created_at: i64,
    /// Unix timestamp in milliseconds when the turn reached a terminal state.
    pub ended_at: Option<i64>,
}

/// Token and cost usage reported for a turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Context tokens currently occupied in the session.
    pub context_used: Option<u64>,
    /// Maximum context window size.
    pub context_size: Option<u64>,
    /// Input tokens billed for this turn.
    pub input_tokens: Option<u64>,
    /// Output tokens generated in this turn.
    pub output_tokens: Option<u64>,
    /// Cached input tokens read in this turn.
    pub cached_read_tokens: Option<u64>,
    /// Estimated cost in US dollars.
    #[serde(default, with = "finite_cost")]
    pub cost_usd: Option<f64>,
}

const fn sanitize_cost(value: f64) -> Option<f64> {
    if value.is_finite() {
        Some(value.max(0.0))
    } else {
        None
    }
}

mod finite_cost {
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    use super::sanitize_cost;

    #[expect(
        clippy::ref_option,
        reason = "serde with-module serialize functions receive &Option<T>"
    )]
    pub fn serialize<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value
            .as_ref()
            .copied()
            .and_then(sanitize_cost)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<f64>::deserialize(deserializer).map(|value| value.and_then(sanitize_cost))
    }
}

/// Prompt payload stored on a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// Prompt text.
    pub text: String,
    /// Metadata for files attached to this prompt.
    pub attachments: Vec<AttachmentRef>,
}

#[cfg(test)]
mod tests {
    use super::Usage;

    #[test]
    fn non_finite_usage_cost_serializes_as_none() {
        let usage = Usage {
            cost_usd: Some(f64::NAN),
            ..Usage::default()
        };
        let json = serde_json::to_string(&usage).expect("finite JSON");
        assert!(json.contains("\"cost_usd\":null"), "{json}");
        let decoded: Usage = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(decoded.cost_usd, None);
    }
}
