//! Workspace snapshot, bot catalog, and bot timers.

use serde::{Deserialize, Serialize};

use crate::{HarnessInfo, SubscriptionUsage, ThreadId, ThreadSummary, TimerId};

/// Snapshot of a workspace returned on initial connect or reconnect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    /// Threads owned by this environment.
    pub threads: Vec<ThreadSummary>,
    /// Pinned repository paths from server config, shown even without threads.
    pub pinned_repos: Vec<String>,
    /// Available ACP harnesses.
    pub harnesses: Vec<HarnessInfo>,
    /// Configured bots.
    pub bots: Vec<BotInfo>,
    /// Subscription usage limits for providers configured on this environment.
    pub subscriptions: Vec<SubscriptionUsage>,
}

/// Descriptor for a configured bot and its home thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotInfo {
    /// Unique bot handle (for example `"maya"`).
    pub handle: String,
    /// Display name.
    pub name: String,
    /// Permanent home thread owned by this bot.
    pub home_thread: ThreadId,
    /// Optional avatar identifier or path.
    pub avatar: Option<String>,
    /// Whether the bot's Discord DM bridge is currently connected.
    pub discord_connected: bool,
}

/// Persisted one-shot reminder or recurring bot schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    /// Timer identifier.
    pub id: TimerId,
    /// Owning bot handle.
    pub bot: String,
    /// Next trigger time as a Unix timestamp in milliseconds.
    pub due_at: i64,
    /// Optional 5-field cron expression (`None` for one-shot reminders).
    pub recurrence: Option<String>,
    /// Prompt delivered to the bot when the timer fires.
    pub prompt: String,
    /// Optional Discord channel identifier for routing replies.
    pub reply_to: Option<String>,
}
