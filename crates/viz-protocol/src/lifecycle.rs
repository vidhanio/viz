//! Where a thread stands in the user's triage, and how to move it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ThreadId;

/// A thread's place in triage. Every change returns the lifecycle before it,
/// which [`TriageAction::Restore`] puts back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Lifecycle {
    pub standing: Standing,
    pub archived: bool,
    /// A turn settled while no app was watching, or the user marked it.
    pub unread: bool,
}

/// Whether the user is done with a thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum Standing {
    #[default]
    Open,
    /// Done. New input or agent activity opens it again.
    Settled {
        /// Unix milliseconds.
        at: i64,
    },
}

/// The part of the thread list a thread belongs in.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Shelf {
    /// Running, queued, or waiting for work it delegated.
    Working,
    Active,
    Settled,
    Archived,
}

/// Why a thread wants the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Attention {
    /// The agent awaits an answer.
    Question,
    /// Its last run failed, unseen.
    Failure,
    /// Something finished, unseen.
    Unread,
}

/// A change to a thread's [`Lifecycle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum TriageAction {
    /// Done with it. Refused while it works.
    Settle,
    /// Not done after all.
    Reopen,
    Archive,
    Unarchive,
    MarkUnread,
    MarkRead,
    /// Undo: put back a lifecycle an earlier change returned.
    Restore {
        lifecycle: Lifecycle,
    },
}

/// Triage a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TriageThread {
    pub thread: ThreadId,
    #[serde(flatten)]
    pub action: TriageAction,
}

/// `thread.triage` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Triaged {
    /// The lifecycle before, for undoing.
    pub prior: Lifecycle,
    pub lifecycle: Lifecycle,
}

/// Give up a user-chosen title for one from the harness or the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetitleThread {
    pub thread: ThreadId,
}

/// Result of renaming, refiling or retitling a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ThreadUpdated {
    pub title: String,
    pub project: Option<String>,
    /// The title before, for undoing.
    pub prior_title: String,
    /// The project before, for undoing.
    pub prior_project: Option<String>,
}
