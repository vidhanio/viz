//! Unsent prompts kept on the server, so leaving a draft or switching clients
//! keeps it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{DraftId, OptionValue, Placement, Prompt, ThreadId};

/// An unsent prompt: in an existing thread's composer, or for a thread not yet
/// launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub id: DraftId,
    #[serde(flatten)]
    pub target: DraftTarget,
    pub prompt: Prompt,
    /// Unix milliseconds of the last edit.
    pub updated_at: i64,
}

/// What a draft will be sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "for", rename_all = "lowercase")]
pub enum DraftTarget {
    /// An existing thread; it has at most one draft.
    Thread { thread: ThreadId },
    /// A new thread, launched with these settings.
    Launch(Box<DraftLaunch>),
}

/// How a draft's new thread launches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftLaunch {
    #[serde(flatten)]
    pub placement: Placement,
    /// A new worktree bases on the remote-tracking ref.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_base: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, OptionValue>,
}

/// Create or replace a draft, if it is still at `expected_revision`. A
/// thread's draft has the id [`DraftId::for_thread`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveDraft {
    pub draft: Draft,
    /// The revision this save replaces, or `None` to create a draft that does
    /// not exist. A draft at any other revision is left as it is and the
    /// save reports [`DraftWritten::Conflict`].
    pub expected_revision: Option<u64>,
}

/// Discard a draft, if it is still at `expected_revision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteDraft {
    pub draft: DraftId,
    /// The revision this deletion discards.
    pub expected_revision: u64,
}

/// A saved draft as the workspace directory lists it: everything but its
/// prompt, which [`ReadDraft`] loads when an editor opens the draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSummary {
    pub id: DraftId,
    #[serde(flatten)]
    pub target: DraftTarget,
    /// [`Prompt::preview`] of the draft's prompt.
    pub preview: String,
    /// Unix milliseconds of the last edit.
    pub updated_at: i64,
    /// Names the draft's latest save. Every save of any draft takes a new,
    /// larger revision, and none is ever reused, even by a draft deleted and
    /// created again. A body read at a revision is that save's prompt, so a
    /// client compares revisions, never timestamps, to tell an old prompt
    /// from a new one.
    pub revision: u64,
}

/// Load a draft's prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadDraft {
    pub draft: DraftId,
}

/// A draft's prompt at one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftBody {
    pub revision: u64,
    pub prompt: Prompt,
}

/// What a [`SaveDraft`] or [`DeleteDraft`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DraftWritten {
    /// The draft is saved at `revision`.
    Saved { revision: u64 },
    /// The draft is gone.
    Deleted,
    /// The draft was not at the expected revision, so nothing changed. It is
    /// at `revision` now, or does not exist.
    Conflict { revision: Option<u64> },
}
