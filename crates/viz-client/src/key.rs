//! Multi-environment thread addressing.

use serde::{Deserialize, Serialize};
use viz_config::EnvId;
use viz_protocol::ThreadId;

/// Identifies one thread on one environment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ThreadKey {
    /// Environment owning the thread.
    pub env: EnvId,
    /// Thread identifier on that environment.
    pub id: ThreadId,
}

impl ThreadKey {
    /// Pair an environment and thread identifier.
    #[must_use]
    pub const fn new(env: EnvId, id: ThreadId) -> Self {
        Self { env, id }
    }

    /// Address a thread on the built-in local environment.
    #[must_use]
    pub fn local(id: ThreadId) -> Self {
        Self::new(EnvId::local(), id)
    }
}

/// Stable short form of a thread identifier for display and mentions.
///
/// Uses the trailing random suffix of a `UUIDv7` identifier so threads created
/// in the same minute remain visually distinct.
#[must_use]
pub fn short_thread_id(id: &ThreadId) -> String {
    let full = id.as_str();
    let tail = |value: &str| {
        let mut chars: Vec<char> = value.chars().rev().take(8).collect();
        chars.reverse();
        chars.into_iter().collect::<String>()
    };
    match full.split_once('_') {
        Some((prefix, rest)) => format!("{prefix}_{}", tail(rest)),
        None => tail(full),
    }
}
