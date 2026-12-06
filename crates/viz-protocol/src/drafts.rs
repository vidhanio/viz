//! Unsent prompts kept on the server, so leaving a draft or switching clients
//! keeps it.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{DraftId, OptionValue, Placement, Prompt, ThreadId};

/// An unsent prompt: in an existing thread's composer, or for a thread not yet
/// launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub id: DraftId,
    #[serde(flatten)]
    pub target: DraftTarget,
    pub prompt: Prompt,
    /// Unix milliseconds of the last edit.
    pub updated_at: i64,
}

/// What a draft will be sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "for", rename_all = "lowercase")]
pub enum DraftTarget {
    /// An existing thread; it has at most one draft.
    Thread { thread: ThreadId },
    /// A new thread, launched with these settings.
    Launch(Box<DraftLaunch>),
}

/// How a draft's new thread launches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DraftLaunch {
    #[serde(flatten)]
    pub placement: Placement,
    /// A new worktree bases on the remote-tracking ref.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_base: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, OptionValue>,
}

/// Create or replace a draft. A thread's draft replaces any other draft of
/// that thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SaveDraft {
    pub draft: Draft,
}

/// Discard a draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteDraft {
    pub draft: DraftId,
}

/// A saved draft as the workspace directory lists it: everything but its
/// prompt, which [`ReadDraft`] loads when an editor opens the draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DraftSummary {
    pub id: DraftId,
    #[serde(flatten)]
    pub target: DraftTarget,
    /// [`Prompt::preview`] of the draft's prompt.
    pub preview: String,
    /// Unix milliseconds of the last edit.
    pub updated_at: i64,
    /// Counts the draft's saves. A body read at a revision is that save's
    /// prompt, so a client compares revisions, never timestamps, to tell an
    /// old prompt from a new one.
    pub revision: u64,
}

/// Load a draft's prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadDraft {
    pub draft: DraftId,
}

/// A draft's prompt at one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DraftBody {
    pub revision: u64,
    pub prompt: Prompt,
}

/// The revision a [`SaveDraft`] committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DraftSaved {
    pub revision: u64,
}
